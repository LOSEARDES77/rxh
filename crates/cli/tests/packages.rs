//! Release packages built by `.github/workflows/release.yml`: the archive
//! layout of `dist/stage.sh`, the `.deb`/`.rpm` contents of `dist/nfpm.yaml`,
//! the AUR PKGBUILD of `dist/pkgbuild.sh` and the Homebrew formula of
//! `dist/homebrew.sh`.

#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const RXH: &str = env!("CARGO_BIN_EXE_rxh");
const VERSION: &str = env!("CARGO_PKG_VERSION");

const TARGETS: [&str; 4] = [
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
];

fn dist(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../dist")
        .join(file)
}

fn script(name: &str, args: &[&Path]) -> Output {
    Command::new("sh")
        .arg(dist(name))
        .args(args)
        .output()
        .unwrap()
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn failure(output: &Output, message: &str) {
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(message), "{stderr}");
}

/// Stages the test binary into `dir/name`.
fn stage(dir: &Path, name: &str) -> PathBuf {
    let stage = dir.join(name);
    success(script("stage.sh", &[Path::new(RXH), &stage]));
    stage
}

/// A `sha256sum` file with a distinct checksum for the archive of every target.
fn sums(dir: &Path, version: &str) -> PathBuf {
    let mut sums = String::new();
    for (index, target) in TARGETS.iter().enumerate() {
        let sum = format!("{index}").repeat(64);
        sums.push_str(&format!("{sum}  rxh-{version}-{target}.tar.gz\n"));
    }
    let path = dir.join("SHA256SUMS");
    fs::write(&path, sums).unwrap();
    path
}

fn rxh_validate(config: &Path) -> Output {
    Command::new(RXH)
        .args(["validate", "--config"])
        .arg(config)
        .output()
        .unwrap()
}

#[test]
fn stage_lays_out_the_archive() {
    let dir = TempDir::new().unwrap();
    let stage = stage(dir.path(), "rxh");
    for file in [
        "rxh",
        "rxh.toml",
        "LICENSE",
        "README.md",
        "systemd/rxh.service",
        "systemd/rxh.socket",
        "systemd/rxh.sysusers",
        "postinstall.sh",
        "man/rxh.1",
        "man/rxh-run.1",
        "man/rxh-upstream-add.1",
        "completions/rxh.bash",
        "completions/_rxh",
        "completions/rxh.fish",
    ] {
        let metadata = fs::metadata(stage.join(file)).unwrap_or_else(|err| panic!("{file}: {err}"));
        assert!(metadata.len() > 0, "{file} is empty");
    }
    assert!(
        fs::read_to_string(stage.join("completions/_rxh"))
            .unwrap()
            .starts_with("#compdef rxh")
    );

    // Packages install the binary in /usr/bin, not /usr/local/bin.
    let service = fs::read_to_string(stage.join("systemd/rxh.service")).unwrap();
    assert!(service.contains("\nExecStart=/usr/bin/rxh run --config /etc/rxh/rxh.toml\n"));
    assert!(!service.contains("/usr/local"));
}

/// The service runs as root in a sandbox where it writes /etc/rxh alone,
/// with the group rxh that the packages create and the admin socket uses.
#[test]
fn the_service_writes_its_configuration_and_shares_the_socket_with_a_group() {
    let service = fs::read_to_string(dist("rxh.service")).unwrap();
    for line in [
        "Group=rxh",
        "RuntimeDirectory=rxh",
        "RuntimeDirectoryMode=0750",
        "ReadWritePaths=/etc/rxh",
        "ProtectSystem=strict",
        "CapabilityBoundingSet=CAP_NET_BIND_SERVICE",
        "NoNewPrivileges=yes",
    ] {
        assert!(service.contains(&format!("\n{line}\n")), "{line}");
    }
    assert!(
        !service.contains("DynamicUser"),
        "a dynamic user cannot write /etc/rxh"
    );
    assert!(
        service.contains("\nInaccessiblePaths=-/etc/shadow "),
        "{service}"
    );
    let sysusers = fs::read_to_string(dist("rxh.sysusers")).unwrap();
    assert!(sysusers.lines().any(|line| line == "g rxh -"), "{sysusers}");

    // The socket of the package configuration is in the runtime directory.
    let config =
        rxh_core::config::Config::from_toml(&fs::read_to_string(dist("rxh.toml")).unwrap())
            .expect("valid");
    assert_eq!(config.admin.listen.to_string(), "127.0.0.1:81");
    assert_eq!(
        config.admin.socket.as_deref(),
        Some(Path::new("/run/rxh/admin.sock"))
    );
}

