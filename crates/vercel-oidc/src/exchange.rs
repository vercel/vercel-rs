//! Exchanging the deployment's token for one with another audience, at
//! `<oidc_url>/~token`.

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use http::StatusCode;
use secrecy::zeroize::Zeroizing;
use serde_json::Value;
use vercel_core::Token;
use vercel_core::retry::{self, RetryDecision};

use crate::client::Inner;
use crate::{Error, Result};

/// Exchanged tokens kept; the least recently used goes first.
const MAX_ENTRIES: usize = 1000;
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// What to exchange for.
#[derive(Clone, Debug, Default)]
pub(crate) struct Exchange {
    pub(crate) audience: Option<String>,
    pub(crate) jti: Option<String>,
    pub(crate) skip_cache: bool,
}

struct Entry {
    token: Token,
    audience: String,
    jti: Option<String>,
    exchanged: Token,
    expires_at: SystemTime,
    used: AtomicU64,
}

/// Exchanged tokens by input, until they expire. Lock-free: lookups read a
/// snapshot, inserts swap in a copy (inserts are rare: one per audience and
/// token).
pub(crate) struct ExchangeCache {
    entries: ArcSwap<HashMap<u64, Arc<Entry>>>,
    hasher: RandomState,
    clock: AtomicU64,
}

impl Default for ExchangeCache {
    fn default() -> Self {
        Self {
            entries: ArcSwap::default(),
            hasher: RandomState::new(),
            clock: AtomicU64::new(0),
        }
    }
}

impl ExchangeCache {
    fn key(&self, token: &Token, audience: &str, jti: Option<&str>) -> u64 {
        self.hasher.hash_one((token.expose(), audience, jti))
    }

    /// The exchanged token for these inputs, if it is still valid at `need`.
    fn get(
        &self,
        token: &Token,
        audience: &str,
        jti: Option<&str>,
        need: SystemTime,
    ) -> Option<Token> {
        let entries = self.entries.load();
        let entry = entries.get(&self.key(token, audience, jti))?;
        // The hash only finds the entry; the inputs must match exactly.
        let same = entry.token.expose() == token.expose()
            && entry.audience == audience
            && entry.jti.as_deref() == jti;
        if !same || entry.expires_at <= need {
            return None;
        }
        entry.used.store(
            self.clock.fetch_add(1, Ordering::Relaxed),
            Ordering::Relaxed,
        );
        Some(entry.exchanged.clone())
    }

    fn insert(&self, entry: Entry) {
        let key = self.key(&entry.token, &entry.audience, entry.jti.as_deref());
        entry.used.store(
            self.clock.fetch_add(1, Ordering::Relaxed),
            Ordering::Relaxed,
        );
        let entry = Arc::new(entry);
        self.entries.rcu(|entries| {
            let now = SystemTime::now();
            let mut next: HashMap<u64, Arc<Entry>> = entries
                .iter()
                .filter(|(_, e)| e.expires_at > now)
                .map(|(k, e)| (*k, Arc::clone(e)))
                .collect();
            next.insert(key, Arc::clone(&entry));
            while next.len() > MAX_ENTRIES {
                let Some(oldest) = next
                    .iter()
                    .min_by_key(|(_, e)| e.used.load(Ordering::Relaxed))
                    .map(|(k, _)| *k)
                else {
                    break;
                };
                next.remove(&oldest);
            }
            next
        });
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.load().len()
    }
}

/// Exchanges `token` for one with `options.audience` that is valid at `need`
/// (the caller's expiration buffer), using the cache unless told to skip it.
pub(crate) async fn exchange(
    client: &Inner,
    token: &Token,
    audience: &str,
    options: &Exchange,
    need: SystemTime,
) -> Result<Token> {
    let cache = &client.exchanged;
    let jti = options.jti.as_deref();
    if !options.skip_cache
        && let Some(cached) = cache.get(token, audience, jti, need)
    {
        return Ok(cached);
    }
    let http = client.http.client()?;
    let mut url = client.oidc_url.clone();
    url.path_segments_mut()
        .map_err(|_| Error::Refresh("invalid OIDC URL".into()))?
        .pop_if_empty()
        .push("~token");
    let body = request_body(token, audience, jti)?;
    let user_agent = vercel_core::http::user_agent("oidc", env!("CARGO_PKG_VERSION"));
    let result = client
        .retry
        .run(
            |_attempt| {
                let request = http
                    .post(url.clone())
                    .header(http::header::CONTENT_TYPE, "application/json")
                    .header(http::header::ACCEPT, "application/json")
                    .header(http::header::USER_AGENT, &user_agent)
                    .timeout(TIMEOUT)
                    // Shares the one buffer: no copy per attempt.
                    .body(body.clone());
                async move { exchange_once(request).await }
            },
            Failure::decision,
        )
        .await;
    wipe(body);
    let (exchanged, expiry) = result.map_err(Failure::into_error)?;
    // `expiry` is the exchanged token's `exp`; cached only when it is given
    // and in the future.
    let expires_at = expiry
        .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
        .and_then(|secs| UNIX_EPOCH.checked_add(secs));
    if let Some(expires_at) = expires_at.filter(|at| *at > SystemTime::now()) {
        cache.insert(Entry {
            token: token.clone(),
            audience: audience.to_owned(),
            jti: jti.map(str::to_owned),
            exchanged: exchanged.clone(),
            expires_at,
            used: AtomicU64::new(0),
        });
    }
    // The buffer is a hard requirement: a token the service issued for less
    // time is not handed out (it stays cached for callers that need less).
    if expires_at.is_some_and(|at| at <= need) {
        return Err(Error::missing(
            "the exchanged token expires within the requested expiration buffer",
        ));
    }
    Ok(exchanged)
}

