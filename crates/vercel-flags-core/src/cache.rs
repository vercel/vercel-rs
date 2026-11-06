//! The cached datafile and when to refresh it.
//!
//! Reads never lock: the current entry is an `ArcSwap`, and concurrent
//! readers that need a fetch share one through [`Flight`].

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use arc_swap::ArcSwapOption;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::client::Inner;
use crate::request::RequestInfo;
use crate::{Datafile, Error};

/// How fresh polled or fetched data is without a live stream: the polling
/// interval plus the fetch deadline, as in `@vercel/flags-core`.
pub(crate) const FRESH_FOR: Duration = Duration::from_secs(40);

/// Where the cached datafile came from (reported with config reads).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    /// Given to the builder (embedded at build time).
    Provided,
    /// Fetched over HTTP or received on the stream.
    Fetched,
}

pub(crate) struct Entry {
    pub(crate) datafile: Datafile,
    pub(crate) origin: Origin,
}

/// Freshness of a cached entry for one read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Freshness {
    Fresh,
    /// Served now; refreshed in the background (the next `flush`/`sync`).
    Stale,
    /// Must be refreshed before serving.
    Expired,
}

/// A read's outcome, with what the usage report needs to know.
pub(crate) struct Read {
    pub(crate) datafile: Datafile,
    pub(crate) origin: Origin,
    /// Definitions were cached before the read (`HIT`, not blocking).
    pub(crate) cached: bool,
}

pub(crate) struct Cache {
    pub(crate) entry: ArcSwapOption<Entry>,
    /// Milliseconds since `epoch` (negative: before it) when a source last
    /// confirmed or replaced the datafile; [`UNKNOWN_AGE`] if never. Kept
    /// apart from the entry so confirming never swaps the datafile (and
    /// cannot put back an older one).
    confirmed: AtomicI64,
    /// Bumped whenever a source delivers or confirms data: a fetch that
    /// fails after a newer success must not mark the cache as failing.
    recoveries: AtomicU64,
    /// The highest version header seen (`f64` bits; positive finite values
    /// order like their bits): only a request at least this new confirms.
    highest_observed: AtomicU64,
    /// Milliseconds since `epoch` of the first consecutive failure; 0 = none.
    failing_since: AtomicU64,
    epoch: Instant,
    /// A stale read asked for a refresh that `flush`/`sync` performs.
    pub(crate) refresh_pending: AtomicBool,
    pub(crate) flight: Flight,
}

impl Cache {
    pub(crate) fn new(provided: Option<Datafile>) -> Self {
        let now = Instant::now();
        Self {
            // A provided datafile is as old as its `fetchedAt` says. Without
            // it the age is unknown and the first read fetches, serving the
            // datafile if that fails: TS refreshes in the background instead,
            // but a Rust client has no background task to do it.
            confirmed: AtomicI64::new(
                provided
                    .as_ref()
                    .and_then(Datafile::fetched_at)
                    .map_or(UNKNOWN_AGE, |fetched_at| {
                        -((crate::report::now_ms() as f64 - fetched_at).max(0.0) as i64)
                    }),
            ),
            recoveries: AtomicU64::new(0),
            entry: ArcSwapOption::new(provided.map(|datafile| {
                Arc::new(Entry {
                    datafile,
                    origin: Origin::Provided,
                })
            })),
            highest_observed: AtomicU64::new(0),
            failing_since: AtomicU64::new(0),
            epoch: now,
            refresh_pending: AtomicBool::new(false),
            flight: Flight::default(),
        }
    }

    pub(crate) fn current(&self) -> Option<Arc<Entry>> {
        self.entry.load_full()
    }

    /// Stores `incoming` if it is newer than the cached datafile (by
    /// `configUpdatedAt`, or always when either version is missing, as in
    /// `@vercel/flags-core`); otherwise keeps the cached one. Either way the
    /// source answered, so the entry's age restarts and failures clear.
    pub(crate) fn accept(&self, incoming: Datafile) {
        let incoming = Arc::new(Entry {
            datafile: incoming,
            origin: Origin::Fetched,
        });
        // Compare against the latest entry, so a concurrent update is never
        // overwritten by an older datafile.
        self.entry.rcu(|current| match current {
            Some(current) if !is_newer(&incoming.datafile, &current.datafile) => {
                Some(Arc::clone(current))
            }
            _ => Some(Arc::clone(&incoming)),
        });
        self.confirm();
    }

    /// A source confirmed the cached datafile is current (an equal version
    /// header, a stream `primed` or `ping`).
    pub(crate) fn confirm(&self) {
        self.recoveries.fetch_add(1, Ordering::AcqRel);
        self.renew();
    }

    /// A request's version header matched: renews the age and clears
    /// failures, but does not supersede a running fetch (the request may be
    /// older than the fetch).
    fn renew(&self) {
        self.confirmed
            .store(self.elapsed_ms() as i64, Ordering::Relaxed);
        self.recovered();
    }

