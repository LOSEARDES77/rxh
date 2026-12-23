//! Process management: daemonizing and signalling through the PID file.
//! These are fallbacks for when the admin API is disabled.

use std::fs;
#[cfg(unix)]
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use crate::pid_file::Directories;

/// Signal sent to a daemon found through its PID file.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DaemonSignal {
    Terminate,
    Reload,
    Upgrade,
}

/// The PID file for a daemon to start without `--pid-file`. Fails if a daemon
/// of this user holds one, also where older versions put it.
#[cfg(unix)]
pub(crate) fn new_pid_file() -> io::Result<PathBuf> {
    let directories = Directories::system();
    if let Ok(path) = directories.find() {
        return Err(io::Error::other(format!(
            "{} is locked, is rxh already running?",
            path.display()
        )));
    }
    directories.create()
}

/// The PID file of the running daemon: the one named, or the one found.
#[cfg(unix)]
pub(crate) fn running_pid_file(named: Option<&Path>) -> io::Result<PathBuf> {
    match named {
        Some(path) => Ok(path.to_owned()),
        None => Directories::system().find(),
    }
}

/// `rxh start` only exists on Unix.
#[cfg(not(unix))]
pub(crate) fn new_pid_file() -> io::Result<PathBuf> {
    Ok(PathBuf::from("rxh.pid"))
}

/// `rxh start` only exists on Unix.
#[cfg(not(unix))]
pub(crate) fn running_pid_file(named: Option<&Path>) -> io::Result<PathBuf> {
    Ok(named.unwrap_or(Path::new("rxh.pid")).to_owned())
}

/// Sends `signal` to the daemon of the PID file `named`, or of the default
/// one, see [`signal`].
pub(crate) fn signal_daemon(named: Option<&Path>, signal: DaemonSignal) -> io::Result<i32> {
    self::signal(&running_pid_file(named)?, signal)
}

