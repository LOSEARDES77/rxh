//! Upstream selection with retries, shared by the HTTP and TCP proxies.

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rxh_core::pool::{Pool, RequestGuard, RetryPermit, SelectContext, Selection, Upstream};

/// Why no upstream connection could be made.
#[derive(Debug)]
pub(crate) enum DialError {
    /// The pool has no available member (all down, full or empty), or the
    /// request waited `queue_timeout` for one below `max_connections`.
    NoUpstream,

    /// The last attempt failed to connect.
    Connect(io::Error),
}

/// Selects an upstream and connects to it, retrying according to the pool's
/// `retries`, `try_duration` and `try_interval` settings. Without the first
/// two, a failed connection goes on to each other backend once: nothing was
/// sent, so any request can. Connection failures are reported to passive
/// health checks. The request counts as in flight
/// on the backend, within `max_connections`, until the guard is dropped.
/// A retry also needs room in the `retry_budget` of the pool; `retry_permit`
/// then counts the request as retrying until the caller drops it.
pub(crate) async fn connect_with_retries<T, F, Fut>(
    pool: &Pool,
    context: &SelectContext<'_>,
    retry_permit: &mut Option<RetryPermit>,
    connect: F,
) -> Result<(Selection, RequestGuard, T), DialError>
where
    F: FnMut(Arc<Upstream>) -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    connect_avoiding(pool, context, retry_permit, &mut Vec::new(), connect).await
}

/// [`connect_with_retries`] that passes over the backends in `tried`, as
/// long as another one is available, and adds the backends it fails to
/// connect to. A retry thus goes to another backend whatever the policy, at
/// once. When none is left, `tried` starts over after `try_interval`.
pub(crate) async fn connect_avoiding<T, F, Fut>(
    pool: &Pool,
    context: &SelectContext<'_>,
    retry_permit: &mut Option<RetryPermit>,
    tried: &mut Vec<Arc<Upstream>>,
    mut connect: F,
) -> Result<(Selection, RequestGuard, T), DialError>
where
    F: FnMut(Arc<Upstream>) -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    let settings = pool.settings();
    let started = Instant::now();
    let mut attempts = 0;
    let mut last_error: Option<DialError> = None;

    loop {
        let mut acquired = acquire(pool, context, tried).await?;
        if acquired.is_none() && (!tried.is_empty() || last_error.is_some()) {
            // Each backend once, unless the settings say otherwise.
            if settings.retries.is_none()
                && settings.try_duration.is_none()
                && let Some(error) = last_error
            {
                return Err(error);
            }
            tokio::time::sleep(settings.try_interval).await;
            tried.clear();
            acquired = acquire(pool, context, tried).await?;
        }
        let mut failed: Option<Arc<Upstream>> = None;
        let error = match acquired {
            Some((selection, guard)) => match connect(Arc::clone(&selection.upstream)).await {
                Ok(connection) => {
                    selection.upstream.clear_dial_error();
                    return Ok((selection, guard, connection));
                }
                Err(err) => {
                    selection.upstream.record_failure();
                    selection.upstream.record_dial_error(&err);
                    eprintln!(
                        "{} => dial {} failed: {err}",
                        pool.name(),
                        selection.upstream.address()
                    );
                    failed = Some(Arc::clone(&selection.upstream));
                    tried.push(selection.upstream);
                    DialError::Connect(err)
                }
            },
            None => DialError::NoUpstream,
        };

        attempts += 1;
        let retry = match (settings.try_duration, settings.retries) {
            (Some(limit), _) => started
                .elapsed()
                .checked_add(wait_before_retry(pool, tried))
                .is_some_and(|next| next < limit),
            (None, Some(retries)) => attempts <= retries,
            (None, None) => failed.is_some() && pool.has_other(tried),
        };
        if !retry || !pool.allow_retry(retry_permit) {
            return Err(error);
        }
        if let Some(upstream) = failed {
            upstream.record_retry();
        }
        last_error = Some(error);
    }
}

/// Wait before a request that failed on the backends in `tried` is sent
/// again: `try_interval` when it can only repeat one of them.
pub(crate) fn wait_before_retry(pool: &Pool, tried: &[Arc<Upstream>]) -> Duration {
    if pool.has_other(tried) {
        Duration::ZERO
    } else {
        pool.settings().try_interval
    }
}

/// [`Pool::acquire_avoiding`] for `queue_timeout` at most.
async fn acquire(
    pool: &Pool,
    context: &SelectContext<'_>,
    tried: &[Arc<Upstream>],
) -> Result<Option<(Selection, RequestGuard)>, DialError> {
    let limit = pool.settings().queue_timeout;
    let acquire = pool.acquire_avoiding(context, tried);
    tokio::time::timeout(limit, acquire).await.map_err(|_| {
        eprintln!(
            "{} => no backend below max_connections within {limit:?}",
            pool.name()
        );
        DialError::NoUpstream
    })
}
