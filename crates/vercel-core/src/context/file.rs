//! The token file named by `VERCEL_OIDC_TOKEN_FILE`, which some runtimes
//! rotate in place.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use secrecy::zeroize::Zeroizing;

use super::jwt;
use crate::Token;

/// A token read from the file is served this long at most before the file
/// is read again.
const MAX_AGE: Duration = Duration::from_secs(5 * 60);
/// Re-read the file this long before its token expires.
const REFRESH_BUFFER: Duration = Duration::from_secs(60);
/// After a failed read, wait this long before trying the file again.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// The token file, re-read every 5 minutes, and sooner when its token is
/// about to expire.
///
/// A rotation is picked up within 5 minutes, so the platform must rotate the
/// file at least that long before the current token's `exp` for no lookup
/// to see it lapse.
pub(super) struct TokenFile {
    path: Option<PathBuf>,
    retry_after: Duration,
    /// Locked only to copy in or out, never across the read.
    state: Mutex<State>,
}

struct State {
    /// The token last read and its expiry, served until the file is due
    /// again.
    last: Option<(Token, SystemTime)>,
    /// The file is not read again before this.
    next_read: SystemTime,
}

impl TokenFile {
    pub(super) fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            retry_after: RETRY_AFTER,
            state: Mutex::new(State {
                last: None,
                next_read: UNIX_EPOCH,
            }),
        }
    }

    #[cfg(test)]
    fn with_retry_after(mut self, retry_after: Duration) -> Self {
        self.retry_after = retry_after;
        self
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The file's token, if it has one that is unexpired at `now`.
    pub(super) async fn read(&self, now: SystemTime) -> Option<Token> {
        let path = self.path.as_ref()?;
        {
            let state = self.state();
            if now < state.next_read {
                return live(&state, now);
            }
        }
        let found = read_token(path)
            .await
            .and_then(|token| {
                let exp = jwt::expires_at(&token).ok().flatten()?;
                Some((token, exp))
            })
            .filter(|(_, exp)| *exp > now);
        let retry = now + self.retry_after;
        let next = match &found {
            // Inside the final 60 s the file is due already: until it is
            // rotated, look again at most every `retry_after`.
            Some((_, exp)) => exp
                .checked_sub(REFRESH_BUFFER)
                .map_or(retry, |due| due.min(now + MAX_AGE).max(retry)),
            None => retry,
        };
        let mut state = self.state();
        state.next_read = next;
        if found.is_some() {
            state.last.clone_from(&found);
        }
        // A failed re-read keeps serving the last token while it is valid.
        live(&state, now)
    }
}

/// The token last read, if it is unexpired at `now`.
fn live(state: &State, now: SystemTime) -> Option<Token> {
    state
        .last
        .as_ref()
        .filter(|(_, exp)| *exp > now)
        .map(|(token, _)| token.clone())
}

/// Reads a whole file as a token, trimmed; `None` if missing or empty.
async fn read_token(path: &Path) -> Option<Token> {
    let bytes = Zeroizing::new(tokio::fs::read(path).await.ok()?);
    let text = std::str::from_utf8(&bytes).ok()?.trim();
    (!text.is_empty()).then(|| Token::from(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::jwt::tests::expiring_in;

    // @lat: [[tests#vercel-core#Context#Token files are re-read as they rotate]]
    #[tokio::test]
    async fn token_files_are_re_read_as_they_rotate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let file = TokenFile::new(Some(path.clone())).with_retry_after(Duration::ZERO);
        let now = SystemTime::now;

        // Missing file: nothing, and with no throttle it is tried again.
        assert!(file.read(now()).await.is_none());
        let first = expiring_in(30);
        std::fs::write(&path, first.expose()).unwrap();
        let token = file.read(now()).await.unwrap();
        assert_eq!(token.expose(), first.expose());

        // Within 60 s of expiry the file is due again: a rotated file is read.
        let second = expiring_in(3600);
        std::fs::write(&path, format!("{}\n", second.expose())).unwrap();
        let token = file.read(now()).await.unwrap();
        assert_eq!(token.expose(), second.expose());

        // Far from expiry, rotations are not looked at until the file is due.
        let third = expiring_in(7200);
        std::fs::write(&path, third.expose()).unwrap();
        let token = file.read(now()).await.unwrap();
        assert_eq!(token.expose(), second.expose());

        // A failed re-read keeps the last valid token.
        let file = TokenFile::new(Some(path.clone())).with_retry_after(Duration::ZERO);
        std::fs::write(&path, first.expose()).unwrap();
        file.read(now()).await.unwrap();
        std::fs::remove_file(&path).unwrap();
        let token = file.read(now()).await.unwrap();
        assert_eq!(token.expose(), first.expose());
    }

    // @lat: [[tests#vercel-core#Context#Token files near expiry are read at most every 30 s]]
    #[tokio::test]
    async fn token_files_near_expiry_are_read_at_most_every_30_s() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let file = TokenFile::new(Some(path.clone()));
        let now = SystemTime::now();
        let expiring = expiring_in(30);
        std::fs::write(&path, expiring.expose()).unwrap();
        let at = |secs| now + Duration::from_secs(secs);
        file.read(now).await.unwrap();
        // Rotated within the final 60 s: not looked at again at once…
        let rotated = expiring_in(3600);
        std::fs::write(&path, rotated.expose()).unwrap();
        let token = file.read(at(1)).await.unwrap();
        assert_eq!(token.expose(), expiring.expose());
        let token = file.read(at(29)).await.unwrap();
        assert_eq!(token.expose(), expiring.expose());
        // …but picked up once the 30 s retry window has passed.
        let token = file.read(at(31)).await.unwrap();
        assert_eq!(token.expose(), rotated.expose());
    }

    // @lat: [[tests#vercel-core#Context#Token files are re-read every 5 minutes]]
    #[tokio::test]
    async fn token_files_are_re_read_every_5_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let file = TokenFile::new(Some(path.clone()));
        let now = SystemTime::now();
        let at = |secs| now + Duration::from_secs(secs);
        let first = expiring_in(2 * 3600);
        std::fs::write(&path, first.expose()).unwrap();
        file.read(now).await.unwrap();
        // Far from expiry, a rotation waits for the 5 minutes to pass…
        let rotated = expiring_in(3 * 3600);
        std::fs::write(&path, rotated.expose()).unwrap();
        let token = file.read(at(299)).await.unwrap();
        assert_eq!(token.expose(), first.expose());
        // …and is picked up then.
        let token = file.read(at(301)).await.unwrap();
        assert_eq!(token.expose(), rotated.expose());
    }
}
