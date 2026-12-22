//! How `tcp` connections end: what one side sent before it was gone reaches
//! the other, which then sees the same ending. Through TCP backends (spliced
//! on Linux) and unix socket ones (copied through a buffer).

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

mod util;

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixListener};

const LIMIT: Duration = Duration::from_secs(20);

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<S: AsyncRead + AsyncWrite + Unpin + Send> Stream for S {}

/// A `tcp` server in front of a TCP and of a unix socket backend, which both
/// run `backend` on every connection.
async fn proxies<F>(backend: impl Fn(Box<dyn Stream>) -> F + Clone + Send + 'static) -> Proxies
where
    F: Future<Output = ()> + Send + 'static,
{
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("backend.sock");
    let unix = UnixListener::bind(&path).unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = tcp.local_addr().unwrap();
    let on_unix = backend.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = unix.accept().await {
            tokio::spawn(on_unix(Box::new(stream)));
        }
    });
    tokio::spawn(async move {
        while let Ok((stream, _)) = tcp.accept().await {
            tokio::spawn(backend(Box::new(stream)));
        }
    });
    let server = |forward: String| {
        format!(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nforward = \"{forward}\"\n"
        )
    };
    let text = server(address.to_string()) + &server(format!("unix/{}", path.display()));
    Proxies {
        addresses: util::spawn(&text),
        _directory: directory,
    }
}

struct Proxies {
    addresses: Vec<SocketAddr>,
    _directory: tempfile::TempDir,
}

/// Everything `stream` delivers, and how it ends.
async fn read_all(stream: &mut (impl AsyncRead + Unpin)) -> (Vec<u8>, io::Result<()>) {
    let mut received = Vec::new();
    let ending = tokio::time::timeout(LIMIT, stream.read_to_end(&mut received))
        .await
        .expect("the connection ends");
    (received, ending.map(drop))
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_sent_during_an_upload_is_not_lost() {
    let proxies = proxies(|mut stream| async move {
        let mut start = [0; 1024];
        let _ = stream.read_exact(&mut start).await;
        let _ = stream.write_all(b"too large").await;
        // Closed with most of the upload unread, which is a reset.
    })
    .await;
    for &proxy in &proxies.addresses {
        for round in 0..40 {
            let mut client = TcpStream::connect(proxy).await.unwrap();
            // Only reads once it is done sending, or cannot send any more.
            let upload = vec![b'u'; 2 * 1024 * 1024];
            let sending = tokio::time::timeout(LIMIT, client.write_all(&upload));
            let _ = sending.await.expect("the upload is taken or refused");
            let (answer, _) = read_all(&mut client).await;
            assert_eq!(answer, b"too large", "{proxy}, round {round}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_with_an_end_of_file_keeps_it_during_an_upload() {
    let proxies = proxies(|mut stream| async move {
        let mut start = [0; 1024];
        let _ = stream.read_exact(&mut start).await;
        let _ = stream.write_all(b"enough").await;
        let _ = stream.shutdown().await;
    })
    .await;
    for (&proxy, unix) in proxies.addresses.iter().zip([false, true]) {
        let client = TcpStream::connect(proxy).await.unwrap();
        let (mut reader, mut writer) = client.into_split();
        let upload = tokio::spawn(async move {
            let chunk = vec![b'u'; 64 * 1024];
            while writer.write_all(&chunk).await.is_ok() {}
        });
        let (answer, ending) = read_all(&mut reader).await;
        assert_eq!(answer, b"enough");
        // A unix socket closed with unread data reports a reset even after
        // its end of file, to a direct client too.
        assert!(ending.is_ok() || unix, "{proxy}: {ending:?}");
        upload.abort();
    }
}

// Elsewhere it can arrive as an end of file.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_reset_response_ends_with_a_reset() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = listener.local_addr().unwrap();
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nforward = \"{backend}\"\n"
    ))[0];
    let mut client = TcpStream::connect(proxy).await.unwrap();
    let (mut stream, _) = listener.accept().await.unwrap();
    stream.write_all(b"half of it").await.unwrap();
    let mut start = [0; 4];
    client.read_exact(&mut start).await.unwrap();
    stream.set_zero_linger().unwrap();
    drop(stream);

    let (rest, ending) = read_all(&mut client).await;
    assert_eq!([&start, rest.as_slice()].concat(), b"half of it");
    let error = ending.expect_err("a truncated response is no complete one");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
}

// Elsewhere it can arrive as an end of file.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_client_reset_reaches_the_backend_as_a_reset() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = listener.local_addr().unwrap();
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nforward = \"{backend}\"\n"
    ))[0];
    let mut client = TcpStream::connect(proxy).await.unwrap();
    let (mut stream, _) = listener.accept().await.unwrap();
    client.write_all(b"half").await.unwrap();
    let mut start = [0; 4];
    stream.read_exact(&mut start).await.unwrap();
    client.set_zero_linger().unwrap();
    drop(client);

    let (_, ending) = read_all(&mut stream).await;
    let error = ending.expect_err("a truncated upload is no complete one");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backend_that_stops_sending_still_receives() {
    let (sender, mut uploads) = tokio::sync::mpsc::channel(4);
    let proxies = proxies(move |mut stream| {
        let sender = sender.clone();
        async move {
            stream.write_all(b"hello").await.unwrap();
            stream.shutdown().await.unwrap();
            sender.send(read_all(&mut stream).await.0).await.unwrap();
        }
    })
    .await;
    for &proxy in &proxies.addresses {
        let mut client = TcpStream::connect(proxy).await.unwrap();
        let (greeting, ending) = read_all(&mut client).await;
        assert!(greeting == b"hello" && ending.is_ok(), "{ending:?}");
        // The answer is over, the upload is not.
        let upload = vec![b'u'; 1024 * 1024];
        client.write_all(&upload).await.unwrap();
        client.shutdown().await.unwrap();
        let received = tokio::time::timeout(LIMIT, uploads.recv());
        let received = received.await.expect("the upload ends").unwrap();
        assert!(received == upload, "{proxy}: {} bytes", received.len());
    }
}

/// Whether the keepalive timer of the connection from `local` to `remote`
/// runs, as the kernel lists it.
#[cfg(target_os = "linux")]
fn has_keepalive(local: SocketAddr, remote: SocketAddr) -> bool {
    let hex = |address: SocketAddr| {
        let SocketAddr::V4(address) = address else {
            panic!("an IPv4 address");
        };
        let ip = u32::from_ne_bytes(address.ip().octets());
        format!("{ip:08X}:{:04X}", address.port())
    };
    let table = std::fs::read_to_string("/proc/net/tcp").unwrap();
    let line = table
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .find(|fields| fields[1] == hex(local) && fields[2] == hex(remote))
        .expect("the connection is open");
    line[5].starts_with("02:")
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn silent_connections_are_probed_on_both_sides() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = listener.local_addr().unwrap();
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nforward = \"{backend}\"\n"
    ))[0];
    let client = TcpStream::connect(proxy).await.unwrap();
    let (_stream, dialed) = listener.accept().await.unwrap();
    let accepted = client.local_addr().unwrap();
    // Another timer may be the one listed right after the handshake.
    util::eventually(async || has_keepalive(proxy, accepted)).await;
    util::eventually(async || has_keepalive(dialed, backend)).await;
}
