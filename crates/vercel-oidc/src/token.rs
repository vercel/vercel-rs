//! The OIDC token lookup chain.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwapOption;
use http::HeaderMap;
use vercel_core::token::BoxFuture;
use vercel_core::{Token, TokenProvider};

use crate::{Claims, Error, HEADER, Result, claims};

/// The token file some Vercel runtimes mount, read by vercel-py.
const MOUNTED_TOKEN: &str = "/var/run/secrets/vercel.com/token";
/// Re-read the mounted file this long before its token expires.
const MOUNTED_REFRESH_BUFFER_SECS: u64 = 60;
/// After a failed read, wait this long before trying the file again.
const MOUNTED_RETRY_SECS: u64 = 30;
/// A remembered token this close to expiry is replaced from the sources
/// below it when they have one.
pub(crate) const EXPIRY_LEEWAY: Duration = Duration::from_secs(MOUNTED_REFRESH_BUFFER_SECS);

const MISSING: &str = "the `x-vercel-oidc-token` request header and `VERCEL_OIDC_TOKEN` are \
    not set. On Vercel, pass the request headers; locally, run `vercel link` and \
    `vercel env pull` (or `vercel login` for automatic refresh)";

/// Finds the deployment's Vercel OIDC token; see the [crate docs](crate) for
/// the lookup order.
///
/// Cheap to clone (an `Arc` inside); clones share the most recent valid
/// token seen. Implements [`TokenProvider`] (without request
/// headers), so it can be passed to SDK clients directly.
#[derive(Clone)]
pub struct OidcToken {
    inner: Arc<Inner>,
}

struct Inner {
    /// The most recent valid token seen (header, file or refresh).
    cached: ArcSwapOption<Cached>,
    mounted: MountedFile,
    #[cfg(not(feature = "local-refresh"))]
    _no_local_refresh: bool,
    #[cfg(feature = "local-refresh")]
    refresh: crate::refresh::LocalRefresh,
}

struct Cached {
    token: Token,
    expires_at: SystemTime,
}

impl fmt::Debug for OidcToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcToken")
            .field("cached", &self.inner.cached.load().is_some())
            .finish_non_exhaustive()
    }
}

impl Default for OidcToken {
    fn default() -> Self {
        Self::from_env()
    }
}

impl OidcToken {
    /// A lookup chain with the default sources; reads nothing yet.
    pub fn from_env() -> Self {
        Self::builder().build()
    }

    /// Configures the lookup chain.
    pub fn builder() -> OidcTokenBuilder {
        OidcTokenBuilder::default()
    }

    /// Resolves the token, preferring this request's `x-vercel-oidc-token`
    /// header. Fails with [`Error::Missing`] when no source has one.
    ///
    /// The future owns everything it uses, so it is `Send + 'static`.
    pub fn token_for(&self, headers: &HeaderMap) -> BoxFuture<'static, Result<Token>> {
        let header = headers
            .get(HEADER)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .map(Token::from);
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.resolve(header).await })
    }

    /// Offers a token taken from a request's `x-vercel-oidc-token` header:
    /// returns whether it can be used now (it has not expired), and keeps
    /// it for later calls without headers. Synchronous and cheap, for code
    /// that sees requests but resolves tokens outside them.
    pub fn observe(&self, token: &Token) -> bool {
        self.inner.observe(token, SystemTime::now())
    }

    /// Resolves the token without request headers.
    pub fn token(&self) -> BoxFuture<'static, Result<Token>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.resolve(None).await })
    }
}

impl TokenProvider for OidcToken {
    fn token(&self) -> BoxFuture<'static, vercel_core::Result<Token>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.resolve(None).await.map_err(Into::into) })
    }
}

