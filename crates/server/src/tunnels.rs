//! Open tunnels: upgraded connections (WebSockets), which outlive the
//! listener that accepted them. A reload leaves them alone, so nothing but
//! the end of a process or of a runtime has to wait for them.

use std::cell::RefCell;
use std::sync::LazyLock;

use tokio::sync::watch;
use tokio::time::{self, Instant};

/// Tunnels of the process.
#[derive(Debug, Default)]
struct Open {
    all: usize,
    /// The ones that `stream_close_delay` ends once their listener stopped.
    closing: usize,
}

static OPEN: LazyLock<watch::Sender<Open>> = LazyLock::new(watch::Sender::default);

thread_local! {
    /// Tunnels opened on this thread, for the per core runtimes.
    static LOCAL: RefCell<watch::Sender<usize>> = RefCell::default();
}

/// Counts one tunnel as open until dropped.
pub(crate) struct Tunnel {
    closes: bool,
    local: watch::Sender<usize>,
}

impl Tunnel {
    /// `closes` tells that `stream_close_delay` ends the tunnel. On a per
    /// core runtime, must be called on its thread.
    pub(crate) fn open(closes: bool) -> Self {
        OPEN.send_modify(|open| {
            open.all += 1;
            open.closing += usize::from(closes);
        });
        let local = LOCAL.with_borrow(watch::Sender::clone);
        local.send_modify(|count| *count += 1);
        Self { closes, local }
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        OPEN.send_modify(|open| {
            open.all -= 1;
            open.closing -= usize::from(self.closes);
        });
        self.local.send_modify(|count| *count -= 1);
    }
}

/// Waits for the tunnels of the process before it exits: for all of them
/// until `deadline`, the end of `grace_period`. Without one, only for those
/// with a `stream_close_delay`, since the others may never end.
pub(crate) async fn finish(deadline: Option<Instant>) {
    let mut open = OPEN.subscribe();
    let ended = |open: &Open| match deadline {
        Some(_) => open.all == 0,
        None => open.closing == 0,
    };
    if ended(&open.borrow()) {
        return;
    }
    println!("Main => Waiting for the open tunnels");
    // The sender is a static: waiting cannot fail.
    let ended = open.wait_for(ended);
    match deadline {
        Some(deadline) => {
            if time::timeout_at(deadline, ended).await.is_err() {
                eprintln!("Main => Grace period over, closing the open tunnels");
            }
        }
        None => {
            let _ = ended.await;
        }
    }
}

/// Waits until every tunnel opened on this thread ended.
pub(crate) async fn finish_local() {
    let mut open = LOCAL.with_borrow(watch::Sender::subscribe);
    let _ = open.wait_for(|count| *count == 0).await;
}
