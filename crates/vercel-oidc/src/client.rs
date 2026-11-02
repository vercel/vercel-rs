//! [`OidcClient`], its builder, and the [`TokenRequest`] builder.

use std::collections::HashMap;
use std::fmt;
use std::future::IntoFuture;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use http::HeaderMap;
use vercel_core::token::BoxFuture;
use vercel_core::{Token, TokenProvider};

use crate::config::Env;
use crate::file::TokenFile;
use crate::{Claims, Error, Result};

/// Vercel's OIDC service: token exchange and signing keys.
pub(crate) const DEFAULT_OIDC_URL: &str = "https://oidc.vercel.com";

/// Environment and file tokens with less than this left yield to fresher
/// sources (the token file, a local refresh) when they have one.
pub(crate) const REFRESH_BUFFER: Duration = Duration::from_secs(15 * 60);

const MISSING: &str = "the `x-vercel-oidc-token` request header, `VERCEL_OIDC_TOKEN` and \
    `VERCEL_OIDC_TOKEN_FILE` are not set. On Vercel, pass the request headers; locally, run \
    `vercel link` and `vercel env pull` (or `vercel login` for automatic refresh)";

/// The connection pool for requests the client makes: the configured one,
/// or one built when first needed.
#[derive(Default)]
pub(crate) struct Http {
    configured: Option<reqwest::Client>,
    built: arc_swap::ArcSwapOption<reqwest::Client>,
}

impl Http {
    pub(crate) fn client(&self) -> Result<reqwest::Client> {
        if let Some(client) = &self.configured {
            return Ok(client.clone());
        }
        if let Some(client) = self.built.load_full() {
            return Ok((*client).clone());
        }
        let client = vercel_core::http::build_client()?;
        self.built.store(Some(Arc::new(client.clone())));
        Ok(client)
    }
}

/// Which project to mint for, beyond (or instead of) the linked one; only
/// local refresh uses it.
#[derive(Clone, Debug, Default)]
#[cfg_attr(not(feature = "local-refresh"), allow(dead_code))]
pub(crate) struct Target {
    pub(crate) project: Option<String>,
    pub(crate) team: Option<String>,
}

tokio::task_local! {
    pub(crate) static REQUEST_TOKEN: Option<Token>;
}

/// Finds the Vercel OIDC token of this deployment (or, in development, of the
/// linked project); see the [crate docs](crate) for the lookup order.
///
/// Built once and shared: cheap to clone (an `Arc` inside), and it implements
/// [`TokenProvider`], so it can be handed to SDK clients directly.
#[derive(Clone)]
pub struct OidcClient {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub(crate) env: Env,
    pub(crate) http: Http,
    file: TokenFile,
    expiration_buffer: Duration,
    target: Target,
    oidc_url: reqwest::Url,
    retry: vercel_core::RetryPolicy,
    exchanged: crate::exchange::ExchangeCache,
    #[cfg(feature = "local-refresh")]
    refresh: crate::refresh::LocalRefresh,
    #[cfg(feature = "verify")]
    pub(crate) jwks: crate::jwks::Jwks,
}

impl fmt::Debug for OidcClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcClient")
            .field("on_vercel", &self.inner.env.on_vercel)
            .finish_non_exhaustive()
    }
}

impl OidcClient {
    /// The request header carrying the deployment's OIDC token on Vercel.
    pub const HEADER: &str = "x-vercel-oidc-token";
    /// The environment variable holding a token (builds, `vercel env pull`).
    pub const ENV_VAR: &str = "VERCEL_OIDC_TOKEN";
    /// The environment variable naming a file that holds the token, which
    /// some runtimes rotate in place.
    pub const TOKEN_FILE_VAR: &str = "VERCEL_OIDC_TOKEN_FILE";

    /// A client configured from the process environment, read once now.
    /// Does no I/O beyond reading the environment.
    pub fn from_env() -> Result<Self> {
        Self::builder().build()
    }

    /// Configures a client.
    pub fn builder() -> OidcClientBuilder {
        OidcClientBuilder::default()
    }