impl Inner {
    // @lat: [[oidc#Token Chain]]
    async fn resolve(&self, header: Option<Token>) -> Result<Token> {
        let now = SystemTime::now();
        // 1. The request's own header, unless it has expired; a token that is
        //    not a JWT is passed through, as vercel-py does.
        if let Some(token) = header
            && self.observe(&token, now)
        {
            return Ok(token);
        }
        // 2. The most recent token seen, while it is not about to expire.
        if let Some(cached) = self.cached_at(now + EXPIRY_LEEWAY) {
            return Ok(cached);
        }
        // 3. VERCEL_OIDC_TOKEN, while unexpired.
        if let Some(token) = vercel_core::env::token(crate::ENV_VAR)? {
            match claims(&token) {
                Err(_) => return Ok(token),
                Ok(claims) if !claims.is_expired_at(now) => return Ok(token),
                Ok(_) => {}
            }
        }
        // 4. The mounted token file.
        if let Some((token, claims)) = self.mounted.read(now).await {
            self.remember(&token, &claims);
            return Ok(token);
        }
        // 5. The CLI login, next to a linked project.
        #[cfg(feature = "local-refresh")]
        let refreshed = match self.refresh.token().await {
            Ok(Some(found)) => {
                if let Ok(claims) = claims(&found) {
                    self.remember(&found, &claims);
                }
                return Ok(found);
            }
            Ok(None) => None,
            Err(err) => Some(err),
        };
        // A remembered token close to expiry beats none, or a failed refresh.
        if let Some(cached) = self.cached_at(SystemTime::now()) {
            return Ok(cached);
        }
        #[cfg(feature = "local-refresh")]
        if let Some(err) = refreshed {
            return Err(err);
        }
        Err(Error::Missing(MISSING.into()))
    }

    /// Whether `token` is usable at `now`; remembers it if it is a JWT.
    fn observe(&self, token: &Token, now: SystemTime) -> bool {
        match claims(token) {
            Err(_) => true,
            Ok(claims) if claims.is_expired_at(now) => false,
            Ok(claims) => {
                self.remember(token, &claims);
                true
            }
        }
    }

    /// The remembered token, if it is still valid at `at`.
    fn cached_at(&self, at: SystemTime) -> Option<Token> {
        let cached = self.cached.load();
        let cached = cached.as_ref()?;
        (cached.expires_at > at).then(|| cached.token.clone())
    }

    /// Remembers `token` as the most recent one seen. The latest wins, not
    /// the longest-lived, so a token with a forged far-future `exp` (claims
    /// are not verified) is replaced by the next genuine one.
    fn remember(&self, token: &Token, claims: &Claims) {
        if let Some(expires_at) = claims.expires_at() {
            self.cached.store(Some(Arc::new(Cached {
                token: token.clone(),
                expires_at,
            })));
        }
    }
}

/// Configures an [`OidcToken`]. Created by [`OidcToken::builder`].
#[derive(Debug, Default)]
#[must_use]
pub struct OidcTokenBuilder {
    mounted: Option<PathBuf>,
    no_local_refresh: bool,
    #[cfg(feature = "local-refresh")]
    http_client: Option<reqwest::Client>,
}

impl OidcTokenBuilder {
    /// Reads the mounted token from `path` instead of
    /// `/var/run/secrets/vercel.com/token`.
    pub fn mounted_token_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.mounted = Some(path.into());
        self
    }

    /// Skips minting tokens from the CLI login, even with feature
    /// `local-refresh`.
    pub fn without_local_refresh(mut self) -> Self {
        self.no_local_refresh = true;
        self
    }

    /// Connection pool for minting tokens from the CLI login (feature
    /// `local-refresh`); by default one is built when first needed.
    #[cfg(feature = "local-refresh")]
    #[cfg_attr(docsrs, doc(cfg(feature = "local-refresh")))]
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// Builds the lookup chain. Reads nothing until a token is requested.
    pub fn build(self) -> OidcToken {
        OidcToken {
            inner: Arc::new(Inner {
                cached: ArcSwapOption::empty(),
                mounted: MountedFile::new(self.mounted.unwrap_or_else(|| MOUNTED_TOKEN.into())),
                #[cfg(not(feature = "local-refresh"))]
                _no_local_refresh: self.no_local_refresh,
                #[cfg(feature = "local-refresh")]
                refresh: crate::refresh::LocalRefresh::new(
                    self.http_client,
                    !self.no_local_refresh,
                ),
            }),
        }
    }
}

/// The mounted token file, re-read only when its token nears expiry.
struct MountedFile {
    path: PathBuf,
    /// Seconds since the epoch before which the file is not read again.
    next_read: AtomicU64,
    /// The token last read, served until the file is due again, so a token
    /// remembered later (a request header) cannot hide it.
    last: ArcSwapOption<(Token, Claims)>,
}

