//! A published key set (JWKS), cached and refetched when a token names a key
//! not seen yet.

use std::borrow::Cow;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::Value;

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

/// No fetch before `until`; `failure` is why the fetch that started the
/// throttle failed, if it did.
struct Throttle {
    until: Instant,
    failure: Option<Cow<'static, str>>,
}

pub(crate) struct Jwks {
    url: reqwest::Url,
    user_agent: Option<http::HeaderValue>,
    document: Mutex<Option<Arc<Document>>>,
    /// Held across a fetch, so concurrent misses wait for one fetch.
    fetching: tokio::sync::Mutex<Option<Throttle>>,
}

impl Jwks {
    pub(crate) fn new(url: reqwest::Url, user_agent: Option<http::HeaderValue>) -> Self {
        Self {
            url,
            user_agent,
            document: Mutex::new(None),
            fetching: tokio::sync::Mutex::new(None),
        }
    }

    /// The key named `kid`, fetching the key set when it is unknown or
    /// stale; `None` if Vercel does not publish it. When the key set cannot
    /// be fetched or read (now, or by the fetch still throttling others) and
    /// the key is not cached, [`Error::KeysUnavailable`]: the token may be
    /// valid.
    pub(crate) async fn key(&self, http: &reqwest::Client, kid: &str) -> Result<Option<RsaKey>> {
        if let Some(key) = self.cached(kid)? {
            return Ok(Some(key));
        }
        let mut throttle = self.fetching.lock().await;
        // A fetch may have finished while this caller waited.
        if let Some(key) = self.cached(kid)? {
            return Ok(Some(key));
        }
        if let Some(throttle) = &*throttle
            && Instant::now() < throttle.until
        {
            return match &throttle.failure {
                Some(why) => Err(Error::KeysUnavailable(why.clone())),
                None => Ok(None),
            };
        }
        if let Err(why) = self.fetch(http).await {
            *throttle = Some(Throttle {
                until: Instant::now() + THROTTLE,
                failure: Some(why.clone()),
            });
            return Err(Error::KeysUnavailable(why));
        }
        let key = self.cached(kid);
        *throttle = match &key {
            Ok(Some(_)) => None,
            _ => Some(Throttle {
                until: Instant::now() + THROTTLE,
                failure: None,
            }),
        };
        key
    }

    /// The key from a key set fetched less than `TTL` ago.
    fn cached(&self, kid: &str) -> Result<Option<RsaKey>> {
        let document = self
            .document
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(document) = document else {
            return Ok(None);
        };
        if document.fetched.elapsed() > TTL {
            return Ok(None);
        }
        select(&document.keys, kid)
    }

    /// Fetches and stores the key set, or says why it could not.
    async fn fetch(&self, http: &reqwest::Client) -> Result<(), Cow<'static, str>> {
        let failed = |what: &str| Cow::Owned(format!("could not fetch {}: {what}", self.url));
        let mut request = http.get(self.url.clone()).timeout(TIMEOUT);
        if let Some(user_agent) = &self.user_agent {
            request = request.header(http::header::USER_AGENT, user_agent.clone());
        }
        let mut response = request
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
            body.extend_from_slice(&chunk);
            if body.len() > MAX_BYTES {
                return Err(failed("the key set is too large"));
            }
        }
        let keys = match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(mut doc)) => match doc.remove("keys") {
                Some(Value::Array(keys)) => keys,
                _ => return Err(failed("the key set has no `keys`")),
            },
            _ => return Err(failed("the key set is not JSON")),
        };
        *self.document.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(Document {
            fetched: Instant::now(),
            keys,
        }));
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
