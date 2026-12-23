//! The open HTTP connections of a listener, to close the ones idle for longest
//! when `max_connections` leaves no room for a new client.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::http::service::Activity;

/// Time without a request in flight after which a connection may be closed
/// for a new client. A client that has just connected, or that sends one
/// request after the other, is not idle.
const MIN_IDLE: Duration = Duration::from_secs(1);

/// The connections closed at once are one in this many of the open ones, so
/// that looking at all of them is rare on a listener that stays full.
const BATCH: usize = 64;

/// Open HTTP connections of one listener, of its replicas and of its HTTP/3
/// side: all that count against the same `max_connections`.
#[derive(Debug, Default)]
pub(crate) struct Connections {
    /// By the address of the value, which is unique while it is here.
    open: Mutex<HashMap<usize, Arc<Activity>>>,
}

impl Connections {
    /// Lists a connection until the guard is dropped.
    pub(crate) fn list(&self, activity: &Arc<Activity>) -> Listed<'_> {
        let key = Arc::as_ptr(activity).addr();
        self.lock().insert(key, Arc::clone(activity));
        Listed {
            connections: self,
            key,
        }
    }

    /// Asks the connections idle for longest to close, one or a small share
    /// of all. Returns how many were asked, none if no connection is idle.
    pub(crate) fn close_oldest_idle(&self) -> usize {
        let open = self.lock();
        let mut idle: Vec<(Duration, Arc<Activity>)> = open
            .values()
            .filter_map(|activity| Some((activity.idle()?, Arc::clone(activity))))
            .filter(|(idle, _)| *idle >= MIN_IDLE)
            .collect();
        let count = open.len().div_ceil(BATCH).min(idle.len());
        drop(open);
        if count == 0 {
            return 0;
        }
        idle.select_nth_unstable_by(count - 1, |(a, _), (b, _)| b.cmp(a));
        for (_, activity) in &idle[..count] {
            activity.ask_to_close();
        }
        count
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<usize, Arc<Activity>>> {
        // Every change is one call: a panic leaves the map whole.
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One connection of [`Connections`].
pub(crate) struct Listed<'a> {
    connections: &'a Connections,
    key: usize,
}

impl Drop for Listed<'_> {
    fn drop(&mut self) {
        self.connections.lock().remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_connection_idle_for_longest_is_asked_first() {
        let connections = Connections::default();
        let activities: Vec<Arc<Activity>> = (0..3)
            .map(|_| {
                std::thread::sleep(Duration::from_millis(20));
                Arc::new(Activity::new())
            })
            .collect();
        let mut listed: Vec<Listed<'_>> = activities
            .iter()
            .rev()
            .map(|activity| connections.list(activity))
            .collect();
        assert_eq!(connections.close_oldest_idle(), 0, "too young");

        std::thread::sleep(MIN_IDLE);
        let asked = || {
            let asked: Vec<bool> = activities.iter().map(|a| a.idle().is_none()).collect();
            asked
        };
        assert_eq!(connections.close_oldest_idle(), 1);
        assert_eq!(asked(), [true, false, false]);
        assert_eq!(connections.close_oldest_idle(), 1);
        assert_eq!(asked(), [true, true, false]);

        // The last one listed is the first activity.
        drop(listed.pop());
        assert_eq!(connections.lock().len(), 2);
    }
}
