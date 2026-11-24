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

mod file;
mod jwt;

use file::TokenFile;

/// The request header carrying the deployment's OIDC token on Vercel.
pub const OIDC_HEADER: &str = "x-vercel-oidc-token";
/// The environment variable holding a token (builds, `vercel env pull`).
pub const OIDC_TOKEN_VAR: &str = "VERCEL_OIDC_TOKEN";
/// The environment variable naming a file that holds the token, which some
/// runtimes rotate in place.
pub const OIDC_TOKEN_FILE_VAR: &str = "VERCEL_OIDC_TOKEN_FILE";

const MISSING: &str = "the `x-vercel-oidc-token` request header, `VERCEL_OIDC_TOKEN` and \
    `VERCEL_OIDC_TOKEN_FILE` are not set. On Vercel, use the request's context \
    (`Context::with_headers`); locally, run `vercel link` and `vercel env pull`";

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
    /// Pools are bound to the runtime that drives their connections: blocking
    /// clients use a `vercel_core::blocking::Context` (feature `blocking`),
    /// whose pool is driven by its own runtime.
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
    /// 3. `VERCEL_OIDC_TOKEN`, set in builds and by `vercel env pull`.
    ///
    /// Tokens that are not JWTs have no expiry to check and are passed on.
    pub fn oidc_token(&self) -> OidcTokenRequest {
        OidcTokenRequest {
            context: self.clone(),
            expiration_buffer: Duration::ZERO,
        }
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

    /// Builds the context, taking a snapshot of the process environment now
    /// unless [`env`](Self::env) was given. Does no other I/O; the pool is
    /// built when first needed. Fails only if `VERCEL_OIDC_TOKEN` is not
    /// valid UTF-8.
    pub fn build(self) -> Result<Context> {
        let env = self.env.unwrap_or_else(Env::from_process);
        let oidc_token = env.token(OIDC_TOKEN_VAR)?;
        let token_file = self
            .oidc_token_file
            .or_else(|| env.path(OIDC_TOKEN_FILE_VAR));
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
    expiration_buffer: Duration,
}

impl fmt::Debug for OidcTokenRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcTokenRequest")
            .field("expiration_buffer", &self.expiration_buffer)
            .finish_non_exhaustive()
    }
}

impl OidcTokenRequest {
    /// Requires the token to stay valid this long (default zero); sources
    /// whose token expires sooner are skipped.
    pub fn expiration_buffer(mut self, buffer: Duration) -> Self {
        self.expiration_buffer = buffer;
        self
    }

    /// Looks up the token. Fails with [`Error::MissingCredentials`] when no
    /// source has one. The future owns everything it uses, so it is
    /// `Send + 'static`.
    pub fn send(self) -> impl Future<Output = Result<Token>> + Send + 'static {
        self.resolve()
    }

    async fn resolve(self) -> Result<Token> {
        let shared = &self.context.shared;
        let buffer = self.expiration_buffer;
        let now = SystemTime::now();
        let need = now.checked_add(buffer).unwrap_or(now);
        if let Some(token) = self.context.header(OIDC_HEADER).map(Token::from)
            && jwt::valid_at(&token, need).unwrap_or(true)
        {
            return Ok(token);
        }
        // The file is the source that rotates, so it beats the environment
        // token, which never changes for the life of the process.
        if let Some((token, exp)) = shared.file.read(now, need).await
            && exp > need
        {
            return Ok(token);
        }
        if let Some(token) = &shared.oidc_token
            && jwt::valid_at(token, need).unwrap_or(true)
        {
            return Ok(token.clone());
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
        let builder = Context::builder().env(vars.iter().copied().collect());
        builder.build().unwrap()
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

    // @lat: [[tests#vercel-core#Context#Expiration buffers skip short-lived tokens]]
    #[tokio::test]
    async fn expiration_buffers_skip_short_lived_tokens() {
        let short = expiring_in(5 * 60);
        let ctx = context(&[(OIDC_TOKEN_VAR, short.expose())]);
        assert_eq!(resolve(ctx.oidc_token()).await, short.expose());
        let buffer = Duration::from_secs(10 * 60);
        let err = ctx
            .oidc_token()
            .expiration_buffer(buffer)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::MissingCredentials(_)), "{err}");
        // A request token is held to the buffer too.
        let request = ctx.with_headers(&headers(&short));
        let err = request
            .oidc_token()
            .expiration_buffer(buffer)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::MissingCredentials(_)), "{err}");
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