impl MountedFile {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            next_read: AtomicU64::new(0),
            last: ArcSwapOption::empty(),
        }
    }

    async fn read(&self, now: SystemTime) -> Option<(Token, Claims)> {
        let now_secs = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
        if now_secs < self.next_read.load(Ordering::Relaxed) {
            return self
                .last
                .load_full()
                .filter(|last| !last.1.is_expired_at(now))
                .map(|last| (*last).clone());
        }
        let found = read_token_file(&self.path)
            .and_then(|token| claims(&token).ok().map(|claims| (token, claims)))
            .filter(|(_, claims)| !claims.is_expired_at(now));
        let next = match &found {
            Some((_, claims)) => claims
                .expires_at()
                .and_then(|exp| exp.duration_since(UNIX_EPOCH).ok())
                .map_or(now_secs, |exp| {
                    exp.as_secs().saturating_sub(MOUNTED_REFRESH_BUFFER_SECS)
                }),
            None => now_secs + MOUNTED_RETRY_SECS,
        };
        self.next_read.store(next, Ordering::Relaxed);
        match found {
            Some(found) => {
                self.last.store(Some(Arc::new(found.clone())));
                Some(found)
            }
            // A failed re-read keeps serving the last token while it is valid.
            None => self
                .last
                .load_full()
                .filter(|last| !last.1.is_expired_at(now))
                .map(|last| (*last).clone()),
        }
    }
}

/// Reads a whole file as a token, trimmed; `None` if missing or empty.
pub(crate) fn read_token_file(path: &std::path::Path) -> Option<Token> {
    let bytes = secrecy::zeroize::Zeroizing::new(std::fs::read(path).ok()?);
    let text = std::str::from_utf8(&bytes).ok()?.trim();
    (!text.is_empty()).then(|| Token::from(text))
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use super::*;
    use crate::claims::tests::jwt;

    const NO_FILE: &str = "/nonexistent/token";

    fn chain(mounted: impl Into<PathBuf>) -> OidcToken {
        OidcToken::builder()
            .mounted_token_path(mounted)
            .without_local_refresh()
            .build()
    }

    fn headers(token: &Token) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(HEADER, HeaderValue::from_str(token.expose()).unwrap());
        headers
    }

    /// A token expiring `secs` from now.
    fn expiring_in(secs: u64) -> Token {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        jwt(&format!(r#"{{"exp":{}}}"#, now + secs))
    }

    async fn resolve(oidc: &OidcToken) -> String {
        oidc.token().await.unwrap().expose().to_owned()
    }

    #[tokio::test]
    async fn request_headers_win_and_are_remembered() {
        let fresh = jwt(r#"{"exp":4102444800}"#);
        let oidc = chain(NO_FILE);
        assert_eq!(
            oidc.token_for(&headers(&fresh)).await.unwrap().expose(),
            fresh.expose()
        );
        assert_eq!(resolve(&oidc).await, fresh.expose());
        // An expired header falls back to the remembered token.
        let expired = jwt(r#"{"exp":1}"#);
        assert_eq!(
            oidc.token_for(&headers(&expired)).await.unwrap().expose(),
            fresh.expose()
        );
        assert!(!oidc.observe(&expired));
    }

    #[tokio::test]
    async fn a_forged_long_lived_header_does_not_stick() {
        let oidc = chain(NO_FILE);
        oidc.token_for(&headers(&jwt(r#"{"exp":253402300799}"#)))
            .await
            .unwrap();
        let genuine = jwt(r#"{"exp":4102444800}"#);
        assert_eq!(
            oidc.token_for(&headers(&genuine)).await.unwrap().expose(),
            genuine.expose()
        );
        assert_eq!(resolve(&oidc).await, genuine.expose());
    }

    #[tokio::test]
    async fn mounted_tokens_outlast_expiring_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let expiring = expiring_in(20);
        // With nothing better, an expiring token is still served.
        let oidc = chain(&path);
        assert!(oidc.observe(&expiring));
        assert_eq!(resolve(&oidc).await, expiring.expose());
        // Near its expiry, the mounted token replaces it…
        let mounted = jwt(r#"{"exp":4102444800}"#);
        std::fs::write(&path, format!("{}\n", mounted.expose())).unwrap();
        let oidc = chain(&path);
        assert!(oidc.observe(&expiring));
        assert_eq!(resolve(&oidc).await, mounted.expose());
        // …and stays served between re-reads, even after a later header.
        assert!(oidc.observe(&expiring_in(20)));
        assert_eq!(resolve(&oidc).await, mounted.expose());
    }
}
