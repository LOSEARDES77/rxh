//! The connections open to one listener of the admin API: at most
//! [`MAX_CONNECTIONS`], because each takes a descriptor the proxy needs too.
//!
//! Anybody who reaches the listener may open connections, so a full table
//! does not refuse the next one: that would let whoever fills it lock an
//! administrator out. It closes the one that matters least, see
//! [`Entry::rank`].

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use tokio::sync::oneshot;

/// Connections open at a time on one listener. A browser opens six at most,
/// and each command of the CLI one.
pub(crate) const MAX_CONNECTIONS: usize = 64;

/// Connections of one source that are nothing out of the ordinary: only one
/// with more goes before the others when room is needed.
const FAIR_SHARE: usize = 8;

/// Who sent the last request of a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Standing {
    /// Nobody known, or no request yet.
    Unknown,
    /// A signed-in user without the `admin` role.
    User,
    /// An administrator.
    Admin,
}

#[derive(Debug)]
struct Entry {
    /// `None` on a unix socket.
    source: Option<IpAddr>,
    standing: Standing,
    /// A request is being answered.
    is_busy: bool,
    /// When it was accepted or, once its caller is known, last used.
    since: Instant,
    /// Dropped with the entry, which closes the connection.
    _close: oneshot::Sender<()>,
}

impl Entry {
    /// What goes first when room is needed, the lowest: whoever has not said
    /// who it is, then connections between two requests, which a client opens
    /// again without a notice, then requests of users. `None` for the
    /// request of an administrator, which is never cut.
    fn rank(&self) -> Option<u8> {
        match (self.standing, self.is_busy) {
            (Standing::Unknown, _) => Some(0),
            (_, false) => Some(1),
            (Standing::User, true) => Some(2),
            (Standing::Admin, true) => None,
        }
    }
}

#[derive(Debug, Default)]
struct Table {
    next: u64,
    entries: BTreeMap<u64, Entry>,
}

impl Table {
    /// The connection to close for a new one. Among those of the lowest
    /// rank, one of the source with the most of them, past [`FAIR_SHARE`],
    /// and of those the oldest.
    fn victim(&self) -> Option<u64> {
        let mut counts: BTreeMap<(u8, Option<IpAddr>), usize> = BTreeMap::new();
        for entry in self.entries.values() {
            if let Some(rank) = entry.rank() {
                *counts.entry((rank, entry.source)).or_default() += 1;
            }
        }
        let candidates = self.entries.iter().filter_map(|(id, entry)| {
            let rank = entry.rank()?;
            let count = counts[&(rank, entry.source)].max(FAIR_SHARE);
            Some(((rank, Reverse(count), entry.since), *id))
        });
        candidates.min().map(|(_, id)| id)
    }
}

/// The open connections of one listener.
#[derive(Debug, Default)]
pub(crate) struct Connections(Mutex<Table>);

impl Connections {
    /// Takes in a connection from `source`, closing another one when there
    /// are [`MAX_CONNECTIONS`]. `None` when none of them may be closed.
    pub(crate) fn admit(self: &Arc<Self>, source: Option<IpAddr>) -> Option<Connection> {
        let (close, closed) = oneshot::channel();
        let mut table = self.table();
        if table.entries.len() >= MAX_CONNECTIONS {
            let victim = table.victim()?;
            table.entries.remove(&victim);
        }
        let id = table.next;
        table.next += 1;
        let entry = Entry {
            source: source.map(network),
            standing: Standing::Unknown,
            is_busy: false,
            since: Instant::now(),
            _close: close,
        };
        table.entries.insert(id, entry);
        let slot = Arc::new(Slot {
            connections: Arc::clone(self),
            id,
        });
        Some(Connection { slot, closed })
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        // Every change is one insertion, removal or assignment.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One client: an IPv4 address, or the /64 an IPv6 client picks its
/// addresses from.
fn network(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(address) => IpAddr::V6((address.to_bits() >> 64 << 64).into()),
        address => address,
    }
}

/// A connection that was taken in.
#[derive(Debug)]
pub(crate) struct Connection {
    slot: Arc<Slot>,
    closed: oneshot::Receiver<()>,
}

impl Connection {
    #[cfg(test)]
    pub(crate) fn into_slot(self) -> Arc<Slot> {
        self.slot
    }