/// Forks into the background, writing the PID file and redirecting output to
/// `log_file`. Must run before the Tokio runtime starts, while the process
/// has a single thread. Returns, in the daemon, the pipe to write one byte
/// to once it serves ([`rxh_server::Daemon::notify_ready`]).
///
/// The PID file is locked here, in the foreground, so a second daemon with
/// the same PID file fails with a visible error; the daemon keeps the lock
/// until it exits. The PID is written before this process exits.
///
/// The foreground process waits for that byte and exits with success. If
/// the daemon exits first it returns the error the daemon logged.
///
/// With `is_private`, the PID file is in the default directory: neither it
/// nor a log next to it may be a symbolic link.
#[cfg(unix)]
pub(crate) fn daemonize(
    pid_file: &Path,
    log_file: &Path,
    is_private: bool,
) -> io::Result<fs::File> {
    use std::fs::TryLockError;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::fs::OpenOptionsExt;
    use std::process;

    for path in [pid_file, log_file] {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
    }

    let flags = |path: &Path| {
        if is_private && path.parent() == pid_file.parent() {
            libc::O_NOFOLLOW
        } else {
            0
        }
    };
    let failed = |path: &Path, err: io::Error| {
        io::Error::new(err.kind(), format!("cannot open {}: {err}", path.display()))
    };
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(flags(log_file))
        .open(log_file)
        .map_err(|err| failed(log_file, err))?;
    let mut pid = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .custom_flags(flags(pid_file))
        .open(pid_file)
        .map_err(|err| failed(pid_file, err))?;
    pid.try_lock().map_err(|err| match err {
        TryLockError::WouldBlock => io::Error::other(format!(
            "{} is locked, is rxh already running?",
            pid_file.display()
        )),
        TryLockError::Error(err) => err,
    })?;
    let null = OpenOptions::new().read(true).open("/dev/null")?;
    let logged_before = log.metadata()?.len();
    // Close-on-exec: a new process of a hot upgrade does not get it.
    let (mut ready, ready_writer) = io::pipe()?;

    if let Some(child) = fork()? {
        drop(ready_writer);
        let mut status = 0;
        // SAFETY: `status` is a valid out pointer and `child` is our child.
        if unsafe { libc::waitpid(child, &mut status, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if !libc::WIFEXITED(status) || libc::WEXITSTATUS(status) != 0 {
            return Err(io::Error::other("the background process failed to start"));
        }
        // One byte once the daemon serves; end of file when it exits first.
        let mut byte = [0; 1];
        if ready.read(&mut byte)? == 1 {
            process::exit(0);
        }
        // Nobody holds it any more.
        let _ = fs::remove_file(pid_file);
        return Err(io::Error::other(format!(
            "the daemon stopped while starting: {} (log {})",
            last_error(log_file, logged_before),
            log_file.display()
        )));
    }
    drop(ready);

    // First child: leave the terminal's session, then fork again so the
    // daemon is not a session leader and never reacquires a terminal.
    let daemon = (|| {
        // SAFETY: setsid(2) takes no arguments; this child is not a process
        // group leader, so it cannot fail with EPERM.
        if unsafe { libc::setsid() } < 0 {
            return Err(io::Error::last_os_error());
        }
        fork()
    })();
    match daemon {
        Ok(Some(daemon)) => {
            let written = pid.set_len(0).and_then(|()| writeln!(pid, "{daemon}"));
            if let Err(err) = written {
                eprintln!("cannot write {}: {err}", pid_file.display());
                process::exit(1);
            }
            process::exit(0);
        }
        Ok(None) => {}
        Err(err) => {
            eprintln!("cannot detach: {err}");
            process::exit(1);
        }
    }

    // SAFETY: umask(2) only sets the file mode creation mask.
    unsafe { libc::umask(0o027) };
    for (from, to) in [
        (&null, libc::STDIN_FILENO),
        (&log, libc::STDOUT_FILENO),
        (&log, libc::STDERR_FILENO),
    ] {
        // SAFETY: both descriptors are open; dup2(2) atomically replaces `to`.
        if unsafe { libc::dup2(from.as_raw_fd(), to) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    // The lock lasts as long as the descriptor stays open: keep it for the
    // daemon's lifetime. It is close-on-exec, like every std file.
    std::mem::forget(pid);
    // A copy stays open until the process exits, after `main` logged why:
    // the foreground process reads the log on end of file.
    std::mem::forget(ready_writer.try_clone()?);
    Ok(fs::File::from(OwnedFd::from(ready_writer)))
}

/// The last error line `log_file` got after its first `from` bytes: the one
/// `main` writes when the daemon fails.
#[cfg(unix)]
fn last_error(log_file: &Path, from: u64) -> String {
    let text = fs::read(log_file).unwrap_or_default();
    let start = usize::try_from(from).unwrap_or(usize::MAX).min(text.len());
    let written = String::from_utf8_lossy(&text[start..]);
    let mut lines = written.lines().rev().map(str::trim);
    let errors = lines.clone().find_map(|line| line.strip_prefix("rxh: "));
    errors
        .or_else(|| lines.find(|line| !line.is_empty()))
        .unwrap_or("no error was logged")
        .to_owned()
}

/// Makes the PID file name this process once the daemon it replaces (hot
/// binary upgrade) exits. That daemon holds the lock until then, so the wait
/// runs on a thread; from then on this process holds it.
#[cfg(unix)]
pub(crate) fn take_over_pid_file(pid_file: &Path) -> io::Result<()> {
    use std::io::Write;
    use std::{process, thread};

    let mut pid = OpenOptions::new().write(true).open(pid_file)?;
    thread::spawn(move || {
        let written = pid
            .lock()
            .and_then(|()| pid.set_len(0))
            .and_then(|()| writeln!(pid, "{}", process::id()));
        if let Err(err) = written {
            rxh_server::log_line(
                rxh_server::LogLevel::Error,
                format_args!("Main => Cannot take over the PID file: {err}"),
            );
        }
        // Locked for as long as the descriptor stays open.
        std::mem::forget(pid);
    });
    Ok(())
}

/// Hot binary upgrades are Linux only.
#[cfg(not(unix))]
pub(crate) fn take_over_pid_file(_pid_file: &Path) -> io::Result<()> {
    Ok(())
}

/// Forks the process: `Some(child)` in the parent, `None` in the child.
#[cfg(unix)]
fn fork() -> io::Result<Option<libc::pid_t>> {
    // SAFETY: callers run before any other thread exists, so the child gets
    // a consistent copy of the whole process.
    match unsafe { libc::fork() } {
        -1 => Err(io::Error::last_os_error()),
        0 => Ok(None),
        child => Ok(Some(child)),
    }
}

/// Background mode needs `fork`, which only exists on Unix.
#[cfg(not(unix))]
pub(crate) fn daemonize(
    _pid_file: &Path,
    _log_file: &Path,
    _is_private: bool,
) -> io::Result<fs::File> {
    Err(io::Error::other(
        "`rxh start` is only supported on unix, use `rxh run` with a service manager",
    ))
}

/// Sends `signal` to the process in `pid_file`, if a daemon still holds the
/// lock on the file: else the PID may name any process by now.
#[cfg(unix)]
pub(crate) fn signal(pid_file: &Path, signal: DaemonSignal) -> io::Result<i32> {
    use std::fs::TryLockError;

    let text = fs::read_to_string(pid_file)?;
    let pid: i32 = text.trim().parse().map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bad PID in {}: {err}", pid_file.display()),
        )
    })?;
    if pid <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bad PID {pid} in {}", pid_file.display()),
        ));
    }

    // A shared lock is refused while the daemon holds its exclusive one.
    match fs::File::open(pid_file)?.try_lock_shared() {
        Err(TryLockError::WouldBlock) => {}
        Ok(()) => {
            return Err(io::Error::other(format!(
                "stale PID file {}: no rxh daemon holds it, so process {pid} was not signalled",
                pid_file.display()
            )));
        }
        Err(TryLockError::Error(err)) => return Err(err),
    }

    let raw = match signal {
        DaemonSignal::Terminate => libc::SIGTERM,
        DaemonSignal::Reload => libc::SIGHUP,
        DaemonSignal::Upgrade => libc::SIGUSR2,
    };

    // SAFETY: kill(2) takes plain integers and has no memory safety
    // requirements; `pid` is positive so it targets a single process.
    let status = unsafe { libc::kill(pid, raw) };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