/// The sandbox of the service beyond the file system: `systemd-analyze
/// security` rates it 2.7 instead of 6.5.
#[test]
fn the_service_is_sandboxed() {
    let service = fs::read_to_string(dist("rxh.service")).unwrap();
    for line in [
        "PrivateTmp=yes",
        "ProtectKernelTunables=yes",
        "ProtectKernelModules=yes",
        "ProtectKernelLogs=yes",
        "ProtectControlGroups=yes",
        "ProtectProc=invisible",
        "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK",
        "SystemCallFilter=@system-service",
        "SystemCallArchitectures=native",
        "RestrictNamespaces=yes",
        "LockPersonality=yes",
        "RestrictRealtime=yes",
        // Not 0077: the group rxh reads what the daemon writes.
        "UMask=0027",
        "TimeoutStopSec=90s",
    ] {
        assert!(service.contains(&format!("\n{line}\n")), "{line}");
    }
}

/// Debian slim has no certificate authorities: without them the daemon cannot
/// talk to the ACME server. The bases of the other images have them.
#[test]
fn debian_image_has_certificate_authorities() {
    let dockerfile = fs::read_to_string(dist("Dockerfile")).unwrap();
    let (_, debian) = dockerfile.split_once(" AS debian\n").unwrap();
    let bundle = "/etc/ssl/certs/ca-certificates.crt";
    assert!(debian.contains(&format!("\nCOPY --from=build-gnu {bundle} {bundle}\n")));
}

/// Every image binds ports below 1024 as UID 65532 through the file
/// capability, and the binary of the packages has none.
#[test]
fn image_binaries_may_bind_privileged_ports() {
    let dockerfile = fs::read_to_string(dist("Dockerfile")).unwrap();
    let stages: Vec<&str> = dockerfile.split("\nFROM ").skip(1).collect();
    let stage = |name: &str| {
        stages
            .iter()
            .find(|stage| {
                stage
                    .lines()
                    .next()
                    .unwrap()
                    .ends_with(&format!(" AS {name}"))
            })
            .unwrap_or_else(|| panic!("no stage {name}"))
    };
    for (build, capable) in [("build-gnu", "/out/rxh"), ("build-musl", "/out/image/rxh")] {
        assert!(
            stage(build).contains(&format!("setcap cap_net_bind_service=+ep {capable}")),
            "{build}"
        );
    }
    for (image, copied) in [
        (
            "debian",
            "COPY --from=build-gnu /out/rxh /usr/local/bin/rxh",
        ),
        (
            "distroless",
            "COPY --from=build-gnu /out/rxh /usr/local/bin/rxh",
        ),
        (
            "alpine",
            "COPY --from=build-musl /out/image/rxh /usr/local/bin/rxh",
        ),
    ] {
        assert!(stage(image).contains(copied), "{image}");
        assert!(stage(image).contains("USER 65532:65532"), "{image}");
        // Exec form: distroless has no shell.
        assert!(
            stage(image).contains("CMD [\"/usr/local/bin/rxh\", \"health\"]"),
            "{image} has no health check"
        );
    }
    assert!(stage("musl-binary").contains("COPY --from=build-musl /out/rxh /rxh"));
}

#[test]
fn package_configuration_runs_only_the_admin_api() {
    let output = rxh_validate(&dist("rxh.toml"));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The commented example is a working configuration too.
    let dir = TempDir::new().unwrap();
    let example: String = fs::read_to_string(dist("rxh.toml"))
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("# "))
        .skip_while(|line| *line != "[[server]]")
        .map(|line| format!("{line}\n"))
        .collect();
    assert!(example.contains("[[server]]"), "{example}");
    let path = dir.path().join("rxh.toml");
    fs::write(&path, example).unwrap();
    let output = rxh_validate(&path);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn stage_rejects_bad_input() {
    let dir = TempDir::new().unwrap();
    let existing = stage(dir.path(), "rxh");
    failure(
        &script("stage.sh", &[Path::new(RXH), &existing]),
        "already exists",
    );
    failure(
        &script(
            "stage.sh",
            &[&dir.path().join("missing"), &dir.path().join("out")],
        ),
        "not an executable",
    );
    failure(&script("stage.sh", &[Path::new(RXH)]), "usage:");
    assert!(!dir.path().join("out").exists());
}