    /// Looks up a token. Set the request's headers when there is one, then
    /// `.await` it (or call `.send()`).
    ///
    /// ```no_run
    /// # async fn run(oidc: vercel_oidc::OidcClient, headers: http::HeaderMap) -> vercel_oidc::Result<()> {
    /// let token = oidc.token().headers(&headers).await?;
    /// # Ok(()) }
    /// ```
    pub fn token(&self) -> TokenRequest {
        TokenRequest {
            client: self.clone(),
            header: None,
            expiration_buffer: None,
            target: self.inner.target.clone(),
            exchange: crate::exchange::Exchange::default(),
        }
    }
}

impl TokenProvider for OidcClient {
    fn token(&self) -> BoxFuture<'static, vercel_core::Result<Token>> {
        let request = OidcClient::token(self);
        Box::pin(async move { request.send().await.map_err(Into::into) })
    }
}

/// Looks up a token. Created by [`OidcClient::token`]; set options, then
/// `.await` it.
#[must_use = "requests do nothing until awaited"]
pub struct TokenRequest {
    client: OidcClient,
    /// `Some` once `headers` was called: the request's token, if it had one.
    header: Option<Option<Token>>,
    expiration_buffer: Option<Duration>,
    target: Target,
    exchange: crate::exchange::Exchange,
}

impl fmt::Debug for TokenRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenRequest")
            .field("expiration_buffer", &self.expiration_buffer)
            .finish_non_exhaustive()
    }
}

impl TokenRequest {
    /// The incoming request's headers: its `x-vercel-oidc-token` is used
    /// while unexpired. Without this, the token of the enclosing
    /// [`RequestContext::scope`] is used, if any.
    ///
    /// Only Vercel sets this header; where clients can reach the app
    /// directly, pass headers only from requests that came through Vercel.
    pub fn headers(mut self, headers: &HeaderMap) -> Self {
        self.header = Some(header_token(headers));
        self
    }

    /// Requires the token to stay valid this long (default: the client's,
    /// zero unless set); sources whose token expires sooner are skipped.
    pub fn expiration_buffer(mut self, buffer: Duration) -> Self {
        self.expiration_buffer = Some(buffer);
        self
    }

    /// Mints for this project (an id or slug) in local development,
    /// instead of the linked one.
    #[cfg(feature = "local-refresh")]
    #[cfg_attr(docsrs, doc(cfg(feature = "local-refresh")))]
    pub fn project(mut self, project: impl Into<String>) -> Self {
        self.target.project = Some(project.into());
        self
    }

    /// Mints for a project of this team (an id or slug) in local
    /// development, instead of the linked one's.
    #[cfg(feature = "local-refresh")]
    #[cfg_attr(docsrs, doc(cfg(feature = "local-refresh")))]
    pub fn team(mut self, team: impl Into<String>) -> Self {
        self.target.team = Some(team.into());
        self
    }

    /// Exchanges the token for one with this audience at Vercel's OIDC
    /// service; exchanged tokens are cached until they expire.
    pub fn audience(mut self, audience: impl Into<String>) -> Self {
        self.exchange.audience = Some(audience.into());
        self
    }

    /// The `jti` to set on the exchanged token (with [`audience`](Self::audience)).
    pub fn jti(mut self, jti: impl Into<String>) -> Self {
        self.exchange.jti = Some(jti.into());
        self
    }

    /// Exchanges again instead of using a cached exchanged token (with
    /// [`audience`](Self::audience)).
    pub fn skip_cache(mut self) -> Self {
        self.exchange.skip_cache = true;
        self
    }

    /// Looks up the token. Fails with [`Error::Missing`] when no source has
    /// one. The future owns everything it uses, so it is `Send + 'static`.
    pub fn send(self) -> impl Future<Output = Result<Token>> + Send + 'static {
        let Self {
            client,
            header,
            expiration_buffer,
            target,
            exchange,
        } = self;
        async move {
            // Read when the future first runs, inside the caller's scope.
            let header = match header {
                Some(header) => header,
                None => REQUEST_TOKEN.try_with(Clone::clone).ok().flatten(),
            };
            let inner = &client.inner;
            let buffer = expiration_buffer.unwrap_or(inner.expiration_buffer);
            let Some(audience) = &exchange.audience else {
                if exchange.jti.is_some() || exchange.skip_cache {
                    return Err(Error::Core(vercel_core::Error::config(
                        "`jti` and `skip_cache` need an `audience` to exchange for",
                    )));
                }
                return inner.resolve(header, buffer, &target, true).await;
            };
            let token = inner.resolve(header, buffer, &target, true).await?;
            crate::exchange::exchange(
                &inner.http.client()?,
                &inner.oidc_url,
                &inner.retry,
                &inner.exchanged,
                &token,
                audience,
                &exchange,
            )
            .await
        }
    }
}