    /// Runs `serve`, which serves the connection, until it ends or its place
    /// is needed.
    pub(crate) async fn run<F: Future<Output = ()>>(self, serve: impl FnOnce(Arc<Slot>) -> F) {
        let serve = serve(Arc::clone(&self.slot));
        tokio::select! {
            () = serve => {}
            _ = self.closed => {}
        }
    }
}

/// The place of a connection, given back on drop.
#[derive(Debug)]
pub(crate) struct Slot {
    connections: Arc<Connections>,
    id: u64,
}

impl Slot {
    /// A request of a caller with `standing` starts. It ends when the
    /// result is dropped.
    pub(crate) fn request(self: &Arc<Self>, standing: Standing) -> Busy {
        self.update(|entry| {
            entry.standing = standing;
            entry.is_busy = true;
        });
        Busy(Arc::clone(self))
    }

    fn update(&self, change: impl FnOnce(&mut Entry)) {
        if let Some(entry) = self.connections.table().entries.get_mut(&self.id) {
            change(entry);
            if entry.standing > Standing::Unknown {
                entry.since = Instant::now();
            }
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.connections.table().entries.remove(&self.id);
    }
}

/// A request that is being answered.
#[derive(Debug)]
pub(crate) struct Busy(Arc<Slot>);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.update(|entry| entry.is_busy = false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(last: u8) -> Option<IpAddr> {
        Some(IpAddr::from([192, 0, 2, last]))
    }

    fn admit(connections: &Arc<Connections>, source: Option<IpAddr>) -> Connection {
        connections.admit(source).expect("there is room")
    }

    fn is_closed(connection: &mut Connection) -> bool {
        connection.closed.try_recv() == Err(oneshot::error::TryRecvError::Closed)
    }

    /// Connections from `source` until the table is full.
    fn fill(connections: &Arc<Connections>, source: Option<IpAddr>) -> Vec<Connection> {
        let room = MAX_CONNECTIONS - connections.table().entries.len();
        (0..room).map(|_| admit(connections, source)).collect()
    }

    #[test]
    fn a_full_table_closes_the_oldest_unknown_connection() {
        for source in [None, address(1)] {
            let connections = Arc::new(Connections::default());
            let mut known = admit(&connections, source);
            drop(known.slot.request(Standing::User));
            let mut flood = fill(&connections, source);
            let mut new = admit(&connections, source);
            assert!(is_closed(&mut flood[0]));
            assert!(!is_closed(&mut flood[1]) && !is_closed(&mut known) && !is_closed(&mut new));
            assert_eq!(connections.table().entries.len(), MAX_CONNECTIONS);
        }
    }

    #[test]
    fn a_flood_of_one_source_closes_its_own_connections() {
        let connections = Arc::new(Connections::default());
        let mut quiet = admit(&connections, address(2));
        let _flood = fill(&connections, address(1));
        for _ in 0..2 * MAX_CONNECTIONS {
            std::mem::forget(admit(&connections, address(1)));
        }
        assert!(!is_closed(&mut quiet));

        // The addresses of one IPv6 network are one source.
        let connections = Arc::new(Connections::default());
        let mut quiet = admit(&connections, address(2));
        for host in 0..2 * MAX_CONNECTIONS as u128 {
            let source = IpAddr::V6((0x2001_0db8_u128 << 96 | host).into());
            std::mem::forget(admit(&connections, Some(source)));
        }
        assert!(!is_closed(&mut quiet));
    }

    #[test]
    fn a_few_connections_do_not_count_against_their_source() {
        // The browser of an administrator that signs in, among as many
        // sources as there is room for.
        let connections = Arc::new(Connections::default());
        let _others: Vec<Connection> = (0..MAX_CONNECTIONS as u8 - 2)
            .map(|last| admit(&connections, address(last)))
            .collect();
        let mut page = [(); 6].map(|()| admit(&connections, address(200)));
        assert!(!page.iter_mut().any(is_closed));
    }

    #[test]
    fn the_request_of_an_administrator_is_not_cut() {
        let connections = Arc::new(Connections::default());
        let mut open = fill(&connections, address(1));
        let _busy: Vec<Busy> = open
            .iter()
            .map(|connection| connection.slot.request(Standing::Admin))
            .collect();
        assert!(connections.admit(address(2)).is_none());

        // The request of a user is, and before it an idle connection.
        open[7].slot.update(|entry| entry.standing = Standing::User);
        open[9].slot.update(|entry| entry.is_busy = false);
        let next = admit(&connections, address(2));
        assert!(is_closed(&mut open[9]) && !is_closed(&mut open[7]));
        let _next = next.slot.request(Standing::Admin);
        let _last = admit(&connections, address(2));
        assert!(is_closed(&mut open[7]));
    }

    #[test]
    fn a_closed_connection_leaves_its_place() {
        let connections = Arc::new(Connections::default());
        let open = fill(&connections, None);
        drop(open);
        assert!(connections.table().entries.is_empty());
    }
}
