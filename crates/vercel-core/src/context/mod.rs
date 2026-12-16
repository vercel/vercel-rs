//! [`Context`]: what every SDK client is configured from. It holds the
//! environment snapshot, the connection pool, the request being handled (if
//! any) and the Vercel OIDC token they lead to.
//!
//! Build one at start-up and give it to every client. Inside a request,
//! derive the request's context with [`Context::with_headers`] and hand
//! that to the calls made for the request. Nothing is ambient: a lookup
//! sees a request's headers only when it is given that request's context.
//!
//! ```no_run
//! # async fn run(headers: http::HeaderMap) -> vercel_core::Result<()> {
//! use vercel_core::Context;
//!
//! let ctx = Context::from_env()?;                         // once, at start-up
//! let request = ctx.with_headers(&headers);               // per request
//! let token = request.oidc_token().await?;                // this request's token
//! # drop(token); Ok(()) }
//! ```

use std::fmt;
use std::future::IntoFuture;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use http::HeaderMap;

use crate::env::Env;
use crate::token::BoxFuture;
use crate::{Error, Result, TlsConfig, Token};

#[cfg(feature = "local-refresh")]
mod dirs;
mod file;
pub(crate) mod jwt;
#[cfg(feature = "local-refresh")]
mod refresh;

use file::TokenFile;
#[cfg(feature = "local-refresh")]
#[cfg_attr(docsrs, doc(cfg(feature = "local-refresh")))]
pub use refresh::{LocalRefresh, LocalRefreshBuilder};

/// The request header carrying the deployment's OIDC token on Vercel.
pub const OIDC_HEADER: &str = "x-vercel-oidc-token";
/// The environment variable holding a token (builds, `vercel env pull`).
pub const OIDC_TOKEN_VAR: &str = "VERCEL_OIDC_TOKEN";
/// The environment variable naming a file that holds the token, which some
/// runtimes rotate in place.
pub const OIDC_TOKEN_FILE_VAR: &str = "VERCEL_OIDC_TOKEN_FILE";

/// Environment tokens with less than this left yield to local refresh when
/// it has one.
const REFRESH_BUFFER: Duration = Duration::from_secs(15 * 60);

const MISSING: &str = "the `x-vercel-oidc-token` request header, `VERCEL_OIDC_TOKEN` and \
    `VERCEL_OIDC_TOKEN_FILE` are not set. On Vercel, use the request's context \
    (`Context::with_headers`); locally, run `vercel link` and `vercel env pull` (or \
    `vercel login`, with feature `local-refresh`)";

// @lat: [[architecture#Crates#vercel-core#Context]]
/// Where SDK clients run: the environment, read once, the connection pool
/// they share, and inside a request that request's headers.
///
/// Cheap to clone (an `Arc` inside). Contexts derived with
/// [`with_headers`](Self::with_headers) share their parent's state, such as
/// the pool and the token file already read, so derive them per request
/// rather than building new ones. `Debug` prints header names, never values: some, like
/// `x-vercel-oidc-token`, are credentials.
#[derive(Clone)]
pub struct Context {
    shared: Arc<Shared>,
    headers: Option<Arc<HeaderMap>>,
}

struct Shared {
    env: Env,
    http: Http,
    oidc_token: Option<Token>,
    file: TokenFile,
    #[cfg(feature = "local-refresh")]
    refresh: Option<LocalRefresh>,
    /// `<issuer>/~token`.
    #[cfg(feature = "oidc-exchange")]
    oidc_token_url: Arc<str>,
    #[cfg(feature = "oidc-exchange")]
    oidc_cache: crate::oidc::cache::ExchangeCache,
}

/// The configured pool, or one built with the SDK defaults when first needed.
struct Http {
    configured: Option<reqwest::Client>,
    tls: TlsConfig,
    built: OnceLock<reqwest::Client>,
}

impl Http {
    fn client(&self) -> Result<reqwest::Client> {
        if let Some(client) = self.configured.as_ref().or_else(|| self.built.get()) {
            return Ok(client.clone());
        }
        let client = crate::http::build_client_with_tls(&self.tls)?;
        Ok(self.built.get_or_init(|| client).clone())
    }
}

