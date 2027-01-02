//! Race only the public GETs. No worker gets a ticket, a registration,
//! an ID or a reference to the route cache. Only the winner can issue a POST.
use super::{Issue, ROUTE_TTL, check};
use crossbeam_channel::{RecvTimeoutError, bounded};
use std::{
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const STAGGER: Duration = Duration::from_millis(400);
const MAX_WAIT: Duration = Duration::from_secs(14);
const CANCEL_POLL: Duration = Duration::from_millis(40);
type Cached = Option<(Instant, Ipv4Addr)>;

// A synchronous DNS or TLS call may still be completing after the caller
// has gone away. Don't wait for it, or let it initiate another GET.
struct Done(Arc<AtomicBool>);
impl Drop for Done {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn retry_read<T>(
    done: &AtomicBool,
    mut read: impl FnMut() -> Result<T, Issue>,
) -> Result<T, Issue> {
    check(done)?;
    match read() {
        Err(Issue::Offline) => {
            check(done)?;
            read()
        }
        result => result,
    }
}

pub(super) fn choose<T: Send + 'static>(
    stop: &AtomicBool,
    cache: &Mutex<Cached>,
    health: impl Fn(Option<Ipv4Addr>) -> Result<T, Issue> + Send + Clone + 'static,
    metadata: impl Fn() -> Result<Ipv4Addr, Issue> + Send + Clone + 'static,
) -> Result<T, Issue> {
    check(stop)?;
    let start = Instant::now();
    let previous = *cache.lock().unwrap();
    let cached = previous.filter(|(at, _)| start.saturating_duration_since(*at) < ROUTE_TTL);
    let done = Done(Arc::new(AtomicBool::new(false)));
    let (tx, rx) = bounded(2);
    let launch = |alternate| {
        let (send, done) = (tx.clone(), done.0.clone());
        let (health, metadata) = (health.clone(), metadata.clone());
        let probe = move || {
            check(&done)?;
            if !alternate {
                return Ok((health(None)?, None));
            }
            if let Some((_, ip)) = cached {
                match health(Some(ip)) {
                    Ok(service) => return Ok((service, cached)),
                    Err(Issue::Offline) => (),
                    Err(other) => return Err(other),
                }
            }
            let ip = retry_read(&done, metadata)?;
            let service = retry_read(&done, || health(Some(ip)))?;
            Ok((service, Some((Instant::now(), ip))))
        };
        if thread::Builder::new()
            .name("remora-id-path".into())
            .spawn(move || {
                let _ = send.send(probe());
            })
            .is_err()
        {
            let _ = tx.send(Err(Issue::Offline));
        }
    };

    launch(cached.is_some());
    let mut second = false;
    let mut failure = None;
    loop {
        check(stop)?;
        let elapsed = start.elapsed();
        if elapsed >= MAX_WAIT {
            return Err(failure.unwrap_or(Issue::Offline));
        }
        if !second && (failure.is_some() || elapsed >= STAGGER) {
            launch(cached.is_none());
            second = true;
        }
        let wait = if second { MAX_WAIT } else { STAGGER };
        let reply = rx.recv_timeout(CANCEL_POLL.min(wait - elapsed));
        check(stop)?;
        match reply {
            Ok(Ok((service, selected))) => {
                let mut value = cache.lock().unwrap();
                if *value == previous {
                    *value = selected;
                }
                return Ok(service);
            }
            Ok(Err(err)) => match failure {
                None => failure = Some(err),
                Some(first) => {
                    return Err(match (first, err) {
                        (Issue::Busy, _) | (_, Issue::Busy) => Issue::Busy,
                        (Issue::BadReply, _) | (_, Issue::BadReply) => Issue::BadReply,
                        _ => Issue::Offline,
                    });
                }
            },
            Err(RecvTimeoutError::Disconnected) => return Err(Issue::Offline),
            Err(RecvTimeoutError::Timeout) => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    const OTHER: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);
    const OLD: Ipv4Addr = Ipv4Addr::new(1, 0, 0, 1);

    #[test]
    fn preferred_path_succeeds_without_reading_metadata_or_renewing_cache() {
        let fresh = Some((Instant::now(), OTHER));
        for (saved, wanted) in [(None, None), (fresh, Some(OTHER))] {
            let cache = Mutex::new(saved);
            let touched = Arc::new(AtomicBool::new(false));
            let marker = touched.clone();
            let service = choose(&AtomicBool::new(false), &cache, Ok, move || {
                marker.store(true, Ordering::Release);
                Err(Issue::Offline)
            });
            assert_eq!(service, Ok(wanted));
            assert_eq!(*cache.lock().unwrap(), saved);
            assert!(!touched.load(Ordering::Acquire));
        }
    }

    #[test]
    fn stalled_primary_does_not_hold_up_fallback_or_replace_the_winner() {
        let cache = Mutex::new(None);
        let (unblock, wait) = bounded(1);
        let (closed, finished) = bounded(1);
        let result = choose(
            &AtomicBool::new(false),
            &cache,
            move |address| {
                if address.is_none() {
                    let _ = wait.recv_timeout(Duration::from_secs(5));
                    let _ = closed.send(());
                }
                Ok(address)
            },
            || Ok(OTHER),
        );
        assert_eq!(result, Ok(Some(OTHER)));
        assert!(finished.is_empty());
        unblock.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(cache.lock().unwrap().unwrap().1, OTHER);
    }

    #[test]
    fn error_on_fallback_does_not_preempt_a_successful_primary() {
        let (signal, go) = bounded(1);
        let result = choose(
            &AtomicBool::new(false),
            &Mutex::new(None),
            move |address| {
                go.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(address)
            },
            move || {
                signal.send(()).unwrap();
                Err(Issue::BadReply)
            },
        );
        assert_eq!(result, Ok(None));
    }

    #[test]
    fn expired_route_is_ignored_and_a_transport_failure_gets_one_retry() {
        let cache = Mutex::new(Some((Instant::now() - ROUTE_TTL, OLD)));
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let service = choose(
            &AtomicBool::new(false),
            &cache,
            |address| {
                if address == Some(OTHER) {
                    Ok(())
                } else {
                    Err(Issue::Offline)
                }
            },
            move || match counter.fetch_add(1, Ordering::Relaxed) {
                0 => Err(Issue::Offline),
                _ => Ok(OTHER),
            },
        );
        assert_eq!(service, Ok(()));
        assert_eq!(cache.lock().unwrap().unwrap().1, OTHER);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn cancellation_during_metadata_lookup_prevents_another_get() {
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let (resume, next) = bounded(1);
        let (finished, health) = bounded(1);
        let service = choose(
            &stop,
            &Mutex::new(None),
            move |address| {
                if address.is_some() {
                    finished.send(()).unwrap();
                }
                Err::<(), _>(Issue::Offline)
            },
            move || {
                cancel.store(true, Ordering::Release);
                let _ = next.recv_timeout(Duration::from_secs(5));
                Ok(OTHER)
            },
        );
        assert_eq!(service, Err(Issue::Offline));
        resume.send(()).unwrap();
        assert_eq!(
            health.recv_timeout(Duration::from_secs(2)),
            Err(RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn both_routes_failed_preserves_status_and_limits_retries() {
        for (error, expected) in [(Issue::Busy, 1), (Issue::BadReply, 1), (Issue::Offline, 2)] {
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let cache = Mutex::new(None);
            let result = choose(
                &AtomicBool::new(false),
                &cache,
                move |address| {
                    if address.is_some() {
                        count.fetch_add(1, Ordering::Relaxed);
                        return Err(error);
                    }
                    Err::<(), _>(Issue::Offline)
                },
                || Ok(OTHER),
            );
            assert_eq!(result, Err(error));
            assert_eq!(calls.load(Ordering::Relaxed), expected);
            assert!(cache.lock().unwrap().is_none());
        }
    }
}
