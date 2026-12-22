//! Zero copy relay between two TCP sockets on Linux: `splice(2)` moves the
//! bytes from a socket to a pipe and from the pipe to the other socket inside
//! the kernel, so they never visit user space.

use std::future::Future;
use std::io;
use std::mem;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::ptr;
use std::time::Duration;

use tokio::io::Interest;
use tokio::net::TcpStream;

use crate::tcp::CopyError;
use crate::timeout::Stamp;

/// Most bytes asked of one `splice` call: the default capacity of a pipe.
const CHUNK: usize = 64 * 1024;

/// Writes `replay`, bytes already read from `from`, to `to`, then copies
/// `from` until it reaches end of file and shuts down the write side of `to`.
/// `moved` receives the number of bytes as they reach `to`.
///
/// An end of file that is none, because a write to `from` already took the
/// error of a reset, is reported as the reset. That needs a socket nothing was
/// read from before; on another one it passes for an end of file.
///
/// Fails with `TimedOut` when `from` stays unreadable for `read_limit` while
/// nothing moves in its [`Stamp`] either, or when `to` stays unwritable for
/// `write_limit`.
pub(crate) async fn copy(
    replay: &[u8],
    from: &TcpStream,
    to: &TcpStream,
    read_limit: Option<(Duration, &Stamp)>,
    write_limit: Option<Duration>,
    moved: impl Fn(u64),
) -> Result<(), CopyError> {
    let mut replay = replay;
    while !replay.is_empty() {
        wait(to.writable(), write_limit)
            .await
            .map_err(CopyError::Write)?;
        match to.try_write(replay) {
            Ok(written) => {
                replay = &replay[written..];
                moved(written as u64);
            }
            Err(err) if retry(&err) => {}
            Err(err) => return Err(CopyError::Write(err)),
        }
    }

    let (pipe_out, pipe_in) = io::pipe().map_err(CopyError::Read)?;
    let mut total: u64 = 0;
    loop {
        // The pipe is empty here, so `WouldBlock` can only mean that the
        // socket has nothing to read.
        let filled = loop {
            let ready = match read_limit {
                Some((limit, stamp)) => tokio::select! {
                    ready = from.readable() => ready,
                    () = stamp.idle_for(limit, || false) => Err(no_progress()),
                },
                None => from.readable().await,
            };
            ready.map_err(CopyError::Read)?;
            let spliced = from.try_io(Interest::READABLE, || {
                splice(from.as_fd(), pipe_in.as_fd(), CHUNK)
            });
            match spliced {
                Ok(filled) => break filled,
                Err(err) if retry(&err) => {}
                Err(err) => return Err(CopyError::Read(err)),
            }
        };
        if filled == 0 {
            // The end of file (FIN) counts as one more byte.
            if received(from).is_some_and(|received| received <= total) {
                let reset = io::ErrorKind::ConnectionReset.into();
                return Err(CopyError::Read(reset));
            }
            return shutdown_write(to).map_err(CopyError::Write);
        }

        total += filled as u64;
        let mut left = filled;
        while left > 0 {
            wait(to.writable(), write_limit)
                .await
                .map_err(CopyError::Write)?;
            match to.try_io(Interest::WRITABLE, || {
                splice(pipe_out.as_fd(), to.as_fd(), left)
            }) {
                Ok(0) => return Err(CopyError::Write(io::ErrorKind::WriteZero.into())),
                Ok(drained) => {
                    left -= drained;
                    moved(drained as u64);
                }
                Err(err) if retry(&err) => {}
                Err(err) => return Err(CopyError::Write(err)),
            }
        }
    }
}

/// Reads `from` away until it ends.
pub(crate) async fn discard(from: &TcpStream) {
    let mut buffer = vec![0; 8 * 1024];
    while from.readable().await.is_ok() {
        match from.try_read(&mut buffer) {
            Ok(1..) => {}
            Err(err) if retry(&err) => {}
            Ok(0) | Err(_) => return,
        }
    }
}

fn no_progress() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "no progress")
}

fn retry(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

async fn wait(
    ready: impl Future<Output = io::Result<()>>,
    limit: Option<Duration>,
) -> io::Result<()> {
    match limit {
        Some(limit) => tokio::time::timeout(limit, ready)
            .await
            .map_err(|_| no_progress())?,
        None => ready.await,
    }
}

/// Moves up to `len` bytes without blocking; one of the two ends is a pipe.
fn splice(from: BorrowedFd<'_>, to: BorrowedFd<'_>, len: usize) -> io::Result<usize> {
    // SAFETY: the borrows keep both descriptors open during the call, and
    // null offsets are what sockets and pipes require.
    let moved = unsafe {
        libc::splice(
            from.as_raw_fd(),
            ptr::null_mut(),
            to.as_raw_fd(),
            ptr::null_mut(),
            len,
            libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK,
        )
    };
    usize::try_from(moved).map_err(|_| io::Error::last_os_error())
}

/// Bytes that arrived at `socket`, read or not, plus one for the end of file.
///
/// `splice` to a socket can send some bytes, meet a reset and return only the
/// bytes: the error is lost, and all that follows looks like a closed
/// connection. This tells whether the peer had closed it.
fn received(socket: &TcpStream) -> Option<u64> {
    /// The start of `struct tcp_info` of the kernel, which only grows.
    #[repr(C)]
    struct Info {
        _before: [u64; 16],
        bytes_received: u64,
    }

    let mut info = Info {
        _before: [0; 16],
        bytes_received: 0,
    };
    let size = mem::size_of::<Info>() as libc::socklen_t;
    let mut length = size;
    // SAFETY: the borrow keeps the socket open during the call, and the
    // kernel writes at most `length` bytes to `info`, plain integers.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            (&raw mut info).cast(),
            &raw mut length,
        )
    };
    (result == 0 && length == size).then_some(info.bytes_received)
}