    /// How long since a source last confirmed the datafile (`Duration::MAX`
    /// if unknown).
    pub(crate) fn age(&self) -> Duration {
        match self.confirmed.load(Ordering::Relaxed) {
            UNKNOWN_AGE => Duration::MAX,
            confirmed => {
                let age = (self.elapsed_ms() as i64).saturating_sub(confirmed).max(0);
                Duration::from_millis(age as u64)
            }
        }
    }

    /// The recovery generation; see `recoveries`.
    pub(crate) fn generation(&self) -> u64 {
        self.recoveries.load(Ordering::Acquire)
    }

    /// Whether `version` is still the highest version header seen.
    fn is_highest(&self, version: f64) -> bool {
        self.highest_observed.load(Ordering::Relaxed) == version.to_bits()
    }

    /// Records a request's version header, keeping the highest seen, so an
    /// older request cannot undo a newer one's invalidation.
    fn observe_version(&self, version: f64) {
        self.highest_observed
            .fetch_max(version.to_bits(), Ordering::Relaxed);
    }

    fn elapsed_ms(&self) -> u64 {
        (Instant::now() - self.epoch).as_millis() as u64
    }

    fn is_failing(&self) -> bool {
        self.failing_since.load(Ordering::Relaxed) != 0
    }

    pub(crate) fn recovered(&self) {
        self.failing_since.store(0, Ordering::Relaxed);
    }

    pub(crate) fn failed(&self) {
        let now = self.elapsed_ms().max(1);
        let _ = self
            .failing_since
            .compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Whether stale-if-error still allows serving cached data.
    pub(crate) fn may_serve_after_error(&self, window: Option<Duration>) -> bool {
        let since = self.failing_since.load(Ordering::Relaxed);
        match window {
            None => true,
            Some(_) if since == 0 => true,
            Some(window) => {
                let failing_for =
                    (Instant::now() - self.epoch).saturating_sub(Duration::from_millis(since));
                failing_for <= window
            }
        }
    }
}

/// `Cache::confirmed` before any source confirmed the datafile.
const UNKNOWN_AGE: i64 = i64::MIN;

/// The version guard for incoming datafiles.
fn is_newer(incoming: &Datafile, current: &Datafile) -> bool {
    match (incoming.config_updated_at(), current.config_updated_at()) {
        (Some(new), Some(old)) => new > old,
        _ => true,
    }
}

/// One shared datafile fetch at a time: concurrent readers that need a
/// refresh wait for the leader's result instead of fetching again.
#[derive(Default)]
pub(crate) struct Flight {
    in_flight: AtomicBool,
    generation: AtomicU64,
    done: Notify,
    last: ArcSwapOption<FlightResult>,
}

struct FlightResult {
    generation: u64,
    error: Option<Arc<Error>>,
}

/// Resets the flight even if the leader's future is dropped mid-fetch, so
/// waiters retry instead of waiting forever.
struct FlightGuard<'a>(&'a Flight);

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        self.0.in_flight.store(false, Ordering::Release);
        self.0.done.notify_waiters();
    }
}

