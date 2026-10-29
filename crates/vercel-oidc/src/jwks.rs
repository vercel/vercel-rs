//! Vercel's signing keys, fetched once per generation and shared.
//!
//! The JWKS URL is fixed by the client configuration and never derived from a
//! token. Keys are selected by `kid` only; there is no "try every key"
//! fallback.

use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use reqwest::Url;
use serde::Deserialize;
use tokio::sync::OnceCell;
use tokio::time::Instant;

use crate::client::{Inner, endpoint};
use crate::{Error, Result, http_util, jwt};

/// How long a fetched key set is trusted.
const TTL: Duration = Duration::from_secs(10 * 60);
/// After a fetch that failed, or did not contain the key it was fetched for,
/// no new fetch starts for this long.
const MIN_REFETCH_INTERVAL: Duration = Duration::from_secs(30);
/// Timeout of one fetch.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// An RSA public key: big-endian modulus and exponent.
pub(crate) struct RsaKey {
    pub(crate) n: Vec<u8>,
    pub(crate) e: Vec<u8>,
}

#[derive(Deserialize)]
struct Jwks {
    keys: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Jwk {
    kid: Option<String>,
    kty: Option<String>,
    alg: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

/// One fetch: started for a `kid`, completed at most once, awaited by every
/// caller that needs it.
struct Generation {
    kid: String,
    started: Instant,
    /// The set this generation replaces, served if its own fetch fails.
    previous: Option<Arc<KeySet>>,
    outcome: OnceCell<Outcome>,
}

struct KeySet {
    fetched: Instant,
    keys: Vec<serde_json::Value>,
}

struct Outcome {
    keys: Option<Arc<KeySet>>,
    error: Option<String>,
    /// The fetch succeeded and contained the key it was started for.
    productive: bool,
}

/// Single-flight, throttled cache of the signing keys, owned by a client.
pub(crate) struct JwksCache {
    url: Url,
    current: ArcSwapOption<Generation>,
}

impl JwksCache {
    pub(crate) fn new(oidc_url: &Url) -> Result<Self> {
        Ok(Self {
            url: endpoint(oidc_url, &[".well-known", "jwks"]),
            current: ArcSwapOption::empty(),
        })
    }

    // @lat: [[oidc#Verification#Signing Keys]]
    /// The key for `kid`, fetching the key set when it is unknown or stale,
    /// unless fetches are throttled.
    pub(crate) async fn key(&self, inner: &Inner, kid: &str) -> Result<RsaKey> {
        // At most two rounds: serve or replace the current generation, then
        // await its replacement.
        for _ in 0..2 {
            let generation = match self.current.load_full() {
                Some(generation) => generation,
                None => {
                    self.replace(None, kid);
                    continue;
                }
            };
            let outcome = generation
                .outcome
                .get_or_init(|| fetch(inner, &self.url, &generation))
                .await;

            if let Some(keys) = &outcome.keys
                && keys.fetched.elapsed() <= TTL
                && let Some(key) = select(keys, kid)?
            {
                return Ok(key);
            }
            if !may_refetch(&generation, outcome) {
                return Err(match &outcome.error {
                    Some(error) => Error::verification(error.clone()),
                    None => no_key(kid),
                });
            }
            self.replace(Some(&generation), kid);
        }
        // The replacement completed without the key, or another caller raced
        // ahead: answer from whatever is current now.
        let generation = self.current.load_full();
        let outcome = generation
            .as_ref()
            .and_then(|generation| generation.outcome.get());
        match outcome.and_then(|outcome| outcome.keys.as_ref()) {
            Some(keys) => select(keys, kid)?.ok_or_else(|| no_key(kid)),
            None => Err(no_key(kid)),
        }
    }

    /// Installs a new generation for `kid` unless another caller already
    /// replaced `seen`.
    fn replace(&self, seen: Option<&Arc<Generation>>, kid: &str) {
        let previous = seen
            .and_then(|generation| generation.outcome.get())
            .and_then(|outcome| outcome.keys.clone())
            .or_else(|| seen.and_then(|generation| generation.previous.clone()));
        let next = Arc::new(Generation {
            kid: kid.to_owned(),
            started: Instant::now(),
            previous,
            outcome: OnceCell::new(),
        });
        let expected = seen.cloned();
        self.current.compare_and_swap(&expected, Some(next));
    }
}

/// A new fetch may start once the set is stale, after a productive fetch
/// (another caller's key was found, so this `kid` may be new), or once the
/// throttle after an unproductive one has passed.
fn may_refetch(generation: &Generation, outcome: &Outcome) -> bool {
    let stale = outcome
        .keys
        .as_ref()
        .is_none_or(|keys| keys.fetched.elapsed() > TTL);
    (outcome.productive && outcome.error.is_none())
        || generation.started.elapsed() >= MIN_REFETCH_INTERVAL
        || (stale && outcome.error.is_none())
}

async fn fetch(inner: &Inner, url: &Url, generation: &Generation) -> Outcome {
    match fetch_keys(inner, url).await {
        Ok(keys) => {
            let keys = Arc::new(keys);
            let productive = matches!(select(&keys, &generation.kid), Ok(Some(_)));
            Outcome {
                keys: Some(keys),
                error: None,
                productive,
            }
        }
        Err(error) => Outcome {
            keys: generation
                .previous
                .clone()
                .filter(|keys| keys.fetched.elapsed() <= TTL),
            error: Some(error),
            productive: false,
        },
    }
}

async fn fetch_keys(inner: &Inner, url: &Url) -> std::result::Result<KeySet, String> {
    let fail = |reason: String| format!("could not fetch the signing keys from {url}: {reason}");
    let response = inner
        .http
        .get(url.clone())
        .timeout(FETCH_TIMEOUT.min(inner.timeout))
        .header(http::header::ACCEPT, "application/json")
        .header(http::header::USER_AGENT, inner.user_agent.clone())
        .send()
        .await
        .map_err(|err| fail(err.to_string()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(fail(http_util::status_text(status)));
    }
    let body = http_util::read_capped(response)
        .await
        .map_err(|err| fail(err.to_string()))?;
    let jwks: Jwks =
        serde_json::from_slice(&body).map_err(|_| fail("the key set is malformed".into()))?;
    Ok(KeySet {
        fetched: Instant::now(),
        keys: jwks.keys,
    })
}

/// The RSA key named `kid`. A matching key that is not an RS256 RSA key is an
/// error, never skipped.
fn select(keys: &KeySet, kid: &str) -> Result<Option<RsaKey>> {
    for candidate in &keys.keys {
        let Ok(jwk) = Jwk::deserialize(candidate) else {
            continue;
        };
        if jwk.kid.as_deref() != Some(kid) {
            continue;
        }
        if jwk.kty.as_deref() != Some("RSA") {
            return Err(Error::verification(format!(
                "signing key {kid:?} is {:?}, expected RSA",
                jwk.kty.unwrap_or_default()
            )));
        }
        if let Some(alg) = jwk.alg.as_deref().filter(|alg| *alg != "RS256") {
            return Err(Error::verification(format!(
                "signing key {kid:?} declares algorithm {alg:?}"
            )));
        }
        let component = |value: Option<String>| {
            value
                .and_then(|value| jwt::decode_segment(&value, "key").ok())
                .filter(|bytes| !bytes.is_empty())
                .ok_or_else(|| Error::verification(format!("signing key {kid:?} is unusable")))
        };
        return Ok(Some(RsaKey {
            n: component(jwk.n)?,
            e: component(jwk.e)?,
        }));
    }
    Ok(None)
}

fn no_key(kid: &str) -> Error {
    Error::verification(format!("no signing key matches kid {kid:?}"))
}