fn shutdown_write(stream: &TcpStream) -> io::Result<()> {
    // SAFETY: the borrow keeps the socket open during the call.
    match unsafe { libc::shutdown(stream.as_raw_fd(), libc::SHUT_WR) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// Two connected sockets.
    async fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (near, far) = tokio::join!(TcpStream::connect(address), listener.accept());
        (near.unwrap(), far.unwrap().0)
    }

    #[tokio::test]
    async fn copies_every_byte_then_half_closes() {
        let (mut source, from) = pair().await;
        let (to, mut sink) = pair().await;
        // Far more than the pipe and the socket buffers hold at once.
        let payload: Vec<u8> = (0..8 * 1024 * 1024).map(|i: u32| (i % 251) as u8).collect();
        let expected = [b"read ahead", payload.as_slice()].concat();

        let writer = tokio::spawn(async move {
            source.write_all(&payload).await.unwrap();
            source.shutdown().await.unwrap();
            source
        });
        let reader = tokio::spawn(async move {
            let mut received = Vec::new();
            sink.read_to_end(&mut received).await.unwrap();
            (received, sink)
        });

        let counted = AtomicU64::new(0);
        copy(b"read ahead", &from, &to, None, None, |moved| {
            counted.fetch_add(moved, Ordering::Relaxed);
        })
        .await
        .unwrap();

        // `read_to_end` returning proves the write side of `to` was shut down.
        let (received, mut sink) = reader.await.unwrap();
        assert_eq!(counted.load(Ordering::Relaxed), expected.len() as u64);
        assert!(received == expected, "the payload arrived altered");

        // Only one direction closed: the other still carries data.
        let mut source = writer.await.unwrap();
        sink.write_all(b"reply").await.unwrap();
        sink.shutdown().await.unwrap();
        copy(b"", &to, &from, None, None, |_| {}).await.unwrap();
        let mut reply = Vec::new();
        source.read_to_end(&mut reply).await.unwrap();
        assert_eq!(reply, b"reply");
    }

    #[tokio::test]
    async fn silent_source_hits_the_read_limit() {
        let (_source, from) = pair().await;
        let (to, _sink) = pair().await;
        let stamp = Stamp::new();
        let limit = Some((Duration::from_millis(50), &*stamp));
        let result = copy(b"", &from, &to, limit, None, |_| {}).await;
        let Err(CopyError::Read(err)) = result else {
            panic!("the read times out: {result:?}");
        };
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn stalled_sink_hits_the_write_limit() {
        let (mut source, from) = pair().await;
        // `_sink` never reads, so the buffers of `to` fill up.
        let (to, _sink) = pair().await;
        let flood = tokio::spawn(async move {
            let chunk = vec![0; 64 * 1024];
            while source.write_all(&chunk).await.is_ok() {}
        });
        let limit = Some(Duration::from_millis(100));
        let result = copy(b"", &from, &to, None, limit, |_| {}).await;
        let Err(CopyError::Write(err)) = result else {
            panic!("the write times out: {result:?}");
        };
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        flood.abort();
    }

    #[tokio::test]
    async fn reset_another_call_consumed_is_not_an_end_of_file() {
        for reset in [true, false] {
            let (mut source, from) = pair().await;
            let (to, _sink) = pair().await;
            source.write_all(b"data").await.unwrap();
            if reset {
                source.set_zero_linger().unwrap();
            }
            drop(source);
            while reset && from.peer_addr().is_ok() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // What a write that fails does to the pending error.
            assert_eq!(from.take_error().unwrap().is_some(), reset);

            let result = copy(b"", &from, &to, None, None, |_| {}).await;
            match result {
                Err(CopyError::Read(err)) if reset => {
                    assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
                }
                result => assert!(result.is_ok() && !reset, "{reset}: {result:?}"),
            }
        }
    }

    #[tokio::test]
    async fn reset_peer_is_an_error() {
        let (source, from) = pair().await;
        let (to, _sink) = pair().await;
        // Linger 0 turns the close into a reset.
        source.set_zero_linger().unwrap();
        drop(source);
        let result = copy(b"", &from, &to, None, None, |_| {}).await;
        let Err(CopyError::Read(err)) = result else {
            panic!("the reset is read: {result:?}");
        };
        assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
    }
}
