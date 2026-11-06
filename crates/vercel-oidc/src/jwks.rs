//! Vercel's published signing keys (`/.well-known/jwks`), cached and
//! refetched when a token names a key not seen yet.

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use arc_swap::ArcSwapOption;
use base64::Engine as _;
use serde_json::Value;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::{Error, Result};

/// Keys are trusted this long after a fetch.
const TTL: Duration = Duration::from_secs(10 * 60);
/// After a fetch that failed or still lacked the key, no fetch for this long,
/// so a burst of unknown `kid`s or an outage costs one request per interval.
const THROTTLE: Duration = Duration::from_secs(30);
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BYTES: usize = 512 * 1024;

/// An RSA public key: big-endian modulus and exponent.
#[derive(Clone)]
pub(crate) struct RsaKey {
    pub(crate) n: Vec<u8>,
    pub(crate) e: Vec<u8>,
}

struct Document {
    fetched: Instant,
    keys: Vec<Value>,
}

pub(crate) struct Jwks {
    url: reqwest::Url,
    document: ArcSwapOption<Document>,
    epoch: Instant,
    /// Milliseconds since `epoch` before which no fetch starts; 0 = none.
    throttled_until: AtomicU64,
    busy: AtomicBool,
    done: Notify,
    /// Why the last fetch failed; cleared by a fetch that succeeds.
    failure: ArcSwapOption<String>,
}

/// Releases the fetch when its caller finishes or is dropped.
struct Release<'a>(&'a Jwks);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::Release);
        self.0.done.notify_waiters();
    }
}

impl Jwks {
    pub(crate) fn new(oidc_url: &reqwest::Url) -> Self {
        let mut url = oidc_url.clone();
        if let Ok(mut segments) = url.path_segments_mut() {
            segments.pop_if_empty().extend([".well-known", "jwks"]);
        }
        Self {
            url,
            document: ArcSwapOption::empty(),
            epoch: Instant::now(),
            throttled_until: AtomicU64::new(0),
            busy: AtomicBool::new(false),
            done: Notify::new(),
            failure: ArcSwapOption::empty(),
        }
    }

    /// The key named `kid`, fetching the key set when it is unknown or
    /// stale; `None` if Vercel does not publish it. When the key set cannot
    /// be fetched (now, or by the fetch still throttling others) and the key
    /// is not cached, [`Error::KeysUnavailable`]: the token may be valid.
    pub(crate) async fn key(&self, http: &reqwest::Client, kid: &str) -> Result<Option<RsaKey>> {
        if let Some(key) = self.cached(kid)? {
            return Ok(Some(key));
        }
        let mut done = pin!(self.done.notified());
        done.as_mut().enable();
        if !self.throttled()
            && self
                .busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            let _release = Release(self);
            let fetched = self.fetch(http).await;
            match &fetched {
                Ok(()) => self.failure.store(None),
                Err(Error::KeysUnavailable(why)) => {
                    self.failure.store(Some(Arc::new(why.to_string())));
                }
                Err(_) => {}
            }
            let key = fetched.and_then(|()| self.cached(kid));
            // Record the outcome before waiters are released.
            match &key {
                Ok(Some(_)) => self.throttled_until.store(0, Ordering::Relaxed),
                _ => self.throttle(),
            }
            return key;
        }
        // Another caller is fetching (wait for its result), or fetches are
        // throttled (use what is cached).
        if self.busy.load(Ordering::Acquire) {
            let _ = tokio::time::timeout(TIMEOUT + Duration::from_secs(1), done).await;
        }
        match self.cached(kid)? {
            Some(key) => Ok(Some(key)),
            // Unknown because the keys could not be fetched, not because
            // Vercel does not publish it.
            None => match self.failure.load_full() {
                Some(failure) => Err(Error::KeysUnavailable((*failure).clone().into())),
                None => Ok(None),
            },
        }
    }

    fn throttled(&self) -> bool {
        let until = self.throttled_until.load(Ordering::Relaxed);
        until != 0 && (self.epoch.elapsed().as_millis() as u64) < until
    }

    fn throttle(&self) {
        let until = (self.epoch.elapsed() + THROTTLE).as_millis() as u64;
        self.throttled_until.store(until.max(1), Ordering::Relaxed);
    }

    /// The key from a key set fetched less than `TTL` ago.
    fn cached(&self, kid: &str) -> Result<Option<RsaKey>> {
        let Some(document) = self.document.load_full() else {
            return Ok(None);
        };
        if document.fetched.elapsed() > TTL {
            return Ok(None);
        }
        select(&document.keys, kid)
    }

    async fn fetch(&self, http: &reqwest::Client) -> Result<()> {
        let failed = |what: &str| {
            Error::KeysUnavailable(format!("could not fetch {}: {what}", self.url).into())
        };
        let mut response = http
            .get(self.url.clone())
            .timeout(TIMEOUT)
            .send()
            .await
            .map_err(|err| failed(&err.to_string()))?;
        if !response.status().is_success() {
            return Err(failed(response.status().as_str()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|err| failed(&err.to_string()))?
        {
            if body.len() + chunk.len() > MAX_BYTES {
                return Err(failed("the key set is too large"));
            }
            body.extend_from_slice(&chunk);
        }
        let keys = match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(mut doc)) => match doc.remove("keys") {
                Some(Value::Array(keys)) => keys,
                _ => return Err(failed("the key set has no `keys`")),
            },
            _ => return Err(failed("the key set is not JSON")),
        };
        self.document.store(Some(Arc::new(Document {
            fetched: Instant::now(),
            keys,
        })));
        Ok(())
    }
}

/// The RSA key named `kid`. A key with that `kid` that is not an RS256 RSA
/// key is an error, never skipped for another.
fn select(keys: &[Value], kid: &str) -> Result<Option<RsaKey>> {
    let Some(key) = keys
        .iter()
        .find(|key| key.get("kid").and_then(Value::as_str) == Some(kid))
    else {
        return Ok(None);
    };
    let unusable = |why: &str| Error::Verification(format!("signing key `{kid}` {why}").into());
    if key.get("kty").and_then(Value::as_str) != Some("RSA") {
        return Err(unusable("is not an RSA key"));
    }
    if let Some(alg) = key.get("alg").and_then(Value::as_str)
        && alg != "RS256"
    {
        return Err(unusable(&format!("declares algorithm {alg}")));
    }
    let part = |name: &str| {
        key.get(name)
            .and_then(Value::as_str)
            .and_then(|value| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(value)
                    .ok()
            })
            .filter(|bytes| !bytes.is_empty())
            .ok_or_else(|| unusable(&format!("has no usable `{name}`")))
    };
    Ok(Some(RsaKey {
        n: part("n")?,
        e: part("e")?,
    }))
}
