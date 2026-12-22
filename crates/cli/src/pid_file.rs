//! Where the PID file of `rxh start` is without `--pid-file`: a directory
//! no other user can write to. A file another user planted would make root
//! signal any process, or append the log to any file.

#[cfg(unix)]
pub(crate) use unix::Directories;

#[cfg(unix)]
mod unix {
    use std::env;
    use std::fs::{self, DirBuilder, File, Metadata, TryLockError};
    use std::io;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::path::{Path, PathBuf};

    const NAME: &str = "rxh.pid";

    /// The directories the default one is chosen from.
    pub(crate) struct Directories {
        /// Effective user of this process.
        user: u32,
        /// `$XDG_RUNTIME_DIR`.
        session: Option<PathBuf>,
        /// `/run`, which only root writes to.
        run: PathBuf,
        /// `/tmp`, where anyone creates files but only owners remove them.
        tmp: PathBuf,
    }

    impl Directories {
        /// Those of this system and user.
        pub(crate) fn system() -> Self {
            Self {
                // SAFETY: geteuid(2) takes no arguments and cannot fail.
                user: unsafe { libc::geteuid() },
                session: env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
                run: PathBuf::from(if cfg!(target_os = "linux") {
                    "/run"
                } else {
                    "/var/run"
                }),
                tmp: PathBuf::from("/tmp"),
            }
        }

        /// Creates the default directory, for this user only, and returns
        /// the path of the PID file in it.
        ///
        /// Fails if the directory is there and another user can write to it.
        pub(crate) fn create(&self) -> io::Result<PathBuf> {
            let directory: PathBuf = self.default_directory();
            match DirBuilder::new().mode(0o700).create(&directory) {
                Err(err) if err.kind() != io::ErrorKind::AlreadyExists => {
                    return Err(io::Error::new(
                        err.kind(),
                        format!("cannot create {}: {err}", directory.display()),
                    ));
                }
                _ => {}
            }
            self.check(&directory, Metadata::is_dir)?;
            Ok(directory.join(NAME))
        }

        /// The PID file a daemon of this user holds, in the default directory
        /// or in one that was the default before or in another session.
        ///
        /// Fails with the reason for the last file that is not one.
        pub(crate) fn find(&self) -> io::Result<PathBuf> {
            let mut failure: Option<io::Error> = None;
            for directory in self.candidates() {
                let path: PathBuf = directory.join(NAME);
                if fs::symlink_metadata(&path)
                    .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
                {
                    continue;
                }
                match self.held(&directory, &path) {
                    Ok(()) => return Ok(path),
                    Err(err) => failure = Some(err),
                }
            }
            Err(failure.unwrap_or_else(|| {
                let path: PathBuf = self.default_directory().join(NAME);
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("{} does not exist", path.display()),
                )
            }))
        }

        fn default_directory(&self) -> PathBuf {
            if self.user == 0 {
                return self.run.join("rxh");
            }
            // `su` keeps the variable of the user it came from.
            let sessions = self.session.clone().into_iter().chain([self.session_run()]);
            for session in sessions {
                if session.is_absolute() && self.check(&session, Metadata::is_dir).is_ok() {
                    return session.join("rxh");
                }
            }
            self.tmp.join(format!("rxh-{}", self.user))
        }

        /// The `$XDG_RUNTIME_DIR` systemd sets, for a cron job without it.
        fn session_run(&self) -> PathBuf {
            self.run.join("user").join(self.user.to_string())
        }

        fn candidates(&self) -> Vec<PathBuf> {
            let mut directories: Vec<PathBuf> = vec![self.default_directory()];
            if self.user != 0 {
                directories.push(self.session_run().join("rxh"));
                directories.push(self.tmp.join(format!("rxh-{}", self.user)));
            }
            // The default up to 0.3.0.
            directories.push(self.tmp.join("rxh"));
            directories
        }

        /// Fails unless a process holds the PID file `path`, and only this
        /// user could have put it in `directory`.
        fn held(&self, directory: &Path, path: &Path) -> io::Result<()> {
            self.check(directory, Metadata::is_dir)?;
            self.check(path, Metadata::is_file)?;
            match File::open(path)?.try_lock_shared() {
                Err(TryLockError::WouldBlock) => Ok(()),
                Err(TryLockError::Error(err)) => Err(err),
                Ok(()) => Err(io::Error::other(format!(
                    "stale PID file {}: no rxh daemon holds it",
                    path.display()
                ))),
            }
        }

