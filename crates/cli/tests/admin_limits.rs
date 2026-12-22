//! A flood of connections to the admin API of a real daemon with few file
//! descriptors: the proxy goes on, and so does an administrator.
#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

use rxh_test_util::free_address;
use tempfile::TempDir;

const TOKEN: &str = "s3cret-admin-token-4567";
const FLOOD: usize = 150;

struct Daemon {
    child: Child,
    directory: TempDir,
    admin: SocketAddr,
    web: SocketAddr,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Daemon {
    /// A daemon that may open `descriptors` files, once it proxies.
    fn start(descriptors: u32) -> Self {
        let backend = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = backend.local_addr().expect("address");
        thread::spawn(move || {
            for mut stream in backend.incoming().flatten() {
                let _ = stream.read(&mut [0; 4096]);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        });
        let (admin, web) = (free_address(), free_address());
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path();
        let config = format!(
            "[admin]\nlisten = \"{admin}\"\nsocket = {:?}\ntoken = \"{TOKEN}\"\n\
             [[server]]\nlisten = \"{web}\"\nforward = \"{address}\"\n",
            path.join("admin.sock")
        );
        fs::write(path.join("rxh.toml"), config).expect("write the configuration");
        let log = File::create(path.join("log")).expect("create the log");
        let child = Command::new("sh")
            .arg("-c")
            .arg(format!("ulimit -n {descriptors}; exec \"$0\" \"$@\""))
            .arg(env!("CARGO_BIN_EXE_rxh"))
            .arg("-c")
            .arg(path.join("rxh.toml"))
            .arg("--pid-file")
            .arg(path.join("pid"))
            .arg("run")
            .stdout(log.try_clone().expect("second handle"))
            .stderr(log)
            .spawn()
            .expect("the daemon starts");
        let daemon = Self {
            child,
            directory,
            admin,
            web,
        };
        let start = Instant::now();
        while daemon.status_of_web().is_none() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{}",
                daemon.log()
            );
            thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    fn log(&self) -> String {
        fs::read_to_string(self.directory.path().join("log")).expect("read the log")
    }

    /// Status line of a request through the proxy.
    fn status_of_web(&self) -> Option<String> {
        status(TcpStream::connect(self.web).ok()?, "")
    }

    /// Status line of a request of an administrator to the admin API.
    fn status_of_admin(&self) -> Option<String> {
        let token = format!("Authorization: Bearer {TOKEN}\r\n");
        status(TcpStream::connect(self.admin).ok()?, &token)
    }

    fn socket(&self) -> UnixStream {
        UnixStream::connect(self.directory.path().join("admin.sock")).expect("connect")
    }

    /// Processor time used so far.
    fn processor_time(&self) -> Duration {
        let stat = fs::read_to_string(
            Path::new("/proc")
                .join(self.child.id().to_string())
                .join("stat"),
        )
        .expect("the daemon runs");
        let fields: Vec<&str> = stat
            .rsplit(')')
            .next()
            .expect("fields")
            .split(' ')
            .collect();
        // `utime` and `stime`, in ticks of 10 ms.
        let ticks = |index: usize| -> u64 { fields[index].parse().expect("a number") };
        Duration::from_millis(10 * (ticks(12) + ticks(13)))
    }
}

/// A stream that [`status`] and [`flood`] use, TCP or unix.
trait Stream: Read + Write {
    fn wait_at_most(&self, limit: Duration);
}

impl Stream for TcpStream {
    fn wait_at_most(&self, limit: Duration) {
        self.set_read_timeout(Some(limit)).expect("set the limit");
    }
}

impl Stream for UnixStream {
    fn wait_at_most(&self, limit: Duration) {
        self.set_read_timeout(Some(limit)).expect("set the limit");
    }
}

/// The status line of `GET /status` on `stream`, `None` without an answer
/// in 3 seconds.
fn status(mut stream: impl Stream, headers: &str) -> Option<String> {
    stream.wait_at_most(Duration::from_secs(3));
    let request =
        format!("GET /status HTTP/1.1\r\nHost: localhost\r\n{headers}Connection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    answer.lines().next().map(str::to_owned)
}

/// Connections that begin to sign in and do not finish.
fn flood<S: Stream>(connect: impl Fn() -> S) -> Vec<S> {
    (0..FLOOD)
        .map(|_| {
            let mut stream = connect();
            // Fails on a connection that was closed already.
            let _ = stream.write_all(
                b"POST /auth/login HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100\r\n\r\n{",
            );
            stream
        })
        .collect()
}

/// How many of `streams` the daemon has not closed.
fn open(streams: &mut [impl Stream]) -> usize {
    let is_open = |stream: &mut _| {
        Stream::wait_at_most(stream, Duration::from_millis(1));
        let read = Read::read(stream, &mut [0; 1]);
        matches!(read, Err(err) if err.kind() == ErrorKind::WouldBlock)
    };
    streams.iter_mut().map(is_open).filter(|open| *open).count()
}

const OK: Option<&str> = Some("HTTP/1.1 200 OK");

#[test]
fn a_flood_of_unfinished_sign_ins_stops_neither_the_proxy_nor_an_administrator() {
    let daemon = Daemon::start(120);
    let mut streams = flood(|| TcpStream::connect(daemon.admin).expect("connect"));
    for _ in 0..5 {
        assert_eq!(daemon.status_of_web().as_deref(), OK, "{}", daemon.log());
        assert_eq!(daemon.status_of_admin().as_deref(), OK, "{}", daemon.log());
    }
    let open = open(&mut streams);
    assert!((1..=64).contains(&open), "{open} are open");
    assert!(!daemon.log().contains("accept failed"), "{}", daemon.log());
}

#[test]
fn a_flood_of_the_unix_socket_stops_neither() {
    let daemon = Daemon::start(120);
    let mut streams = flood(|| daemon.socket());
    for _ in 0..5 {
        assert_eq!(daemon.status_of_web().as_deref(), OK, "{}", daemon.log());
        let token = format!("Authorization: Bearer {TOKEN}\r\n");
        assert_eq!(status(daemon.socket(), &token).as_deref(), OK);
        assert_eq!(daemon.status_of_admin().as_deref(), OK, "{}", daemon.log());
    }
    let open = open(&mut streams);
    assert!((1..=64).contains(&open), "{open} are open");
}

#[test]
fn without_descriptors_the_admin_api_waits_and_comes_back() {
    // Fewer than the connections the admin API takes.
    let daemon = Daemon::start(50);
    let tcp = flood(|| TcpStream::connect(daemon.admin).expect("connect"));
    thread::sleep(Duration::from_millis(500));
    let before = daemon.processor_time();
    thread::sleep(Duration::from_secs(2));
    let used = daemon.processor_time() - before;
    assert!(used < Duration::from_millis(500), "{used:?} in 2 s");
    let log = daemon.log();
    let failures = log.matches("Admin => accept failed").count();
    assert_eq!(failures, 1, "{log}");

    drop(tcp);
    let start = Instant::now();
    while daemon.status_of_admin().as_deref() != OK {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{}",
            daemon.log()
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(daemon.status_of_web().as_deref(), OK);
}
