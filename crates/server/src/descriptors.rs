//! File descriptors: how many this process may open, which bounds the
//! connections it can take, and a look at a listener without accepting.

use std::io;
#[cfg(unix)]
use std::sync::OnceLock;

use tokio::net::TcpListener;

/// Descriptors the daemon asks for when the system lets it have more. Enough
/// for every connection the default allows, and far from the values without
/// a real bound (2^30 and more) that slow down the programs hooks run.
#[cfg(unix)]
const WANTED: libc::rlim_t = 1 << 20;

/// The limits the daemon started with, once [`raise_limit`] changed them.
#[cfg(unix)]
static ORIGINAL: OnceLock<libc::rlimit> = OnceLock::new();

/// Largest default of `max_connections`: what a connection costs is memory
/// too.
const MAX_DEFAULT_CONNECTIONS: usize = 65_536;

/// Raises the soft limit of open files up to the hard one, 1048576 at most.
/// Shells start programs with a soft limit of 1024 for the sake of
/// `select(2)`, which nothing here uses. A limit that cannot be raised stays.
pub(crate) fn raise_limit() {
    #[cfg(unix)]
    if let Some(mut limit) = limit() {
        let wanted = limit.rlim_max.min(WANTED);
        if limit.rlim_cur < wanted {
            // The first run of a process that runs several is the original.
            ORIGINAL.get_or_init(|| limit);
            limit.rlim_cur = wanted;
            // SAFETY: the pointer is to a `rlimit` that lives through the call.
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) };
        }
    }
}

/// Makes `command` start its program with the limit this process was started
/// with. A program that uses `select(2)`, or that closes every descriptor it
/// could have, does badly with the raised one.
#[cfg(unix)]
pub(crate) fn restore_limit_in(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;

    let Some(original) = ORIGINAL.get() else {
        return;
    };
    // SAFETY: setrlimit(2) is a plain system call that takes no lock and
    // allocates nothing, so it may run between fork and exec, and the pointer
    // is to a `rlimit` that lives for as long as the process.
    unsafe {
        command.pre_exec(|| {
            libc::setrlimit(libc::RLIMIT_NOFILE, &raw const *original);
            Ok(())
        });
    }
}

/// `max_connections` of a TCP listener that does not set it: 7/16 of the
/// descriptors this process may open. A proxied connection takes one for the
/// client and one for the backend, and an eighth of them is left for the
/// listeners, files, health checks and connections the pools keep.
pub(crate) fn default_max_connections() -> usize {
    #[cfg(unix)]
    let limit = limit().map(|limit| limit.rlim_cur);
    #[cfg(not(unix))]
    let limit: Option<u64> = None;
    connections_for(limit)
}

/// [`default_max_connections`] with `limit` descriptors. No limit is known as
/// the largest number there is, `RLIM_INFINITY`.
fn connections_for(limit: Option<impl TryInto<usize>>) -> usize {
    limit
        .and_then(|limit| limit.try_into().ok())
        .map_or(MAX_DEFAULT_CONNECTIONS, |limit: usize| {
            (limit / 16 * 7).clamp(1, MAX_DEFAULT_CONNECTIONS)
        })
}

#[cfg(unix)]
fn limit() -> Option<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the pointer is to a `rlimit` that lives through the call.
    let result = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) };
    (result == 0).then_some(limit)
}

/// Whether `err` means that no descriptor is left, in the process or in the
/// system.
pub(crate) fn ran_out(err: &io::Error) -> bool {
    #[cfg(unix)]
    return matches!(err.raw_os_error(), Some(libc::EMFILE | libc::ENFILE));
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

/// Whether a client waits in the accept queue of `listener`.
#[cfg(unix)]
pub(crate) fn has_waiting_client(listener: &TcpListener) -> bool {
    use std::os::fd::AsRawFd;

    let mut poll = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: the pointer is to one `pollfd`, as the count says, and the
    // descriptor is open while `listener` is borrowed. A timeout of 0 makes
    // the call return at once.
    let ready = unsafe { libc::poll(&raw mut poll, 1, 0) };
    ready > 0
}

/// Unknown: as if one did.
#[cfg(not(unix))]
pub(crate) fn has_waiting_client(_listener: &TcpListener) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_leaves_room_for_the_backends_within_bounds() {
        assert_eq!(connections_for(Some(1024_u64)), 448);
        assert_eq!(connections_for(Some(20_000_u64)), 8_750);
        assert_eq!(connections_for(Some(1_048_576_u64)), 65_536);
        // No limit, or none known.
        assert_eq!(connections_for(Some(u64::MAX)), 65_536);
        assert_eq!(connections_for(None::<u64>), 65_536);
        // A server that takes nobody is no use, however few there are.
        assert_eq!(connections_for(Some(1_u64)), 1);
        assert_eq!(connections_for(Some(0_u64)), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_waiting_client_is_seen_without_accepting_it() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        assert!(!has_waiting_client(&listener));
        let _client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        assert!(has_waiting_client(&listener));
        listener.accept().await.unwrap();
        assert!(!has_waiting_client(&listener));
    }
}