/// Signals are only available on Unix.
#[cfg(not(unix))]
pub(crate) fn signal(_pid_file: &Path, _signal: DaemonSignal) -> io::Result<i32> {
    Err(io::Error::other(
        "signals are only supported on unix, enable the admin API",
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::Command;

    use super::*;

    fn pid_file(contents: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rxh.pid");
        fs::write(&path, contents).expect("write");
        (dir, path)
    }

    #[test]
    fn missing_pid_file_is_not_found() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = signal(&dir.path().join("none.pid"), DaemonSignal::Reload).expect_err("missing");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn unparsable_and_non_positive_pids_are_rejected() {
        // 0 and negative PIDs would signal a whole process group.
        for (contents, expected) in [
            ("abc", "bad PID in"),
            ("", "bad PID in"),
            ("0\n", "bad PID 0 in"),
            ("-1", "bad PID -1 in"),
        ] {
            let (_dir, path) = pid_file(contents);
            let err = signal(&path, DaemonSignal::Terminate).expect_err(contents);
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{contents:?}");
            assert!(err.to_string().contains(expected), "{contents:?}: {err}");
        }
    }

    /// Locks `path` as the daemon does, for as long as the result lives.
    fn hold(path: &Path) -> fs::File {
        let file = fs::File::open(path).expect("open");
        file.try_lock().expect("lock");
        file
    }

    #[test]
    fn a_gone_process_reports_the_kill_error() {
        let mut child = Command::new("true").spawn().expect("spawn");
        let pid = child.id();
        child.wait().expect("wait");
        let (_dir, path) = pid_file(&pid.to_string());
        let _lock = hold(&path);

        let err = signal(&path, DaemonSignal::Terminate).expect_err("process is gone");
        assert_eq!(err.raw_os_error(), Some(libc::ESRCH));
    }

    #[test]
    fn a_pid_file_no_daemon_holds_is_stale() {
        let mut child = Command::new("sleep").arg("30").spawn().expect("spawn");
        let (_dir, path) = pid_file(&child.id().to_string());

        let err = signal(&path, DaemonSignal::Terminate).expect_err("unlocked file");
        assert!(err.to_string().contains("stale PID file"), "{err}");
        assert!(
            child.try_wait().expect("try_wait").is_none(),
            "the process must not be signalled"
        );
        child.kill().expect("kill");
        child.wait().expect("wait");
    }

    #[test]
    fn the_log_tells_why_the_daemon_stopped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("rxh.log");
        fs::write(&log, "rxh: an older failure\nMain => Starting\n").expect("write");
        let from = fs::metadata(&log).expect("metadata").len();
        assert_eq!(last_error(&log, from), "no error was logged");
        fs::write(
            &log,
            "rxh: an older failure\nMain => Starting\nrxh: IO error: Address in use\n\n",
        )
        .expect("write");
        assert_eq!(last_error(&log, from), "IO error: Address in use");
    }

    #[test]
    fn signals_map_to_sigterm_and_sighup() {
        for (daemon_signal, expected) in [
            (DaemonSignal::Terminate, libc::SIGTERM),
            (DaemonSignal::Reload, libc::SIGHUP),
            (DaemonSignal::Upgrade, libc::SIGUSR2),
        ] {
            let mut command = Command::new("sleep");
            command.arg("30");
            // The test runner may ignore or block SIGHUP (`nohup`), and `exec`
            // keeps both, so the child would survive the signal.
            // SAFETY: only async-signal-safe calls between fork and exec,
            // operating on a stack-local signal set.
            unsafe {
                command.pre_exec(move || {
                    libc::signal(expected, libc::SIG_DFL);
                    let mut set: libc::sigset_t = std::mem::zeroed();
                    libc::sigemptyset(&mut set);
                    libc::sigaddset(&mut set, expected);
                    libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                    Ok(())
                });
            }
            let mut child = command.spawn().expect("spawn");
            let (_dir, path) = pid_file(&format!("{}\n", child.id()));
            let _lock = hold(&path);

            let pid = signal(&path, daemon_signal).expect("signal sent");
            assert_eq!(u32::try_from(pid).expect("positive"), child.id());
            let status = child.wait().expect("wait");
            assert_eq!(status.signal(), Some(expected), "{daemon_signal:?}");
        }
    }
}
