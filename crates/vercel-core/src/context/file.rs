//! The token file named by `VERCEL_OIDC_TOKEN_FILE`, which some runtimes
//! rotate in place.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwapOption;
use secrecy::zeroize::Zeroizing;

use super::jwt;
use crate::Token;

/// Re-read the file this long before its token expires.
const REFRESH_BUFFER: Duration = Duration::from_secs(60);
/// After a failed read, wait this long before trying the file again.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// The token file, re-read only when its token nears expiry.
///
/// The platform must rotate the file no later than 60 s before the current
/// token's `exp`: until then the token already read is served without
/// looking at the file again.
pub(super) struct TokenFile {
    path: Option<PathBuf>,
    retry_after: Duration,
    /// Seconds since the epoch before which the file is not read again.
    next_read: AtomicU64,
    /// The token last read and its expiry, served until the file is due
    /// again.
    last: ArcSwapOption<(Token, SystemTime)>,
}

impl TokenFile {
    pub(super) fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            retry_after: RETRY_AFTER,
            next_read: AtomicU64::new(0),
            last: ArcSwapOption::empty(),
        }
    }

    #[cfg(test)]
    fn with_retry_after(mut self, retry_after: Duration) -> Self {
        self.retry_after = retry_after;
        self
    }

    /// The file's token and its expiry, if it has one that is unexpired at
    /// `now`. A valid token already read that expires by `need` sends the
    /// lookup back to the file even before it is due.
    pub(super) async fn read(
        &self,
        now: SystemTime,
        need: SystemTime,
    ) -> Option<(Token, SystemTime)> {
        let path = self.path.as_ref()?;
        let now_secs = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
        let last = (self.last.load().as_ref())
            .filter(|last| last.1 > now)
            .map(|last| (**last).clone());
        let too_short = last.as_ref().is_some_and(|(_, exp)| *exp <= need);
        if !too_short && now_secs < self.next_read.load(Ordering::Relaxed) {
            return last;
        }
        let found = read_token(path)
            .await
            .and_then(|token| {
                let exp = jwt::expires_at(&token).ok().flatten()?;
                Some((token, exp))
            })
            .filter(|(_, exp)| *exp > now);
        let retry = now_secs.saturating_add(self.retry_after.as_secs());
        let next = match &found {
            // Inside the final 60 s the file is due already: until it is
            // rotated, look again at most every `retry_after`.
            Some((_, exp)) => exp
                .checked_sub(REFRESH_BUFFER)
                .and_then(|due| due.duration_since(UNIX_EPOCH).ok())
                .map_or(retry, |due| due.as_secs().max(retry)),
            None => retry,
        };
        self.next_read.store(next, Ordering::Relaxed);
        match found {
            Some(found) => {
                self.last.store(Some(Arc::new(found.clone())));
                Some(found)
            }
            // A failed re-read keeps serving the last token while it is valid.
            None => last,
        }
    }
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
        assert!(file.read(now(), now()).await.is_none());
        let first = expiring_in(30);
        std::fs::write(&path, first.expose()).unwrap();
        let (token, _) = file.read(now(), now()).await.unwrap();
        assert_eq!(token.expose(), first.expose());

        // Within 60 s of expiry the file is due again: a rotated file is read.
        let second = expiring_in(3600);
        std::fs::write(&path, format!("{}\n", second.expose())).unwrap();
        let (token, _) = file.read(now(), now()).await.unwrap();
        assert_eq!(token.expose(), second.expose());

        // Far from expiry, rotations are not looked at until the file is due.
        let third = expiring_in(7200);
        std::fs::write(&path, third.expose()).unwrap();
        let (token, _) = file.read(now(), now()).await.unwrap();
        assert_eq!(token.expose(), second.expose());

        // A failed re-read keeps the last valid token.
        let file = TokenFile::new(Some(path.clone())).with_retry_after(Duration::ZERO);
        std::fs::write(&path, first.expose()).unwrap();
        file.read(now(), now()).await.unwrap();
        std::fs::remove_file(&path).unwrap();
        let (token, _) = file.read(now(), now()).await.unwrap();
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
        file.read(now, now).await.unwrap();
        // Rotated within the final 60 s: not looked at again at once…
        let rotated = expiring_in(3600);
        std::fs::write(&path, rotated.expose()).unwrap();
        let (token, _) = file.read(at(1), at(1)).await.unwrap();
        assert_eq!(token.expose(), expiring.expose());
        let (token, _) = file.read(at(29), at(29)).await.unwrap();
        assert_eq!(token.expose(), expiring.expose());
        // …but picked up once the 30 s retry window has passed.
        let (token, _) = file.read(at(31), at(31)).await.unwrap();
        assert_eq!(token.expose(), rotated.expose());
    }

    // @lat: [[tests#vercel-core#Context#Expiration buffers re-read the token file]]
    #[tokio::test]
    async fn expiration_buffers_re_read_the_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let file = TokenFile::new(Some(path.clone()));
        let now = SystemTime::now();
        let first = expiring_in(5 * 60);
        std::fs::write(&path, first.expose()).unwrap();
        file.read(now, now).await.unwrap();
        // Rotated early: not due yet, so the cached token is served…
        let rotated = expiring_in(3600);
        std::fs::write(&path, rotated.expose()).unwrap();
        let (token, _) = file.read(now, now).await.unwrap();
        assert_eq!(token.expose(), first.expose());
        // …unless the caller needs it valid past its expiry.
        let need = now + Duration::from_secs(10 * 60);
        let (token, _) = file.read(now, need).await.unwrap();
        assert_eq!(token.expose(), rotated.expose());
    }
}