impl fmt::Debug for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers = self.headers.as_ref().map(|headers| {
            let mut names: Vec<&str> = headers.keys().map(|name| name.as_str()).collect();
            names.sort_unstable();
            names
        });
        f.debug_struct("Context")
            .field("env", &self.shared.env)
            .field("headers", &headers)
            .finish_non_exhaustive()
    }
}

impl Context {
    /// A context configured from the process environment, read once now.
    /// Does no I/O beyond reading the environment.
    pub fn from_env() -> Result<Self> {
        Self::builder().build()
    }

    /// Configures a context.
    pub fn builder() -> ContextBuilder {
        ContextBuilder::default()
    }

    /// The environment snapshot.
    pub fn env(&self) -> &Env {
        &self.shared.env
    }

    /// The connection pool every client built from this context shares: the
    /// one given to the builder, else one built with the SDK defaults (and
    /// the builder's [`tls`](ContextBuilder::tls)) when first needed. Cheap
    /// to clone.
    ///
    /// Pools are bound to the runtime that drives their connections, so use
    /// one runtime for the life of the context.
    pub fn http_client(&self) -> Result<reqwest::Client> {
        self.shared.http.client()
    }

    /// The context of a request with these headers (copied), sharing
    /// everything else with this one.
    ///
    /// Only Vercel sets headers like `x-vercel-oidc-token`. Where clients
    /// can reach the app directly, use this only for requests that came
    /// through Vercel: any client could send them.
    pub fn with_headers(&self, headers: &HeaderMap) -> Self {
        Self {
            shared: self.shared.clone(),
            headers: Some(Arc::new(headers.clone())),
        }
    }

    /// The headers of the request this context is for, if any.
    pub fn headers(&self) -> Option<&HeaderMap> {
        self.headers.as_deref()
    }

    /// The value of the request header `name`, if present, non-empty and
    /// visible ASCII.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .as_ref()?
            .get(name)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
    }

    // @lat: [[architecture#Crates#vercel-core#Context#OIDC Token Chain]]
    /// Looks up the Vercel OIDC token, first hit wins:
    ///
    /// 1. the request's `x-vercel-oidc-token` header, while unexpired;
    /// 2. the file named by `VERCEL_OIDC_TOKEN_FILE`, re-read as it rotates;
    /// 3. `VERCEL_OIDC_TOKEN`, unless it has less than 15 minutes left and
    ///    local refresh has a token;
    /// 4. with feature `local-refresh`, outside Vercel: a token minted with
    ///    the Vercel CLI (`LocalRefresh`);
    /// 5. a `VERCEL_OIDC_TOKEN` close to expiry, while it lasts.
    ///
    /// Tokens that are not JWTs have no expiry to check and are passed on.
    pub fn oidc_token(&self) -> OidcTokenRequest {
        OidcTokenRequest {
            context: self.clone(),
            #[cfg(feature = "local-refresh")]
            project: None,
            #[cfg(feature = "local-refresh")]
            team: None,
            #[cfg(feature = "local-refresh")]
            use_refresh: true,
        }
    }

    /// Exchanges this context's OIDC token (or one given with
    /// [`ExchangeRequest::token`](crate::oidc::ExchangeRequest::token)) for
    /// one with this audience, at the issuer set with
    /// [`ContextBuilder::oidc_url`] (default `https://oidc.vercel.com`). The
    /// exchanged token expires when the original does, and is reused until
    /// then for the same issuer, token, audience and `jti` by this context
    /// and the contexts derived from it.
    #[cfg(feature = "oidc-exchange")]
    #[doc(hidden)]
    pub fn exchange_oidc_token(&self, audience: impl Into<String>) -> crate::oidc::ExchangeRequest {
        crate::oidc::ExchangeRequest::new(self.clone(), None, audience.into())
    }

    #[cfg(feature = "oidc-exchange")]
    pub(crate) fn oidc_token_url(&self) -> &Arc<str> {
        &self.shared.oidc_token_url
    }

    #[cfg(feature = "oidc-exchange")]
    pub(crate) fn oidc_cache(&self) -> &crate::oidc::cache::ExchangeCache {
        &self.shared.oidc_cache
    }
}