impl IntoFuture for TokenRequest {
    type Output = Result<Token>;
    type IntoFuture = BoxFuture<'static, Result<Token>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

/// The OIDC token of the request being handled, for code that looks up
/// tokens without seeing the request's headers (an SDK client holding the
/// [`OidcClient`] as a [`TokenProvider`]).
///
/// The token is visible only inside [`scope`](Self::scope), so one request's
/// token is never used for another.
///
/// ```no_run
/// # async fn run(oidc: vercel_oidc::OidcClient, headers: http::HeaderMap) {
/// use vercel_oidc::RequestContext;
///
/// let response = RequestContext::from_headers(&headers)
///     .scope(async {
///         // Every token lookup in here uses this request's token.
///         oidc.token().await
///     })
///     .await;
/// # }
/// ```
#[derive(Clone, Default)]
pub struct RequestContext {
    token: Option<Token>,
}

impl fmt::Debug for RequestContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestContext")
            .field("token", &self.token.as_ref().map(|_| "***"))
            .finish()
    }
}

impl RequestContext {
    /// The context of a request with these headers.
    pub fn from_headers(headers: &HeaderMap) -> Self {
        Self {
            token: header_token(headers),
        }
    }

    /// Runs `future` with this request's token visible to token lookups
    /// that are not given headers.
    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        REQUEST_TOKEN.scope(self.token, future)
    }
}

pub(crate) fn header_token(headers: &HeaderMap) -> Option<Token> {
    headers
        .get(OidcClient::HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(Token::from)
}

impl Inner {
    // @lat: [[oidc#Token Chain]]
    pub(crate) async fn resolve(
        &self,
        header: Option<Token>,
        buffer: Duration,
        target: &Target,
        refresh: bool,
    ) -> Result<Token> {
        #[cfg(not(feature = "local-refresh"))]
        let _ = (target, refresh);
        let now = SystemTime::now();
        let need = now.checked_add(buffer).unwrap_or(now);
        let fresh = now.checked_add(REFRESH_BUFFER.max(buffer)).unwrap_or(need);
        // A token that is not a JWT has no expiry to check: it is passed on.
        let valid_at = |token: &Token, at| Claims::decode(token).map(|c| !c.is_expired_at(at));
        if let Some(token) = header
            && valid_at(&token, need).unwrap_or(true)
        {
            return Ok(token);
        }
        let mut fallback = None;
        if let Some(token) = &self.env.oidc_token {
            match valid_at(token, fresh) {
                Err(_) | Ok(true) => return Ok(token.clone()),
                Ok(false) if valid_at(token, need).unwrap_or(false) => {
                    fallback = Some(token.clone());
                }
                Ok(false) => {}
            }
        }
        if let Some((token, claims)) = self.file.read(now).await
            && !claims.is_expired_at(need)
        {
            return Ok(token);
        }
        #[cfg(feature = "local-refresh")]
        let refreshed = match refresh {
            false => None,
            true => match self
                .refresh
                .token(&self.http, &self.env, target, need, fresh)
                .await
            {
                Ok(Some(token)) => return Ok(token),
                Ok(None) => None,
                Err(err) => Some(err),
            },
        };
        // An environment token close to expiry beats none, or a failed
        // refresh, while it still lasts.
        if let Some(token) = fallback {
            let need = SystemTime::now().checked_add(buffer).unwrap_or(now);
            if valid_at(&token, need).unwrap_or(false) {
                return Ok(token);
            }
        }
        #[cfg(feature = "local-refresh")]
        if let Some(err) = refreshed {
            return Err(err);
        }
        Err(Error::missing(MISSING))
    }
}

/// Configures an [`OidcClient`]. Created by [`OidcClient::builder`].
#[derive(Default)]
#[must_use]
pub struct OidcClientBuilder {
    env: Option<HashMap<String, String>>,
    token_file: Option<PathBuf>,
    expiration_buffer: Duration,
    no_local_refresh: bool,
    http: Option<reqwest::Client>,
    oidc_url: Option<String>,
    retry: Option<vercel_core::RetryPolicy>,
    #[cfg(feature = "local-refresh")]
    local: LocalOptions,
}

#[cfg(feature = "local-refresh")]
#[derive(Default)]
struct LocalOptions {
    api_url: Option<String>,
    project: Option<String>,
    team: Option<String>,
    project_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    cli_config_dir: Option<PathBuf>,
}

impl fmt::Debug for OidcClientBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcClientBuilder")
            .field("token_file", &self.token_file)
            .field("expiration_buffer", &self.expiration_buffer)
            .field("no_local_refresh", &self.no_local_refresh)
            .finish_non_exhaustive()
    }
}