#[derive(serde::Serialize)]
struct RequestBody<'a> {
    token: &'a str,
    aud: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    jti: Option<&'a str>,
}

/// The request body, which holds the source token: written once into a
/// buffer sized so it never reallocates (which would leave unwiped copies),
/// then shared by every attempt and wiped by [`wipe`].
fn request_body(token: &Token, audience: &str, jti: Option<&str>) -> Result<bytes::Bytes> {
    let body = RequestBody {
        token: token.expose(),
        aud: audience,
        jti,
    };
    // JSON escapes at most six bytes per input byte.
    let inputs = body.token.len() + audience.len() + jti.map_or(0, str::len);
    let mut buffer = Vec::with_capacity(inputs * 6 + 64);
    if let Err(err) = serde_json::to_writer(&mut buffer, &body) {
        secrecy::zeroize::Zeroize::zeroize(&mut buffer);
        return Err(Error::Refresh(
            format!("could not encode the exchange: {err}").into(),
        ));
    }
    Ok(bytes::Bytes::from(buffer))
}

/// Wipes the request body once no attempt holds it any more.
fn wipe(body: bytes::Bytes) {
    if let Ok(mut buffer) = body.try_into_mut() {
        secrecy::zeroize::Zeroize::zeroize(buffer.as_mut());
    }
}

enum Failure {
    Retry(Error),
    RetryAfter(Error, Duration),
    Stop(Error),
}

impl Failure {
    fn decision(&self) -> RetryDecision {
        match self {
            Self::Retry(_) => RetryDecision::Retry,
            Self::RetryAfter(_, delay) => RetryDecision::RetryAfter(*delay),
            Self::Stop(_) => RetryDecision::Stop,
        }
    }

    fn into_error(self) -> Error {
        match self {
            Self::Retry(err) | Self::RetryAfter(err, _) | Self::Stop(err) => err,
        }
    }
}

async fn exchange_once(
    request: reqwest::RequestBuilder,
) -> std::result::Result<(Token, Option<f64>), Failure> {
    let transport = |err: reqwest::Error| {
        let transient = retry::is_transient(&err);
        let err = Error::Core(vercel_core::Error::Http(err));
        if transient {
            Failure::Retry(err)
        } else {
            Failure::Stop(err)
        }
    };
    let mut response = request.send().await.map_err(transport)?;
    let status = response.status();
    let headers = response.headers().clone();
    let mut body = Zeroizing::new(Vec::new());
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(Failure::Stop(Error::Refresh(
                "the exchange response is too large".into(),
            )));
        }
        body.extend_from_slice(&chunk);
    }
    if status.is_success() {
        let mut value: Value = serde_json::from_slice(&body).map_err(|_| {
            Failure::Stop(Error::Refresh("the exchange response is not JSON".into()))
        })?;
        let expiry = value.get("expiry").and_then(Value::as_f64);
        return match value.get_mut("token").map(Value::take) {
            Some(Value::String(token)) if !token.is_empty() => Ok((Token::from(token), expiry)),
            _ => Err(Failure::Stop(Error::Refresh(
                "the exchange response has no token".into(),
            ))),
        };
    }
    let err = Error::Core(vercel_core::ApiError::from_parts(status, &headers, &body).into());
    Err(match status {
        StatusCode::TOO_MANY_REQUESTS => match retry::retry_after(&headers) {
            Some(delay) => Failure::RetryAfter(err, delay),
            None => Failure::Retry(err),
        },
        status if status.is_server_error() => Failure::Retry(err),
        _ => Failure::Stop(err),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(token: &str, audience: &str, used: u64) -> Entry {
        Entry {
            token: Token::from(token),
            audience: audience.to_owned(),
            jti: None,
            exchanged: Token::from(format!("{token}-{audience}")),
            expires_at: SystemTime::now() + Duration::from_secs(60),
            used: AtomicU64::new(used),
        }
    }

    #[test]
    fn the_cache_is_bounded_and_keyed_by_every_input() {
        let cache = ExchangeCache::default();
        for i in 0..MAX_ENTRIES + 5 {
            cache.insert(entry(&format!("t{i}"), "aud", 0));
        }
        assert_eq!(cache.len(), MAX_ENTRIES);
        // The most recent entries stay.
        let last = Token::from(format!("t{}", MAX_ENTRIES + 4));
        let now = SystemTime::now();
        assert!(cache.get(&last, "aud", None, now).is_some());
        assert!(cache.get(&last, "other", None, now).is_none());
        assert!(cache.get(&last, "aud", Some("jti"), now).is_none());
        // Entries that would expire before the caller's buffer are misses.
        let later = now + Duration::from_secs(120);
        assert!(cache.get(&last, "aud", None, later).is_none());
    }
}