impl Inner {
    /// Fetches and stores the datafile, shared with concurrent callers.
    pub(crate) async fn refresh(&self, request: Option<&RequestInfo>) -> Result<(), Arc<Error>> {
        let flight = &self.cache.flight;
        loop {
            let mut notified = pin!(flight.done.notified());
            notified.as_mut().enable();
            let generation = flight.generation.load(Ordering::Acquire);
            if flight
                .in_flight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let guard = FlightGuard(flight);
                let result = self.fetch_and_store(request).await.map_err(Arc::new);
                let generation = flight.generation.fetch_add(1, Ordering::AcqRel) + 1;
                flight.last.store(Some(Arc::new(FlightResult {
                    generation,
                    error: result.as_ref().err().cloned(),
                })));
                drop(guard);
                return result;
            }
            notified.await;
            if let Some(last) = flight.last.load_full()
                && last.generation > generation
            {
                return last.error.clone().map_or(Ok(()), Err);
            }
            // The leader was cancelled; try again (possibly as the leader).
        }
    }

    async fn fetch_and_store(&self, request: Option<&RequestInfo>) -> crate::Result<()> {
        let generation = self.cache.generation();
        let fetched = self.fetch_datafile(request).await;
        // The stream delivered or confirmed data meanwhile, so this fetch's
        // outcome is stale (`flags-core` cancels such fetches).
        if self.cache.generation() != generation {
            return Ok(());
        }
        match fetched {
            Ok(datafile) => {
                self.cache.accept(datafile);
                self.unauthorized.store(false, Ordering::Relaxed);
                Ok(())
            }
            Err(err) => {
                // A rejected or missing credential suspends usage reports
                // until a source delivers data again.
                if err.is_unauthorized() || err.is_missing_credentials() {
                    self.unauthorized.store(true, Ordering::Relaxed);
                }
                self.cache.failed();
                tracing::warn!(error = %err, "failed to fetch the Vercel Flags datafile");
                Err(err)
            }
        }
    }

    // @lat: [[flags#Crates#Core Crate#Hosting Modes]]
    /// The datafile for one read, refreshing first when it is missing or
    /// expired.
    pub(crate) async fn read(&self, request: Option<&RequestInfo>) -> Result<Read, Arc<Error>> {
        let Some(entry) = self.cache.current() else {
            if self.offline {
                return Err(Arc::new(Error::Offline));
            }
            self.refresh(request).await?;
            let entry = self
                .cache
                .current()
                .ok_or_else(|| Arc::new(Error::Offline))?;
            return Ok(Read {
                datafile: entry.datafile.clone(),
                origin: entry.origin,
                cached: false,
            });
        };
        let served = |entry: &Entry| Read {
            datafile: entry.datafile.clone(),
            origin: entry.origin,
            cached: true,
        };
        if self.offline {
            return Ok(served(&entry));
        }
        let may_serve = self.cache.may_serve_after_error(self.stale_if_error);
        let freshness = match self.freshness(&entry, request) {
            // Stale-if-error bounds every serve.
            Freshness::Fresh | Freshness::Stale if !may_serve => Freshness::Expired,
            // After a failure, reads keep serving and retry in the background
            // instead of each waiting for a fetch, as in TS.
            Freshness::Expired if may_serve && self.cache.is_failing() => Freshness::Stale,
            freshness => freshness,
        };
        match freshness {
            Freshness::Fresh => Ok(served(&entry)),
            Freshness::Stale => {
                self.request_refresh();
                Ok(served(&entry))
            }
            Freshness::Expired => match self.refresh(request).await {
                Ok(()) => Ok(served(&self.cache.current().unwrap_or(entry))),
                Err(_) if self.cache.may_serve_after_error(self.stale_if_error) => {
                    Ok(served(&entry))
                }
                Err(err) => Err(err),
            },
        }
    }

    fn freshness(&self, entry: &Entry, request: Option<&RequestInfo>) -> Freshness {
        let age = self.cache.age();
        // On Vercel, the request's version header says whether we are current.
        if self.version_headers
            && let Some(expected) = request.and_then(|r| r.version_for(entry.datafile.project_id()))
            && let Some(current) = entry.datafile.config_updated_at()
        {
            self.cache.observe_version(expected);
            if expected <= current {
                // An older request does not confirm: a newer one may already
                // know the cache is behind.
                if expected == current && self.cache.is_highest(expected) {
                    self.cache.renew();
                }
                return Freshness::Fresh;
            }
            return if !self.swr.is_zero() && age <= self.swr {
                Freshness::Stale
            } else {
                Freshness::Expired
            };
        }
        // A live stream keeps the cache current; reads never wait.
        if self.sync.live.load(Ordering::Relaxed) {
            return Freshness::Fresh;
        }
        if age <= FRESH_FOR {
            Freshness::Fresh
        } else if age <= FRESH_FOR.saturating_add(self.swr) {
            Freshness::Stale
        } else {
            Freshness::Expired
        }
    }

    /// Asks `sync()` (or the next `flush()`) to refresh in the background.
    pub(crate) fn request_refresh(&self) {
        self.cache.refresh_pending.store(true, Ordering::Relaxed);
        self.sync.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn datafile(updated_at: Option<u64>, revision: u64) -> Datafile {
        let mut json = serde_json::json!({
            "projectId": "prj_test",
            "environment": "production",
            "revision": revision,
            "definitions": {},
        });
        if let Some(updated_at) = updated_at {
            json["configUpdatedAt"] = updated_at.into();
        }
        Datafile::from_json(json.to_string().as_bytes()).unwrap()
    }

    fn revision(cache: &Cache) -> Option<u64> {
        cache.current().and_then(|entry| entry.datafile.revision())
    }

    // @lat: [[tests#vercel-flags-core#Datafiles only move forward]]
    #[test]
    fn datafiles_only_move_forward() {
        let cache = Cache::new(None);
        cache.accept(datafile(Some(2000), 2));
        cache.accept(datafile(Some(1000), 1));
        assert_eq!(revision(&cache), Some(2), "older versions are ignored");
        // Without a version on either side, the incoming datafile wins.
        cache.accept(datafile(None, 3));
        assert_eq!(revision(&cache), Some(3));
        cache.accept(datafile(None, 4));
        assert_eq!(revision(&cache), Some(4));
        // Confirming renews the age without touching the datafile.
        cache.confirm();
        assert_eq!(revision(&cache), Some(4));
        assert!(cache.age() < Duration::from_secs(1));
    }
}