#[test]
fn nfpm_sources_exist_in_the_stage() {
    let dir = TempDir::new().unwrap();
    let stage = stage(dir.path(), "rxh");
    let config = fs::read_to_string(dist("nfpm.yaml")).unwrap();
    let sources: Vec<&str> = config
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- src: ./"))
        .collect();
    assert!(sources.len() >= 10, "{sources:?}");
    for source in sources {
        match source.strip_suffix("/*.1") {
            Some(man) => assert!(stage.join(man).join("rxh.1").is_file(), "{source}"),
            None => assert!(stage.join(source).is_file(), "{source}"),
        }
    }
}

#[test]
fn pkgbuild_installs_the_archive() {
    let dir = TempDir::new().unwrap();
    let pkgbuild = success(script(
        "pkgbuild.sh",
        &[Path::new(VERSION), &sums(dir.path(), VERSION)],
    ));
    // AUR versions cannot hold `-`: a pre-release loses it.
    let pkgver = VERSION.replace('-', "");
    assert!(
        pkgbuild.contains(&format!("\npkgver={pkgver}\n")),
        "{pkgbuild}"
    );
    assert!(pkgbuild.contains(&format!(
        "source_x86_64=(\"https://github.com/LOSEARDES77/rxh/releases/download/v{VERSION}/\
         rxh-{VERSION}-x86_64-unknown-linux-musl.tar.gz\")"
    )));
    assert!(pkgbuild.contains(&format!("sha256sums_x86_64=('{}')", "0".repeat(64))));
    assert!(pkgbuild.contains(&format!("sha256sums_aarch64=('{}')", "1".repeat(64))));

    let install = pkgbuild
        .lines()
        .find_map(|line| line.strip_prefix("install="));
    assert!(dist(install.expect("an install script")).is_file());

    // Run package() as makepkg would, on the extracted archive.
    let srcdir = dir.path().join("src");
    stage(&srcdir, &format!("rxh-{VERSION}-x86_64-unknown-linux-musl"));
    let pkgdir = dir.path().join("pkg");
    fs::write(dir.path().join("PKGBUILD"), pkgbuild).unwrap();
    let output = Command::new("bash")
        .args(["-euc", "source PKGBUILD && cd src && package"])
        .current_dir(dir.path())
        .env("CARCH", "x86_64")
        .env("pkgdir", &pkgdir)
        .output()
        .unwrap();
    success(output);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let config = fs::metadata(pkgdir.join("etc/rxh/rxh.toml")).unwrap();
        assert_eq!(config.permissions().mode() & 0o777, 0o640);
    }
    for file in [
        "usr/bin/rxh",
        "etc/rxh/rxh.toml",
        "usr/lib/systemd/system/rxh.service",
        "usr/lib/systemd/system/rxh.socket",
        "usr/lib/sysusers.d/rxh.conf",
        "usr/share/man/man1/rxh.1",
        "usr/share/man/man1/rxh-run.1",
        "usr/share/bash-completion/completions/rxh",
        "usr/share/zsh/site-functions/_rxh",
        "usr/share/fish/vendor_completions.d/rxh.fish",
        "usr/share/licenses/rxh-bin/LICENSE",
    ] {
        assert!(pkgdir.join(file).is_file(), "{file}");
    }
}

/// The configuration can hold tokens: every package makes it `0640 root:rxh`,
/// also the one an earlier version installed as `0644`, and leaves a mode or
/// an owner somebody chose alone.
#[test]
fn packages_give_the_configuration_to_root_and_the_group_rxh() {
    let nfpm = fs::read_to_string(dist("nfpm.yaml")).unwrap();
    let entry = nfpm
        .split("- src: ")
        .find(|entry| entry.starts_with("./rxh.toml"));
    let entry = entry.expect("the configuration is packaged");
    for line in ["mode: 0640", "owner: root", "group: rxh"] {
        assert!(entry.contains(&format!("      {line}\n")), "{entry}");
    }

    // The scripts with stand-ins for the commands they run, which need root.
    let dir = TempDir::new().unwrap();
    let run = |source: &str, found: &str| -> String {
        let script = format!(
            "systemd-sysusers() {{ echo \"sysusers $*\"; }}\n\
             stat() {{ echo '{found}'; }}\n\
             chgrp() {{ echo \"chgrp $*\"; }}\n\
             chmod() {{ echo \"chmod $*\"; }}\n\
             {source}\n"
        );
        success(
            Command::new("bash")
                .args(["-euc", &script])
                .current_dir(dir.path())
                .output()
                .unwrap(),
        )
    };
    let group = "sysusers /usr/lib/sysusers.d/rxh.conf\n";
    let given = "chgrp rxh /etc/rxh/rxh.toml\nchmod 0640 /etc/rxh/rxh.toml\n";
    let postinstall = fs::read_to_string(dist("postinstall.sh")).unwrap();
    let pacman = fs::read_to_string(dist("rxh-bin.install")).unwrap();
    for source in [
        postinstall,
        format!("{pacman}\npost_install"),
        format!("{pacman}\npost_upgrade"),
    ] {
        for found in ["644 root:root", "640 root:root"] {
            assert_eq!(run(&source, found), format!("{group}{given}"), "{source}");
        }
        for found in [
            "640 root:rxh",
            "600 root:root",
            "644 root:rxh",
            "640 web:web",
            "",
        ] {
            assert_eq!(run(&source, found), group, "{found}: {source}");
        }
    }
}

