//! End to end tests of what the CLI and the daemon tell each other: secrets
//! that must not leak, remote daemons, broken files and moved links.

use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use rxh_test_util::free_address;

const RXH: &str = env!("CARGO_BIN_EXE_rxh");

/// Longest wait for something the daemon does on its own.
const PATIENCE: Duration = Duration::from_secs(20);

/// A daemon, killed at the end of the test.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn rxh(directory: &Path, args: &[&str]) -> Output {
    Command::new(RXH)
        .current_dir(directory)
        .env_remove("RXH_ADMIN")
        .env_remove("RXH_ADMIN_TOKEN")
        .env_remove("RXH_ADMIN_CA")
        .env_remove("RXH_CONFIG")
        .args(args)
        .output()
        .expect("rxh runs")
}

/// Both outputs of a command, which must have ended as `succeeds` says.
fn said(output: &Output, succeeds: bool) -> String {
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.success(), succeeds, "{text}");
    text
}

/// Runs the daemon of `rxh.toml` in `directory`, with its output in
/// `rxh.log`, and waits until the admin API on `admin` answers.
fn start(directory: &Path, admin: SocketAddr) -> Daemon {
    let log = fs::File::create(directory.join("rxh.log")).expect("log file");
    let daemon = Daemon(
        Command::new(RXH)
            .current_dir(directory)
            .args(["run", "--config", "rxh.toml"])
            .stdout(log.try_clone().expect("same file"))
            .stderr(log)
            .stdin(Stdio::null())
            .spawn()
            .expect("daemon starts"),
    );
    wait_until("the daemon answers", || {
        std::net::TcpStream::connect(admin).is_ok()
    });
    daemon
}