/// Configures a [`Context`]. Created by [`Context::builder`].
#[derive(Default)]
#[must_use]
pub struct ContextBuilder {
    env: Option<Env>,
    http_client: Option<reqwest::Client>,
    tls: Option<TlsConfig>,
    oidc_token_file: Option<PathBuf>,
    #[cfg(feature = "local-refresh")]
    refresh: Option<LocalRefresh>,
    #[cfg(feature = "local-refresh")]
    no_local_refresh: bool,
    #[cfg(feature = "oidc-exchange")]
    oidc_url: Option<String>,
}

impl fmt::Debug for ContextBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContextBuilder")
            .field("env", &self.env)
            .field("http_client", &self.http_client.is_some())
            .field("tls", &self.tls)
            .field("oidc_token_file", &self.oidc_token_file)
            .finish_non_exhaustive()
    }
}

impl ContextBuilder {
    /// Reads configuration from this snapshot instead of the process
    /// environment, e.g. one built from pairs in tests.
    pub fn env(mut self, env: Env) -> Self {
        self.env = Some(env);
        self
    }

    /// Uses an existing connection pool instead of building one. TLS
    /// settings from [`tls`](Self::tls) are then ignored; the pool's own
    /// apply.
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// TLS settings (e.g. extra corporate roots) for the pool the context
    /// builds.
    pub fn tls(mut self, tls: TlsConfig) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Reads the OIDC token file at `path` instead of the one named by
    /// `VERCEL_OIDC_TOKEN_FILE`.
    pub fn oidc_token_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.oidc_token_file = Some(path.into());
        self
    }

    /// Exchanges OIDC tokens at this issuer instead of
    /// `https://oidc.vercel.com` ([`Context::exchange_oidc_token`]).
    #[cfg(feature = "oidc-exchange")]
    #[doc(hidden)]
    pub fn oidc_url(mut self, url: impl Into<String>) -> Self {
        self.oidc_url = Some(url.into());
        self
    }

    /// Mints OIDC tokens with the Vercel CLI with these settings
    /// (default: [`LocalRefresh::new`]).
    #[cfg(feature = "local-refresh")]
    #[cfg_attr(docsrs, doc(cfg(feature = "local-refresh")))]
    pub fn local_refresh(mut self, refresh: LocalRefresh) -> Self {
        self.refresh = Some(refresh);
        self
    }

    /// Never mints OIDC tokens with the Vercel CLI, e.g. in deployed
    /// code. Does nothing without feature `local-refresh`, which leaves the
    /// code out; it is always available so code that may be built either
    /// way can call it.
    pub fn without_local_refresh(self) -> Self {
        Self {
            #[cfg(feature = "local-refresh")]
            no_local_refresh: true,
            ..self
        }
    }

    /// Builds the context, taking a snapshot of the process environment now
    /// unless [`env`](Self::env) was given. Does no other I/O; the pool is
    /// built when first needed. Fails only if the configuration is invalid,
    /// e.g. `VERCEL_OIDC_TOKEN` is not valid UTF-8.
    pub fn build(self) -> Result<Context> {
        let env = self.env.unwrap_or_else(Env::from_process);
        let oidc_token = env.token(OIDC_TOKEN_VAR)?;
        let token_file = self
            .oidc_token_file
            .or_else(|| env.path(OIDC_TOKEN_FILE_VAR));
        #[cfg(feature = "oidc-exchange")]
        let oidc_token_url = crate::oidc::token_url(
            self.oidc_url
                .as_deref()
                .unwrap_or(crate::oidc::DEFAULT_OIDC_URL),
        )?;
        Ok(Context {
            shared: Arc::new(Shared {
                file: TokenFile::new(token_file),
                http: Http {
                    configured: self.http_client,
                    tls: self.tls.unwrap_or_default(),
                    built: OnceLock::new(),
                },
                env,
                oidc_token,
                #[cfg(feature = "local-refresh")]
                refresh: match self.no_local_refresh {
                    true => None,
                    false => Some(self.refresh.unwrap_or_default()),
                },
                #[cfg(feature = "oidc-exchange")]
                oidc_token_url,
                #[cfg(feature = "oidc-exchange")]
                oidc_cache: Default::default(),
            }),
            headers: None,
        })
    }
}

