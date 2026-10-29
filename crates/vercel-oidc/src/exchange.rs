//! Exchanging a token for one with a custom audience, with a bounded cache.

use std::collections::HashMap;
use std::future::IntoFuture;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use vercel_core::Token;
use vercel_core::token::BoxFuture;

use crate::client::{OidcClient, endpoint};
use crate::{Error, Result, crypto, http_util, jwt};

/// Exchanges a token for one whose `aud` is a custom audience. Created by
/// [`OidcClient::exchange`].
///
/// The service mints a token for the same identity, so it can be presented to
/// a third party that trusts Vercel's OIDC issuer with its own audience.
///
/// Exchanged tokens are cached in the client until their expiry, keyed by a
/// hash of the source token, audience and `jti`: a rotated source token yields
/// a fresh exchange, an unchanged one reuses it. The cache holds at most
/// [`ExchangeRequest::MAX_CACHE_ENTRIES`] tokens and evicts the least
/// recently used.
///
/// ```no_run
/// # async fn run(oidc: vercel_oidc::OidcClient) -> vercel_oidc::Result<()> {
/// let token = oidc.token().send().await?;
/// let for_api = oidc.exchange(token, "https://api.example.com").send().await?;
/// # drop(for_api); Ok(()) }
/// ```
#[derive(Debug)]
#[must_use = "requests do nothing until sent"]
pub struct ExchangeRequest {
    client: OidcClient,
    token: Token,
    audience: String,
    jti: Option<String>,
    skip_cache: bool,
}

impl ExchangeRequest {
    /// Upper bound on cached exchanges per client.
    pub const MAX_CACHE_ENTRIES: usize = 1000;

    pub(crate) fn new(client: OidcClient, token: Token, audience: String) -> Self {
        Self {
            client,
            token,
            audience,
            jti: None,
            skip_cache: false,
        }
    }

    /// Sets the `jti` of the exchanged token.
    pub fn jti(mut self, jti: impl Into<String>) -> Self {
        self.jti = Some(jti.into());
        self
    }

    pub(crate) fn jti_opt(mut self, jti: Option<String>) -> Self {
        self.jti = jti;
        self
    }

    /// Ignores a cached exchange and asks the service again. The fresh token
    /// still replaces the cached one.
    pub fn skip_cache(mut self, skip: bool) -> Self {
        self.skip_cache = skip;
        self
    }

    // @lat: [[oidc#Token Exchange]]
    /// Exchanges the token.
    pub async fn send(self) -> Result<Token> {
        let inner = &self.client.inner;
        let key = cache_key(&self.token, &self.audience, self.jti.as_deref());
        if !self.skip_cache
            && let Some(token) = inner.exchanges.get(&key)
        {
            return Ok(token);
        }

        let body = Request {
            token: self.token.expose(),
            aud: &self.audience,
            jti: self.jti.as_deref(),
        };
        let body = secrecy::zeroize::Zeroizing::new(
            serde_json::to_vec(&body).map_err(vercel_core::Error::Decode)?,
        );
        let url = endpoint(&inner.oidc_url, &["~token"]);
        let response = http_util::send(&inner.retry, || {
            inner
                .http
                .post(url.clone())
                .timeout(inner.timeout)
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::ACCEPT, "application/json")
                .header(http::header::USER_AGENT, inner.user_agent.clone())
                .body(body.to_vec())
        })
        .await?;
        let status = response.status();
        let bytes = http_util::read_capped(response).await?;
        if !status.is_success() {
            let message = serde_json::from_slice::<ErrorBody>(&bytes)
                .ok()
                .and_then(|body| body.error)
                .unwrap_or_else(|| http_util::status_text(status));
            return Err(Error::exchange(message));
        }
        let reply: Reply = serde_json::from_slice(&bytes)
            .map_err(|_| Error::exchange("response was not valid JSON"))?;
        let Some(serde_json::Value::String(token)) = reply.token else {
            return Err(Error::exchange("response did not contain a token"));
        };
        let token = Token::from(token);
        // `expiry` is the exchanged token's `exp`; cache only future ones.
        if let Some(expiry) = reply.expiry.as_ref().and_then(serde_json::Value::as_f64)
            && expiry * 1000.0 > jwt::now().as_millis() as f64
        {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            inner
                .exchanges
                .insert(key, token.clone(), (expiry * 1000.0) as u64);
        }
        Ok(token)
    }
}