fn wait_until(what: &str, mut is_done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_done() {
        assert!(start.elapsed() < PATIENCE, "waited too long until {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
#[test]
fn a_broken_file_is_reported_without_its_secrets() {
    const SECRET: &str = "s3cret-token-of-the-admin";
    let admin = free_address();
    let directory = tempfile::tempdir().expect("temp dir");
    let dir = directory.path();
    let head = format!("[admin]\nlisten = \"{admin}\"\n");
    fs::write(
        dir.join("rxh.toml"),
        format!("{head}token = \"{SECRET}\"\n"),
    )
    .expect("write");
    let daemon = start(dir, admin);
    let address = admin.to_string();

    for (broken, place) in [
        // Not TOML, an unknown key next to the secret, and the secret as a
        // value of the wrong type.
        (
            format!("{head}token = \"{SECRET}\n"),
            "line 3, column 35\ntoken: ",
        ),
        (
            format!("admin = {{ token = \"{SECRET}\", polcy = 1 }}\n"),
            "line 1, column 48\nadmin.polcy: ",
        ),
        (
            format!("{head}[[server]]\nbasic_auth = \"{SECRET}\"\n"),
            "line 4, column 14\nserver.basic_auth: ",
        ),
    ] {
        fs::write(dir.join("rxh.toml"), &broken).expect("write");
        let reload = rxh(
            dir,
            &["--admin", &address, "--admin-token", SECRET, "reload"],
        );
        let validate = rxh(dir, &["-c", "rxh.toml", "validate"]);
        let hangup = Command::new("kill")
            .args(["-HUP", &daemon.0.id().to_string()])
            .status()
            .expect("kill runs");
        assert!(hangup.success());
        let mut log = String::new();
        wait_until("the log tells the place", || {
            log = fs::read_to_string(dir.join("rxh.log")).expect("log");
            log.contains(place)
        });
        for text in [said(&reload, false), said(&validate, false), log] {
            assert!(text.contains(place), "{broken}: {text}");
            assert!(!text.contains(SECRET), "{broken}: {text}");
        }
    }
}

#[test]
fn an_https_admin_api_gets_the_token_only_with_a_trusted_certificate() {
    const TOKEN: &str = "token-of-the-remote-daemon";
    let admin = free_address();
    let directory = tempfile::tempdir().expect("temp dir");
    let dir = directory.path();
    let certificate = |name: &str| {
        let generated = rcgen::generate_simple_self_signed(vec![String::from("localhost")])
            .expect("certificate");
        fs::write(dir.join(format!("{name}.pem")), generated.cert.pem()).expect("write");
        let key = generated.signing_key.serialize_pem();
        fs::write(dir.join(format!("{name}.key")), key).expect("write");
    };
    certificate("admin");
    certificate("other");
    fs::write(dir.join("empty.pem"), "").expect("write");
    fs::write(
        dir.join("rxh.toml"),
        format!(
            "[admin]\nlisten = \"{admin}\"\ntoken = \"{TOKEN}\"\n\
             tls = {{ cert = \"admin.pem\", key = \"admin.key\" }}\n"
        ),
    )
    .expect("write");
    let _daemon = start(dir, admin);
    let url = format!("https://localhost:{}", admin.port());
    let by_address = format!("https://{admin}");
    let status = |url: &str, more: &[&str]| {
        let args = ["-c", "none.toml", "--admin", url, "--admin-token", TOKEN];
        rxh(dir, &[&args[..], more, &["status"]].concat())
    };

    let text = said(&status(&url, &["--admin-ca", "admin.pem"]), true);
    assert!(text.contains(&format!("admin {admin}")), "{text}");

    for (url, more, reason) in [
        (&url, &[][..], "UnknownIssuer"),
        (&url, &["--admin-ca", "other.pem"], "no trusted connection"),
        // The certificate is for `localhost`.
        (
            &by_address,
            &["--admin-ca", "admin.pem"],
            "no trusted connection",
        ),
        (&url, &["--admin-ca", "missing.pem"], "missing.pem"),
        (&url, &["--admin-ca", "empty.pem"], "no certificate"),
    ] {
        let text = said(&status(url, more), false);
        assert!(text.contains(reason), "{more:?}: {text}");
    }

    // A change is not made on the files of this machine instead.
    let before = fs::read_to_string(dir.join("rxh.toml")).expect("read");
    let args = ["--admin", &url, "pool", "add", "api"];
    assert!(said(&rxh(dir, &args), false).contains("no trusted connection"));
    let after = fs::read_to_string(dir.join("rxh.toml")).expect("read");
    assert_eq!(before, after);
}

#[test]
fn a_redirect_to_https_is_explained_and_not_followed() {
    use std::io::{Read, Write};

    let target = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    target.set_nonblocking(true).expect("nonblocking");
    let location = target.local_addr().expect("address");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let admin = listener.local_addr().expect("address").to_string();
    let answering = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let _ = stream.read(&mut [0; 1024]).expect("read");
        write!(
            stream,
            "HTTP/1.1 308 Permanent Redirect\r\nlocation: https://{location}/status\r\n\
             content-length: 0\r\n\r\n"
        )
        .expect("write");
    });
    let directory = tempfile::tempdir().expect("temp dir");
    let text = said(
        &rxh(directory.path(), &["--admin", &admin, "status"]),
        false,
    );
    answering.join().expect("answered");
    assert!(text.contains("--admin https://"), "{text}");
    assert!(target.accept().is_err(), "the redirect was followed");
}

/// Ends a daemon of `rxh start` that is still running after the test.
#[cfg(unix)]
struct Background(String);

#[cfg(unix)]
impl Background {
    fn is_running(&self) -> bool {
        let state = Command::new("ps")
            .args(["-o", "stat=", "-p", &self.0])
            .output()
            .expect("ps runs");
        let state = String::from_utf8_lossy(&state.stdout).into_owned();
        !state.trim().is_empty() && !state.starts_with('Z')
    }
}

#[cfg(unix)]
impl Drop for Background {
    fn drop(&mut self) {
        if self.is_running() {
            let _ = Command::new("kill").args(["-KILL", &self.0]).status();
        }
    }
}

#[cfg(unix)]
#[test]
fn stop_uses_the_pid_file_when_the_configuration_is_broken() {
    let admin = free_address();
    let directory = tempfile::tempdir().expect("temp dir");
    let dir = directory.path();
    fs::write(
        dir.join("rxh.toml"),
        format!("[admin]\nlisten = \"{admin}\"\n"),
    )
    .expect("write");
    // The default PID file is under the runtime directory of the session.
    let run = |args: &[&str]| {
        Command::new(RXH)
            .current_dir(dir)
            .env("XDG_RUNTIME_DIR", dir)
            .args(["-c", "rxh.toml"])
            .args(args)
            .output()
            .expect("rxh runs")
    };
    said(&run(&["start", "--log-file", "rxh.log"]), true);
    let pid = fs::read_to_string(dir.join("rxh/rxh.pid")).expect("PID file");
    let daemon = Background(pid.trim().to_owned());

    // A daemon elsewhere that does not answer is not the one of this machine.
    let elsewhere = format!("https://localhost:{}", free_address().port());
    let text = said(&run(&["--admin", &elsewhere, "stop"]), false);
    assert!(text.contains("not reachable"), "{text}");
    assert!(daemon.is_running());

    fs::write(dir.join("rxh.toml"), "[admin\nlisten = 1\n").expect("write");
    // Only `stop` can do without the file, and the others say what else to do.
    let text = said(&run(&["reload"]), false);
    assert!(text.contains("--admin"), "{text}");
    assert!(daemon.is_running());

    let text = said(&run(&["stop"]), true);
    assert!(text.contains(&daemon.0), "{text}");
    assert!(text.contains("TOML parse error at line 1"), "{text}");
    wait_until("the daemon stops", || !daemon.is_running());

    // Nothing to signal any more.
    let text = said(&run(&["stop"]), false);
    assert!(
        text.contains("PID file") && text.contains("--admin"),
        "{text}"
    );
}

/// Runs a command whose standard output nobody reads.
fn rxh_unread(directory: &Path, args: &[&str]) -> Output {
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    Command::new(RXH)
        .current_dir(directory)
        .args(args)
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
        .expect("rxh runs")
        .wait_with_output()
        .expect("rxh ends")
}

#[test]
fn a_closed_output_ends_commands_quietly() {
    let admin = free_address();
    let directory = tempfile::tempdir().expect("temp dir");
    let dir = directory.path();
    fs::write(
        dir.join("rxh.toml"),
        format!(
            "[admin]\nlisten = \"{admin}\"\n[upstream.api]\nbackends = [\"127.0.0.1:1\"]\n\
             [[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"@api\"\n"
        ),
    )
    .expect("write");
    let _daemon = start(dir, admin);
    for args in [
        &["status"][..],
        &["status", "--json"],
        &["config", "show"],
        &["pool", "list"],
        &["policies"],
        &["schema"],
        &["completions", "bash"],
        &["man"],
        &["validate"],
        // Runs until interrupted.
        &["top", "--interval", "50ms"],
        // Prints between saving and reloading.
        &["pool", "add", "db", "--backend", "127.0.0.1:2"],
    ] {
        let text = said(&rxh_unread(dir, args), true);
        assert_eq!(text, "", "{args:?}");
    }
    let pools = said(&rxh(dir, &["pool", "list"]), true);
    assert!(pools.contains("db"), "the change was reloaded: {pools}");

    // Any other failure to write is one.
    #[cfg(target_os = "linux")]
    {
        let full = fs::File::options().write(true).open("/dev/full");
        let output = Command::new(RXH)
            .arg("policies")
            .stdout(full.expect("/dev/full"))
            .output()
            .expect("rxh runs");
        assert!(said(&output, false).contains("cannot write the output"));
    }
}
