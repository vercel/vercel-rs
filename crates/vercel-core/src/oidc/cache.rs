use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use subtle::ConstantTimeEq;

use crate::Token;

/// Exchanged tokens kept; the least recently used goes first.
const MAX_ENTRIES: usize = 1000;

// @lat: [[oidc#Token Exchange#Cache]]
/// Exchanged tokens by issuer, token, audience and `jti`, until they
/// expire. One per context, shared by the contexts derived from it.
#[derive(Default)]
pub(crate) struct ExchangeCache {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    entries: HashMap<Key, Entry>,
    clock: u64,
}

/// What was exchanged. `Token` has no `Hash` or `Eq`, so these are written
/// here, comparing the token in constant time.
#[derive(Clone)]
pub(crate) struct Key {
    token_url: Arc<str>,
    token: Token,
    audience: String,
    jti: Option<String>,
}

impl Key {
    pub(crate) fn new(
        token_url: &Arc<str>,
        token: &Token,
        audience: &str,
        jti: Option<&str>,
    ) -> Self {
        Self {
            token_url: Arc::clone(token_url),
            token: token.clone(),
            audience: audience.to_owned(),
            jti: jti.map(str::to_owned),
        }
    }
}

impl Hash for Key {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (
            &self.token_url,
            self.token.expose(),
            &self.audience,
            &self.jti,
        )
            .hash(state);
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        let token = self.token.expose().as_bytes();
        bool::from(token.ct_eq(other.token.expose().as_bytes()))
            && self.token_url == other.token_url
            && self.audience == other.audience
            && self.jti == other.jti
    }
}

impl Eq for Key {}

struct Entry {
    exchanged: Token,
    expires_at: SystemTime,
    used: u64,
}

impl ExchangeCache {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn get(&self, key: &Key, now: SystemTime) -> Option<Token> {
        let mut state = self.state();
        state.clock += 1;
        let clock = state.clock;
        let entry = state.entries.get_mut(key)?;
        if entry.expires_at <= now {
            return None;
        }
        entry.used = clock;
        Some(entry.exchanged.clone())
    }

    pub(crate) fn insert(
        &self,
        key: Key,
        exchanged: &Token,
        expires_at: SystemTime,
        now: SystemTime,
    ) {
        let mut state = self.state();
        state.clock += 1;
        let used = state.clock;
        state.entries.retain(|_, entry| entry.expires_at > now);
        state.entries.insert(
            key,
            Entry {
                exchanged: exchanged.clone(),
                expires_at,
                used,
            },
        );
        if state.entries.len() > MAX_ENTRIES
            && let Some(oldest) = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| key.clone())
        {
            state.entries.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    // @lat: [[tests#vercel-core#OIDC Exchange#The exchange cache expires and is bounded]]
    #[test]
    fn the_exchange_cache_expires_and_is_bounded() {
        let cache = ExchangeCache::default();
        let now = SystemTime::now();
        let later = now + Duration::from_secs(60);
        let token = |i: usize| Token::from(format!("t{i}"));
        let url: Arc<str> = "https://oidc.vercel.com/~token".into();
        let key = |i: usize, audience: &str| Key::new(&url, &token(i), audience, None);

        cache.insert(key(0, "aud"), &Token::from("x"), later, now);
        let hit = cache.get(&key(0, "aud"), now).unwrap();
        assert_eq!(hit.expose(), "x");
        assert!(cache.get(&key(0, "aud"), later).is_none());

        // Over the bound, the least recently used goes; reading an entry
        // counts as using it.
        for i in 1..=MAX_ENTRIES {
            cache.insert(key(i, "aud"), &token(i), later, now);
            cache.get(&key(0, "aud"), now).unwrap();
        }
        assert_eq!(cache.state().entries.len(), MAX_ENTRIES);
        assert!(cache.get(&key(1, "aud"), now).is_none());
        assert!(cache.get(&key(2, "aud"), now).is_some());

        // Expired entries are dropped on the next insert.
        let much_later = later + Duration::from_secs(60);
        cache.insert(key(0, "other"), &token(0), much_later, later);
        assert_eq!(cache.state().entries.len(), 1);
    }
}