        /// Fails if `path` is not of the `kind` expected (a symbolic link
        /// never is), or another user can write to it.
        fn check(&self, path: &Path, kind: impl Fn(&Metadata) -> bool) -> io::Result<()> {
            let metadata: Metadata = fs::symlink_metadata(path)?;
            let mode: u32 = metadata.mode();
            // The private group of a user, which many systems create files
            // with, has the number of the user.
            let is_shared: bool =
                mode & 0o002 != 0 || mode & 0o020 != 0 && metadata.gid() != self.user;
            if kind(&metadata) && metadata.uid() == self.user && !is_shared {
                return Ok(());
            }
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} is not trusted, another user may have made it: remove it, or name \
                     the file with --pid-file",
                    path.display()
                ),
            ))
        }
    }

    #[cfg(test)]
    mod tests {
        use std::os::unix::fs::{PermissionsExt, symlink};

        use super::*;

        /// Directories under a temporary one, with a session.
        fn directories(root: &Path) -> Directories {
            let directories = Directories {
                user: Directories::system().user,
                session: Some(root.join("session")),
                run: root.join("run"),
                tmp: root.join("tmp"),
            };
            for name in ["session", "run", "tmp"] {
                DirBuilder::new()
                    .mode(0o700)
                    .create(root.join(name))
                    .unwrap();
            }
            directories
        }

        fn set_mode(path: &Path, mode: u32) {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }

        /// A PID file in `directory`, locked as a daemon does.
        fn daemon(directory: &Path) -> File {
            fs::create_dir_all(directory).unwrap();
            set_mode(directory, 0o755);
            let path = directory.join(NAME);
            fs::write(&path, "1\n").unwrap();
            set_mode(&path, 0o644);
            let file = File::open(path).unwrap();
            file.try_lock().unwrap();
            file
        }

        #[test]
        fn the_default_depends_on_the_user_and_the_session() {
            let root = tempfile::tempdir().unwrap();
            let root = root.path();
            let mut directories = directories(root);
            let default = Directories::default_directory;
            if directories.user != 0 {
                assert_eq!(default(&directories), root.join("session/rxh"));
                // Not set, relative, or of someone else: the other places.
                for session in [None, Some("relative"), Some("/")] {
                    directories.session = session.map(PathBuf::from);
                    let user = directories.user;
                    assert_eq!(
                        default(&directories),
                        root.join(format!("tmp/rxh-{user}")),
                        "{session:?}"
                    );
                }
                let run = directories.session_run();
                fs::create_dir_all(&run).unwrap();
                set_mode(&run, 0o700);
                assert_eq!(default(&directories), run.join("rxh"));
            }
            directories.session = Some(root.join("session"));
            directories.user = 0;
            assert_eq!(default(&directories), root.join("run/rxh"));
        }

        #[test]
        fn the_directory_is_private() {
            let root = tempfile::tempdir().unwrap();
            let directories = directories(root.path());
            let path = directories.create().unwrap();
            let directory = path.parent().unwrap();
            let mode = fs::metadata(directory).unwrap().mode();
            assert_eq!(mode & 0o777, 0o700);
            assert_eq!(directories.create().unwrap(), path, "it can be there");

            set_mode(directory, 0o777);
            let err = directories.create().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            assert!(err.to_string().contains("--pid-file"), "{err}");

            // A link to a directory of this user is still a planted one.
            fs::remove_dir(directory).unwrap();
            symlink(root.path().join("tmp"), directory).unwrap();
            assert!(directories.create().is_err());
        }

        #[test]
        fn a_directory_of_another_user_is_refused() {
            let root = tempfile::tempdir().unwrap();
            let mut directories = directories(root.path());
            let _daemon = daemon(&root.path().join("tmp/rxh"));
            assert!(directories.find().is_ok());

            // Root, for whom everything here is of another user.
            directories.user = if directories.user == 0 { 1 } else { 0 };
            fs::create_dir_all(root.path().join("run/rxh")).unwrap();
            let err = directories.create().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            let err = directories.find().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }

        #[test]
        fn a_daemon_in_the_old_directory_is_found() {
            let root = tempfile::tempdir().unwrap();
            let directories = directories(root.path());
            let missing = directories.find().unwrap_err();
            assert_eq!(missing.kind(), io::ErrorKind::NotFound);

            let old = root.path().join("tmp/rxh");
            let lock = daemon(&old);
            assert_eq!(directories.find().unwrap(), old.join(NAME));
            // The one of this version comes first.
            let new = root.path().join("session/rxh");
            let _new = daemon(&new);
            assert_eq!(directories.find().unwrap(), new.join(NAME));
            fs::remove_dir_all(&new).unwrap();

            // Others can write to the directory, or to the file.
            for path in [old.clone(), old.join(NAME)] {
                let mode = fs::metadata(&path).unwrap().mode();
                set_mode(&path, mode | 0o002);
                let err = directories.find().unwrap_err();
                assert!(err.to_string().contains("not trusted"), "{err}");
                set_mode(&path, mode);
            }

            // Not only dropped: a process that another test is starting has a copy
            // of the descriptor, and with it the lock, until it runs its program.
            lock.unlock().unwrap();
            let err = directories.find().unwrap_err();
            assert!(err.to_string().contains("stale PID file"), "{err}");

            let _elsewhere = daemon(&root.path().join("elsewhere"));
            fs::remove_file(old.join(NAME)).unwrap();
            symlink(root.path().join("elsewhere").join(NAME), old.join(NAME)).unwrap();
            let err = directories.find().unwrap_err();
            assert!(err.to_string().contains("not trusted"), "{err}");
        }
    }
}