#[test]
fn pkgbuild_version_of_a_pre_release() {
    let dir = TempDir::new().unwrap();
    let pkgbuild = success(script(
        "pkgbuild.sh",
        &[Path::new("1.0.0-rc.1"), &sums(dir.path(), "1.0.0-rc.1")],
    ));
    // pacman sorts 1.0.0rc.1 before 1.0.0; a `-` is not allowed in pkgver.
    assert!(pkgbuild.contains("\npkgver=1.0.0rc.1\n"), "{pkgbuild}");
    assert!(pkgbuild.contains("/download/v1.0.0-rc.1/rxh-1.0.0-rc.1-aarch64-unknown-linux-musl"));
}

#[test]
fn homebrew_formula_has_every_target() {
    let dir = TempDir::new().unwrap();
    let formula = success(script(
        "homebrew.sh",
        &[Path::new(VERSION), &sums(dir.path(), VERSION)],
    ));
    assert!(formula.contains(&format!("  version \"{VERSION}\"\n")));
    for (index, target) in TARGETS.iter().enumerate() {
        let lines = format!(
            "      url \"https://github.com/LOSEARDES77/rxh/releases/download/v{VERSION}/\
             rxh-{VERSION}-{target}.tar.gz\"\n      sha256 \"{}\"\n",
            format!("{index}").repeat(64)
        );
        assert!(formula.contains(&lines), "{target}:\n{formula}");
    }
    // The macOS block holds the darwin archives, the Linux one the musl archives.
    let (macos, linux) = formula.split_once("on_linux do").unwrap();
    assert!(macos.contains("apple-darwin") && !macos.contains("linux-musl"));
    assert!(linux.contains("linux-musl") && !linux.contains("apple-darwin"));

    // The formula removes the [admin] table of the systemd service: the
    // text its pattern starts and ends at is in the package configuration.
    assert!(
        formula.contains(
            "inreplace \"rxh.toml\", /^# The members of the group rxh.*?^socket = \"[^\"]*\"\\n\\n/m, \"\""
        ),
        "{formula}"
    );
    let config = fs::read_to_string(dist("rxh.toml")).unwrap();
    let (_, table) = config
        .split_once("\n# The members of the group rxh")
        .expect("the comment the pattern starts at");
    let (table, rest) = table
        .split_once("\nsocket = \"/run/rxh/admin.sock\"\n\n")
        .expect("the line the pattern ends at");
    assert!(table.contains("\n[admin]\n"), "{table}");
    assert!(!rest.contains("[admin]"), "{rest}");
}

#[test]
fn recipes_reject_bad_input() {
    let dir = TempDir::new().unwrap();
    let sums = sums(dir.path(), VERSION);
    let partial = dir.path().join("partial");
    let first_line = fs::read_to_string(&sums)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_owned();
    fs::write(&partial, format!("{first_line}\n")).unwrap();
    for recipe in ["pkgbuild.sh", "homebrew.sh"] {
        failure(
            &script(recipe, &[Path::new("v0.3.0"), &sums]),
            "not a release version: v0.3.0",
        );
        failure(
            &script(recipe, &[Path::new("0.3"), &sums]),
            "not a release version",
        );
        failure(&script(recipe, &[Path::new(VERSION)]), "usage:");
        failure(
            &script(recipe, &[Path::new(VERSION), &partial]),
            "no checksum for rxh-",
        );
        failure(
            &script(recipe, &[Path::new("9.9.9"), &sums]),
            "no checksum for rxh-9.9.9-",
        );
    }
}