impl OidcClientBuilder {
    /// Reads configuration from these variables instead of the process
    /// environment, and the working directory is not used: for tests and
    /// embedders. Unset variables are absent.
    pub fn env<K, V>(mut self, vars: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        self.env = Some(
            vars.into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        );
        self
    }

    /// Reads the token file at `path` instead of the one named by
    /// `VERCEL_OIDC_TOKEN_FILE`.
    pub fn token_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.token_file = Some(path.into());
        self
    }

    /// Requires tokens to stay valid this long (default: zero); a request
    /// can override it.
    pub fn expiration_buffer(mut self, buffer: Duration) -> Self {
        self.expiration_buffer = buffer;
        self
    }

    /// Never mints tokens from the Vercel CLI login, even with feature
    /// `local-refresh`.
    pub fn without_local_refresh(mut self) -> Self {
        self.no_local_refresh = true;
        self
    }

    /// The Vercel API to mint tokens from (default `https://api.vercel.com`).
    #[cfg(feature = "local-refresh")]
    #[cfg_attr(docsrs, doc(cfg(feature = "local-refresh")))]
    pub fn api_url(mut self, url: impl Into<String>) -> Self {
        self.local.api_url = Some(url.into());
        self
    }

    /// Connection pool for the client's own requests (minting, exchanges,
    /// Vercel's signing keys); by default one is built when first needed.
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.http = Some(client);
        self
    }

    /// Vercel's OIDC service, which exchanges tokens and publishes signing
    /// keys (default `https://oidc.vercel.com`). The issuers verified tokens
    /// must carry stay Vercel's own.
    pub fn oidc_url(mut self, url: impl Into<String>) -> Self {
        self.oidc_url = Some(url.into());
        self
    }

    /// Retries for minting and exchanges (default: vercel-core's default
    /// policy): transport errors, 429 and 5xx.
    pub fn retry(mut self, retry: vercel_core::RetryPolicy) -> Self {
        self.retry = Some(retry);
        self
    }

    /// Mints for this project (an id or slug) instead of the linked one;
    /// enough on its own when nothing is linked.
    #[cfg(feature = "local-refresh")]
    #[cfg_attr(docsrs, doc(cfg(feature = "local-refresh")))]
    pub fn project(mut self, project: impl Into<String>) -> Self {
        self.local.project = Some(project.into());
        self
    }

    /// Mints for a project of this team (an id or slug) instead of the
    /// linked one's.
    #[cfg(feature = "local-refresh")]
    #[cfg_attr(docsrs, doc(cfg(feature = "local-refresh")))]
    pub fn team(mut self, team: impl Into<String>) -> Self {
        self.local.team = Some(team.into());
        self
    }

    /// Looks for `.vercel/project.json` from this directory upwards,
    /// instead of the working directory.
    #[cfg(feature = "local-refresh")]
    #[cfg_attr(docsrs, doc(cfg(feature = "local-refresh")))]
    pub fn project_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.local.project_dir = Some(dir.into());
        self
    }

    /// Keeps the token cache (`com.vercel.token/`) under this directory
    /// instead of the user data directory.
    #[cfg(feature = "local-refresh")]
    #[cfg_attr(docsrs, doc(cfg(feature = "local-refresh")))]
    pub fn data_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.local.data_dir = Some(dir.into());
        self
    }

    /// Reads the Vercel CLI's login (`auth.json`, `config.json`) from this
    /// directory instead of the CLI's own.
    #[cfg(feature = "local-refresh")]
    #[cfg_attr(docsrs, doc(cfg(feature = "local-refresh")))]
    pub fn cli_config_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.local.cli_config_dir = Some(dir.into());
        self
    }

    /// Builds the client, reading the process environment now unless
    /// [`env`](Self::env) was given. Does no other I/O.
    pub fn build(self) -> Result<OidcClient> {
        let env = match self.env {
            Some(vars) => Env::from_vars(vars),
            None => Env::from_process()?,
        };
        let token_file = self.token_file.or_else(|| env.token_file.clone());
        #[cfg(feature = "local-refresh")]
        let (target, refresh) = {
            let local = self.local;
            let api_url = local
                .api_url
                .as_deref()
                .unwrap_or(crate::refresh::DEFAULT_API_URL);
            let api_url = reqwest::Url::parse(api_url).map_err(|_| {
                vercel_core::Error::config(format!("invalid Vercel API URL: {api_url}"))
            })?;
            let mut refresh = crate::refresh::LocalRefresh::new(api_url);
            refresh.enabled = !self.no_local_refresh;
            refresh.retry = self.retry.clone().unwrap_or_default();
            refresh.project_dir = local.project_dir;
            refresh.data_dir = local.data_dir;
            refresh.cli_config_dir = local.cli_config_dir;
            let target = Target {
                project: local.project,
                team: local.team,
            };
            (target, refresh)
        };
        #[cfg(not(feature = "local-refresh"))]
        let (target, _) = (Target::default(), self.no_local_refresh);
        let oidc_url = self.oidc_url.as_deref().unwrap_or(DEFAULT_OIDC_URL);
        let oidc_url = reqwest::Url::parse(oidc_url).map_err(|_| {
            vercel_core::Error::config(format!("invalid Vercel OIDC URL: {oidc_url}"))
        })?;
        Ok(OidcClient {
            inner: Arc::new(Inner {
                env,
                http: Http {
                    configured: self.http,
                    built: arc_swap::ArcSwapOption::empty(),
                },
                #[cfg(feature = "verify")]
                jwks: crate::jwks::Jwks::new(&oidc_url),
                file: TokenFile::new(token_file),
                expiration_buffer: self.expiration_buffer,
                target,
                oidc_url,
                retry: self.retry.unwrap_or_default(),
                exchanged: crate::exchange::ExchangeCache::default(),
                #[cfg(feature = "local-refresh")]
                refresh,
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use super::*;
    use crate::claims::tests::jwt;

    fn expiring_in(secs: u64) -> Token {
        let now = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        jwt(&format!(r#"{{"exp":{}}}"#, now + secs))
    }

    fn headers(token: &Token) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            OidcClient::HEADER,
            HeaderValue::from_str(token.expose()).unwrap(),
        );
        headers
    }

    /// A client that reads only `vars` and never mints.
    fn client(vars: &[(&str, &str)]) -> OidcClient {
        OidcClient::builder()
            .env(vars.iter().copied())
            .without_local_refresh()
            .build()
            .unwrap()
    }

    pub(crate) async fn resolve(request: TokenRequest) -> String {
        request.await.unwrap().expose().to_owned()
    }

    // @lat: [[tests#vercel-oidc#Request tokens stay with their request]]
    #[tokio::test]
    async fn request_tokens_stay_with_their_request() {
        let env_token = expiring_in(3600);
        let oidc = client(&[(OidcClient::ENV_VAR, env_token.expose())]);
        let request_token = expiring_in(3600);
        // The request's own token wins.
        let token = resolve(oidc.token().headers(&headers(&request_token))).await;
        assert_eq!(token, request_token.expose());
        // It is not remembered: later lookups without headers use the
        // environment, even a far-future forged one would not stick.
        assert_eq!(resolve(oidc.token()).await, env_token.expose());
        // Inside a request scope, lookups without headers see that
        // request's token; other scopes and code outside do not.
        let scoped = RequestContext::from_headers(&headers(&request_token))
            .scope(async { resolve(oidc.token()).await })
            .await;
        assert_eq!(scoped, request_token.expose());
        let other = RequestContext::from_headers(&HeaderMap::new())
            .scope(async { resolve(oidc.token()).await })
            .await;
        assert_eq!(other, env_token.expose());
        // `TokenProvider` sees the scope too.
        let provider: Arc<dyn TokenProvider> = Arc::new(oidc.clone());
        let through_provider = RequestContext::from_headers(&headers(&request_token))
            .scope(async { provider.token().await.unwrap().expose().to_owned() })
            .await;
        assert_eq!(through_provider, request_token.expose());
        // An expired request token falls through to the environment.
        let expired = jwt(r#"{"exp":1}"#);
        assert_eq!(
            resolve(oidc.token().headers(&headers(&expired))).await,
            env_token.expose()
        );
    }

    // @lat: [[tests#vercel-oidc#Tokens near expiry yield to fresher sources]]
    #[tokio::test]
    async fn tokens_near_expiry_yield_to_fresher_sources() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        let from_file = expiring_in(3600);
        std::fs::write(&file, from_file.expose()).unwrap();
        let file = file.to_str().unwrap();
        // More than 15 minutes left: the environment token is used.
        let lasting = expiring_in(20 * 60);
        let oidc = client(&[
            (OidcClient::ENV_VAR, lasting.expose()),
            (OidcClient::TOKEN_FILE_VAR, file),
        ]);
        assert_eq!(resolve(oidc.token()).await, lasting.expose());
        // Less: the file's token is preferred…
        let expiring = expiring_in(10 * 60);
        let oidc = client(&[
            (OidcClient::ENV_VAR, expiring.expose()),
            (OidcClient::TOKEN_FILE_VAR, file),
        ]);
        assert_eq!(resolve(oidc.token()).await, from_file.expose());
        // …but with no fresher source the old token is still served.
        let oidc = client(&[(OidcClient::ENV_VAR, expiring.expose())]);
        assert_eq!(resolve(oidc.token()).await, expiring.expose());
    }

    // @lat: [[tests#vercel-oidc#Expiration buffers skip short-lived tokens]]
    #[tokio::test]
    async fn expiration_buffers_skip_short_lived_tokens() {
        let short = expiring_in(5 * 60);
        let oidc = client(&[(OidcClient::ENV_VAR, short.expose())]);
        assert_eq!(resolve(oidc.token()).await, short.expose());
        let err = oidc
            .token()
            .expiration_buffer(Duration::from_secs(10 * 60))
            .await
            .unwrap_err();
        assert!(err.is_missing_credentials(), "{err}");
        // A request token is held to the buffer too.
        let err = oidc
            .token()
            .headers(&headers(&short))
            .expiration_buffer(Duration::from_secs(10 * 60))
            .await
            .unwrap_err();
        assert!(err.is_missing_credentials(), "{err}");
    }

    #[tokio::test]
    async fn opaque_tokens_are_passed_on() {
        let oidc = client(&[(OidcClient::ENV_VAR, "opaque")]);
        assert_eq!(resolve(oidc.token()).await, "opaque");
        let opaque = Token::from("from-request");
        assert_eq!(
            resolve(oidc.token().headers(&headers(&opaque))).await,
            "from-request"
        );
    }

    #[tokio::test]
    async fn missing_tokens_name_the_fix() {
        let err = client(&[]).token().await.unwrap_err();
        assert!(err.is_missing_credentials());
        assert!(err.to_string().contains("vercel env pull"), "{err}");
    }

    #[test]
    fn futures_are_send_and_static() {
        fn assert_send_static<T: Send + 'static>(_: &T) {}
        let oidc = client(&[]);
        let future = oidc.token().send();
        drop(oidc);
        assert_send_static(&future);
        assert_send_static(&RequestContext::default().scope(async {}));
    }
}