impl IntoFuture for ExchangeRequest {
    type Output = Result<Token>;
    type IntoFuture = BoxFuture<'static, Result<Token>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

#[derive(Serialize)]
struct Request<'a> {
    token: &'a str,
    aud: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    jti: Option<&'a str>,
}

#[derive(Deserialize)]
struct Reply {
    token: Option<serde_json::Value>,
    expiry: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: Option<String>,
}

type Key = [u8; 32];

/// SHA-256 of `[token, audience, jti]` as JSON: the raw token is never kept
/// as a key, and key size is bounded.
fn cache_key(token: &Token, audience: &str, jti: Option<&str>) -> Key {
    let input = secrecy::zeroize::Zeroizing::new(
        serde_json::to_vec(&(token.expose(), audience, jti)).unwrap_or_default(),
    );
    crypto::sha256(&input)
}

/// Exchanged tokens until their expiry, least recently used evicted first.
///
/// Lock-free: lookups read a shared snapshot and bump an entry's atomic
/// recency stamp; inserts swap in a new map.
#[derive(Default)]
pub(crate) struct ExchangeCache {
    entries: ArcSwap<HashMap<Key, Arc<Entry>>>,
    clock: AtomicU64,
}

struct Entry {
    token: Token,
    /// Milliseconds since the epoch after which the token is not reused.
    expires_at: u64,
    last_used: AtomicU64,
}

impl ExchangeCache {
    fn get(&self, key: &Key) -> Option<Token> {
        let entries = self.entries.load();
        let entry = entries.get(key)?;
        if u128::from(entry.expires_at) <= jwt::now().as_millis() {
            drop(entries);
            self.entries.rcu(|map| {
                let mut map = HashMap::clone(map);
                map.remove(key);
                map
            });
            return None;
        }
        entry.last_used.store(self.tick(), Ordering::Relaxed);
        Some(entry.token.clone())
    }

    fn insert(&self, key: Key, token: Token, expires_at: u64) {
        let entry = Arc::new(Entry {
            token,
            expires_at,
            last_used: AtomicU64::new(self.tick()),
        });
        let now = jwt::now().as_millis();
        self.entries.rcu(|map| {
            let mut map = HashMap::clone(map);
            map.insert(key, Arc::clone(&entry));
            map.retain(|_, entry| u128::from(entry.expires_at) > now);
            while map.len() > ExchangeRequest::MAX_CACHE_ENTRIES {
                let oldest = map
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used.load(Ordering::Relaxed))
                    .map(|(key, _)| *key);
                match oldest {
                    Some(oldest) => map.remove(&oldest),
                    None => break,
                };
            }
            map
        });
    }

    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.load().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn far_future() -> u64 {
        (jwt::now().as_millis() as u64) + 3_600_000
    }

    #[test]
    fn keys_cover_token_audience_and_jti() {
        let token = Token::from("t");
        let key = cache_key(&token, "aud", None);
        assert_eq!(key, cache_key(&Token::from("t"), "aud", None));
        assert_ne!(key, cache_key(&Token::from("u"), "aud", None));
        assert_ne!(key, cache_key(&token, "other", None));
        assert_ne!(key, cache_key(&token, "aud", Some("j")));
    }

    #[test]
    fn evicts_expired_and_least_recently_used() {
        let cache = ExchangeCache::default();
        let key = |n: u32| crypto::sha256(&n.to_le_bytes());

        cache.insert(key(0), Token::from("expired"), 1);
        assert!(cache.get(&key(0)).is_none());
        assert_eq!(cache.len(), 0);

        for n in 0..ExchangeRequest::MAX_CACHE_ENTRIES as u32 {
            cache.insert(key(n), Token::from(n.to_string()), far_future());
        }
        // Touch the oldest so the second oldest is evicted instead.
        assert!(cache.get(&key(0)).is_some());
        cache.insert(key(9999), Token::from("new"), far_future());
        assert_eq!(cache.len(), ExchangeRequest::MAX_CACHE_ENTRIES);
        assert!(cache.get(&key(0)).is_some());
        assert!(cache.get(&key(1)).is_none());
        assert_eq!(cache.get(&key(9999)).unwrap().expose(), "new");
    }
}