/// Looks up the OIDC token. Created by [`Context::oidc_token`]; set
/// options, then `.await` it.
#[must_use = "requests do nothing until awaited"]
pub struct OidcTokenRequest {
    context: Context,
    #[cfg(feature = "local-refresh")]
    project: Option<String>,
    #[cfg(feature = "local-refresh")]
    team: Option<String>,
    #[cfg(feature = "local-refresh")]
    use_refresh: bool,
}

impl fmt::Debug for OidcTokenRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcTokenRequest").finish_non_exhaustive()
    }
}

impl OidcTokenRequest {
    /// Mints for this project (an id or slug) in local development, instead
    /// of the linked one or [`LocalRefresh`]'s.
    #[cfg(feature = "local-refresh")]
    #[cfg_attr(docsrs, doc(cfg(feature = "local-refresh")))]
    pub fn project(mut self, project: impl Into<String>) -> Self {
        self.project = Some(project.into());
        self
    }

    /// Mints for a project of this team (an id or slug) in local
    /// development.
    #[cfg(feature = "local-refresh")]
    #[cfg_attr(docsrs, doc(cfg(feature = "local-refresh")))]
    pub fn team(mut self, team: impl Into<String>) -> Self {
        self.team = Some(team.into());
        self
    }

    /// Looks only at the request, the token file and the environment,
    /// never minting with the Vercel CLI. Does nothing without feature
    /// `local-refresh`.
    pub fn without_local_refresh(self) -> Self {
        Self {
            #[cfg(feature = "local-refresh")]
            use_refresh: false,
            ..self
        }
    }

    /// Looks up the token. Fails with [`Error::MissingCredentials`] when no
    /// source has one. The future owns everything it uses, so it is
    /// `Send + 'static`.
    pub fn send(self) -> impl Future<Output = Result<Token>> + Send + 'static {
        self.resolve()
    }

    async fn resolve(self) -> Result<Token> {
        let shared = &self.context.shared;
        let now = SystemTime::now();
        let fresh = now.checked_add(REFRESH_BUFFER).unwrap_or(now);
        if let Some(token) = self.context.header(OIDC_HEADER).map(Token::from)
            && jwt::valid_at(&token, now).unwrap_or(true)
        {
            return Ok(token);
        }
        // The file is the source that rotates, so it beats the environment
        // token, which never changes for the life of the process.
        if let Some(token) = shared.file.read(now).await {
            return Ok(token);
        }
        let mut fallback = None;
        if let Some(token) = &shared.oidc_token {
            match jwt::valid_at(token, fresh) {
                Err(_) | Ok(true) => return Ok(token.clone()),
                Ok(false) if jwt::valid_at(token, now).unwrap_or(false) => {
                    fallback = Some(token.clone());
                }
                Ok(false) => {}
            }
        }
        #[cfg(feature = "local-refresh")]
        let refreshed = match &shared.refresh {
            Some(refresh) if self.use_refresh => {
                let project = self.project.as_deref();
                let team = self.team.as_deref();
                match refresh.token(&self.context, project, team, fresh).await {
                    Ok(Some(token)) => return Ok(token),
                    Ok(None) => None,
                    Err(err) => Some(err),
                }
            }
            _ => None,
        };
        // An environment token close to expiry beats none, or a failed
        // refresh, while it still lasts.
        if let Some(token) = fallback
            && jwt::valid_at(&token, SystemTime::now()).unwrap_or(false)
        {
            return Ok(token);
        }
        #[cfg(feature = "local-refresh")]
        if let Some(err) = refreshed {
            return Err(err);
        }
        Err(Error::missing_credentials(MISSING))
    }
}

impl IntoFuture for OidcTokenRequest {
    type Output = Result<Token>;
    type IntoFuture = BoxFuture<'static, Result<Token>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use super::jwt::tests::{expiring_in, jwt};
    use super::*;

    fn headers(token: &Token) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(OIDC_HEADER, HeaderValue::from_str(token.expose()).unwrap());
        headers
    }

    /// A context that reads only `vars` and never mints.
    fn context(vars: &[(&str, &str)]) -> Context {
        Context::builder()
            .env(vars.iter().copied().collect())
            .without_local_refresh()
            .build()
            .unwrap()
    }

    async fn resolve(request: OidcTokenRequest) -> String {
        request.await.unwrap().expose().to_owned()
    }

    // @lat: [[tests#vercel-core#Context#Request tokens stay with their request]]
    #[tokio::test]
    async fn request_tokens_stay_with_their_request() {
        let env_token = expiring_in(3600);
        let ctx = context(&[(OIDC_TOKEN_VAR, env_token.expose())]);
        let request_token = expiring_in(3600);
        // The request's own token wins.
        let request = ctx.with_headers(&headers(&request_token));
        assert_eq!(resolve(request.oidc_token()).await, request_token.expose());
        // It is not remembered: the app context, and another request's,
        // use the environment.
        assert_eq!(resolve(ctx.oidc_token()).await, env_token.expose());
        let other = ctx.with_headers(&HeaderMap::new());
        assert_eq!(resolve(other.oidc_token()).await, env_token.expose());
        // An expired request token falls through to the environment.
        let expired = ctx.with_headers(&headers(&jwt(r#"{"exp":1}"#)));
        assert_eq!(resolve(expired.oidc_token()).await, env_token.expose());
    }

    // @lat: [[tests#vercel-core#Context#The token file beats the environment]]
    #[tokio::test]
    async fn the_token_file_beats_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let file = path.to_str().unwrap();
        let env_token = expiring_in(3600);
        let vars = [
            (OIDC_TOKEN_VAR, env_token.expose()),
            (OIDC_TOKEN_FILE_VAR, file),
        ];
        // No file yet: the environment token is used.
        assert_eq!(
            resolve(context(&vars).oidc_token()).await,
            env_token.expose()
        );
        // The file rotates, so its token wins over the environment's.
        let from_file = expiring_in(3600);
        std::fs::write(&path, from_file.expose()).unwrap();
        assert_eq!(
            resolve(context(&vars).oidc_token()).await,
            from_file.expose()
        );
        // An expired file token falls through to the environment.
        std::fs::write(&path, jwt(r#"{"exp":1}"#).expose()).unwrap();
        assert_eq!(
            resolve(context(&vars).oidc_token()).await,
            env_token.expose()
        );
        // With nothing fresher, an environment token near expiry is served.
        let expiring = expiring_in(10 * 60);
        let ctx = context(&[(OIDC_TOKEN_VAR, expiring.expose())]);
        assert_eq!(resolve(ctx.oidc_token()).await, expiring.expose());
    }

    #[tokio::test]
    async fn opaque_tokens_are_passed_on() {
        let ctx = context(&[(OIDC_TOKEN_VAR, "opaque")]);
        assert_eq!(resolve(ctx.oidc_token()).await, "opaque");
        let request = ctx.with_headers(&headers(&Token::from("from-request")));
        assert_eq!(resolve(request.oidc_token()).await, "from-request");
    }

    #[tokio::test]
    async fn missing_tokens_name_the_fix() {
        let err = context(&[]).oidc_token().await.unwrap_err();
        assert!(matches!(err, Error::MissingCredentials(_)), "{err}");
        assert!(err.to_string().contains("vercel env pull"), "{err}");
    }

    #[test]
    fn debug_never_prints_header_values() {
        let ctx = context(&[]).with_headers(&headers(&Token::from("secret")));
        let debug = format!("{ctx:?}");
        assert!(debug.contains("x-vercel-oidc-token"), "{debug}");
        assert!(!debug.contains("secret"), "{debug}");
    }

    // @lat: [[tests#vercel-core#Context#Contexts share one pool]]
    #[test]
    fn contexts_share_one_pool() {
        let ctx = context(&[]);
        let request = ctx.with_headers(&HeaderMap::new());
        // Built once, when first asked for: clones share it.
        let first = ctx.http_client().unwrap();
        assert!(ctx.shared.http.built.get().is_some());
        drop((first, request.http_client().unwrap()));
        assert!(Arc::ptr_eq(&ctx.shared, &request.shared));
        // A given pool is used as is, and none is built.
        let given = Context::builder()
            .env(Env::default())
            .http_client(crate::http::build_client().unwrap())
            .build()
            .unwrap();
        given.http_client().unwrap();
        assert!(given.shared.http.built.get().is_none());
    }

    #[test]
    fn futures_are_send_and_static() {
        fn assert_send_static<T: Send + 'static>(_: &T) {}
        let ctx = context(&[]);
        let future = ctx.oidc_token().send();
        drop(ctx);
        assert_send_static(&future);
    }
}
