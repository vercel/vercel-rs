//! The OIDC client and its builder.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use http::HeaderValue;
use reqwest::Url;
use vercel_context::Env;
use vercel_core::token::BoxFuture;
use vercel_core::{RetryPolicy, TlsConfig, Token, TokenProvider};

use crate::exchange::{ExchangeCache, ExchangeRequest};
use crate::identity::IdentityRequest;
use crate::jwks::JwksCache;
use crate::refresh::RefreshedToken;
use crate::source::TokenRequest;
use crate::verify::{Expect, VerifyRequest};
use crate::{Error, Result};

/// Resolves, exchanges and verifies Vercel OIDC tokens.
///
/// - [`OidcClient::token`]: the deployment's own token, from the request, a
///   token file or the environment; refreshed through the Vercel CLI login in
///   local development. Optionally exchanged for a custom audience.
/// - [`OidcClient::verify`]: authenticates an incoming token and checks it was
///   issued to the expected project and environment.
/// - [`OidcClient::identity`]: a stable digest of the identity a token names.
///
/// The client owns the caches behind these calls (Vercel's signing keys,
/// exchanged tokens, a token refreshed in development), so build one per
/// application and share it: clones are cheap and share everything. It is
/// also a [`TokenProvider`], so it can authenticate other SDK clients.
///
/// ```no_run
/// # async fn run() -> vercel_oidc::Result<()> {
/// use vercel_oidc::OidcClient;
///
/// let oidc = OidcClient::from_env()?;
/// let token = oidc.token().send().await?;
/// # drop(token); Ok(()) }
/// ```
#[derive(Clone)]
pub struct OidcClient {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub(crate) http: reqwest::Client,
    pub(crate) env: Env,
    pub(crate) api_url: Url,
    pub(crate) oidc_url: Url,
    pub(crate) user_agent: HeaderValue,
    pub(crate) retry: RetryPolicy,
    pub(crate) timeout: Duration,
    pub(crate) project: Option<String>,
    pub(crate) team: Option<String>,
    pub(crate) expiration_buffer: Duration,
    pub(crate) expected_project: Option<Expect>,
    pub(crate) expected_environment: Option<Expect>,
    pub(crate) leeway: Duration,
    pub(crate) project_dir: Option<PathBuf>,
    pub(crate) data_dir: Option<PathBuf>,
    pub(crate) cli_config_dir: Option<PathBuf>,
    pub(crate) refreshed: RefreshedToken,
    pub(crate) exchanges: ExchangeCache,
    pub(crate) jwks: JwksCache,
}

impl OidcClient {
    /// Vercel's REST API, used to refresh tokens in development.
    pub const DEFAULT_API_URL: &'static str = "https://api.vercel.com";
    /// Vercel's OIDC service: token exchange and signing keys.
    pub const DEFAULT_OIDC_URL: &'static str = "https://oidc.vercel.com";
    /// The issuer every Vercel OIDC token names, alone or followed by
    /// `/<team>`. Verification pins it whatever [`OidcClientBuilder::oidc_url`]
    /// is set to.
    pub const ISSUER: &'static str = "https://oidc.vercel.com";
    /// Default clock-skew allowance for `exp`, `nbf` and `iat`.
    pub const DEFAULT_LEEWAY: Duration = Duration::from_secs(60);
    /// Default timeout for each HTTP request attempt.
    pub const DEFAULT_TIMEOUT: Duration = vercel_core::http::DEFAULT_TIMEOUT;

    /// Configures a client.
    pub fn builder() -> OidcClientBuilder {
        OidcClientBuilder::default()
    }

    /// A client configured from the process environment
    /// ([`Env::from_env`]). Never fails for a missing token: tokens are
    /// resolved per call.
    pub fn from_env() -> Result<Self> {
        Self::builder().build()
    }

    /// Resolves the deployment's OIDC token; see [`TokenRequest`].
    pub fn token(&self) -> TokenRequest {
        TokenRequest::new(self.clone())
    }

    /// Exchanges `token` for one whose `aud` is `audience`; see
    /// [`ExchangeRequest`].
    pub fn exchange(
        &self,
        token: impl Into<Token>,
        audience: impl Into<String>,
    ) -> ExchangeRequest {
        ExchangeRequest::new(self.clone(), token.into(), audience.into())
    }

    /// Verifies an incoming token; see [`VerifyRequest`].
    pub fn verify(&self, token: impl Into<Token>) -> VerifyRequest {
        VerifyRequest::new(self.clone(), token.into())
    }

    /// Resolves the stable identity a token names; see [`IdentityRequest`].
    pub fn identity(&self, token: impl Into<Token>) -> IdentityRequest {
        IdentityRequest::new(self.clone(), token.into())
    }

    /// The configuration this client reads.
    pub fn env(&self) -> &Env {
        &self.inner.env
    }
}

impl TokenProvider for OidcClient {
    /// The deployment's token, as [`OidcClient::token`] resolves it with the
    /// client's defaults (and the current
    /// [`RequestContext`](vercel_context::RequestContext), if any).
    fn token(&self) -> BoxFuture<'static, vercel_core::Result<Token>> {
        let request = OidcClient::token(self).send();
        Box::pin(async move { request.await.map_err(Into::into) })
    }
}

impl fmt::Debug for OidcClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = &self.inner;
        f.debug_struct("OidcClient")
            .field("api_url", &inner.api_url.as_str())
            .field("oidc_url", &inner.oidc_url.as_str())
            .field("project", &inner.project)
            .field("team", &inner.team)
            .field("expiration_buffer", &inner.expiration_buffer)
            .field("expected_project", &inner.expected_project)
            .field("expected_environment", &inner.expected_environment)
            .field("leeway", &inner.leeway)
            .finish_non_exhaustive()
    }
}

/// Configures an [`OidcClient`]. Created by [`OidcClient::builder`].
///
/// Unset options fall back to the [`Env`], then to the SDK defaults.
#[derive(Default)]
#[must_use]
pub struct OidcClientBuilder {
    env: Option<Env>,
    http_client: Option<reqwest::Client>,
    tls: Option<TlsConfig>,
    timeout: Option<Duration>,
    retry: Option<RetryPolicy>,
    api_url: Option<String>,
    oidc_url: Option<String>,
    project: Option<String>,
    team: Option<String>,
    expiration_buffer: Option<Duration>,
    expected_project: Option<Expect>,
    expected_environment: Option<Expect>,
    leeway: Option<Duration>,
    project_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    cli_config_dir: Option<PathBuf>,
}

impl OidcClientBuilder {
    /// The configuration to read instead of the process environment: the
    /// token variables, `VERCEL_PROJECT_ID`, `VERCEL_TARGET_ENV`/`VERCEL_ENV`
    /// and the data-directory variables.
    pub fn env(mut self, env: Env) -> Self {
        self.env = Some(env);
        self
    }

    /// Uses an existing connection pool instead of building one. TLS settings
    /// from [`tls`](Self::tls) are then ignored.
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// TLS settings for the pool this builder creates.
    pub fn tls(mut self, tls: TlsConfig) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Timeout for each HTTP request attempt (default
    /// [`OidcClient::DEFAULT_TIMEOUT`]). Signing-key fetches use at most 10 s.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Retry policy for token refresh and exchange requests.
    pub fn retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = Some(retry);
        self
    }

    /// Overrides Vercel's REST API endpoint (default
    /// [`OidcClient::DEFAULT_API_URL`]).
    pub fn api_url(mut self, url: impl Into<String>) -> Self {
        self.api_url = Some(url.into());
        self
    }

    /// Overrides the OIDC service endpoint used for token exchange and
    /// signing keys (default [`OidcClient::DEFAULT_OIDC_URL`]), e.g. for a
    /// proxy. The accepted issuer stays [`OidcClient::ISSUER`].
    pub fn oidc_url(mut self, url: impl Into<String>) -> Self {
        self.oidc_url = Some(url.into());
        self
    }

    /// Project id (`prj_…`) or slug used to refresh tokens in development,
    /// instead of `.vercel/project.json`.
    pub fn project(mut self, project: impl Into<String>) -> Self {
        self.project = Some(project.into());
        self
    }

    /// Team id (`team_…`) or slug used to refresh tokens in development,
    /// instead of `.vercel/project.json`.
    pub fn team(mut self, team: impl Into<String>) -> Self {
        self.team = Some(team.into());
        self
    }

    /// Treats tokens expiring within `buffer` as expired, so development
    /// refreshes them early (default zero).
    pub fn expiration_buffer(mut self, buffer: Duration) -> Self {
        self.expiration_buffer = Some(buffer);
        self
    }

    /// The `project_id` verification expects by default (default
    /// `VERCEL_PROJECT_ID`).
    pub fn expected_project_id(mut self, expect: impl Into<Expect>) -> Self {
        self.expected_project = Some(expect.into());
        self
    }

    /// The `environment` verification expects by default (default
    /// `VERCEL_TARGET_ENV`, then `VERCEL_ENV`).
    pub fn expected_environment(mut self, expect: impl Into<Expect>) -> Self {
        self.expected_environment = Some(expect.into());
        self
    }

    /// Clock-skew allowance for time-based claims (default
    /// [`OidcClient::DEFAULT_LEEWAY`]).
    pub fn leeway(mut self, leeway: Duration) -> Self {
        self.leeway = Some(leeway);
        self
    }

    /// Where the search for `.vercel/project.json` starts (default: the
    /// current directory at the time of the refresh).
    pub fn project_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.project_dir = Some(dir.into());
        self
    }

    /// The per-user data directory that holds refreshed tokens under
    /// `com.vercel.token/` (default: the platform's, from the [`Env`]).
    pub fn data_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.data_dir = Some(dir.into());
        self
    }

    /// The Vercel CLI's configuration directory, holding `auth.json` (default:
    /// where the CLI keeps it).
    pub fn cli_config_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cli_config_dir = Some(dir.into());
        self
    }

    /// Builds the client.
    pub fn build(self) -> Result<OidcClient> {
        let env = self.env.unwrap_or_else(Env::from_env);
        let http = match self.http_client {
            Some(client) => client,
            None => vercel_core::http::build_client_with_tls(&self.tls.unwrap_or_default())?,
        };
        let api_url = parse_url(self.api_url.as_deref(), OidcClient::DEFAULT_API_URL, "API")?;
        let oidc_url = parse_url(
            self.oidc_url.as_deref(),
            OidcClient::DEFAULT_OIDC_URL,
            "OIDC",
        )?;
        let user_agent = vercel_core::http::user_agent("oidc", env!("CARGO_PKG_VERSION"));
        let user_agent = HeaderValue::try_from(user_agent)
            .map_err(|_| vercel_core::Error::config("invalid User-Agent"))?;
        let expected_project = self
            .expected_project
            .or_else(|| env.project_id().map(Expect::from));
        let expected_environment = self
            .expected_environment
            .or_else(|| env.target_env().map(Expect::from));
        let jwks = JwksCache::new(&oidc_url)?;
        Ok(OidcClient {
            inner: Arc::new(Inner {
                http,
                env,
                api_url,
                oidc_url,
                user_agent,
                retry: self.retry.unwrap_or_default(),
                timeout: self.timeout.unwrap_or(OidcClient::DEFAULT_TIMEOUT),
                project: self.project,
                team: self.team,
                expiration_buffer: self.expiration_buffer.unwrap_or_default(),
                expected_project,
                expected_environment,
                leeway: self.leeway.unwrap_or(OidcClient::DEFAULT_LEEWAY),
                project_dir: self.project_dir,
                data_dir: self.data_dir,
                cli_config_dir: self.cli_config_dir,
                refreshed: RefreshedToken::default(),
                exchanges: ExchangeCache::default(),
                jwks,
            }),
        })
    }
}

impl fmt::Debug for OidcClientBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcClientBuilder")
            .field("env", &self.env)
            .field("http_client", &self.http_client.is_some())
            .field("tls", &self.tls)
            .field("timeout", &self.timeout)
            .field("api_url", &self.api_url)
            .field("oidc_url", &self.oidc_url)
            .field("project", &self.project)
            .field("team", &self.team)
            .finish_non_exhaustive()
    }
}

/// Parses an endpoint, dropping a trailing slash so paths can be appended.
fn parse_url(url: Option<&str>, default: &str, what: &str) -> Result<Url> {
    let raw = url.unwrap_or(default);
    let mut url = Url::parse(raw).map_err(|_| {
        Error::Core(vercel_core::Error::config(format!(
            "invalid {what} URL: {raw}"
        )))
    })?;
    let path = url.path().trim_end_matches('/').to_owned();
    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// Appends path segments (percent-encoded) to an endpoint.
pub(crate) fn endpoint(base: &Url, segments: &[&str]) -> Url {
    let mut url = base.clone();
    if let Ok(mut path) = url.path_segments_mut() {
        path.pop_if_empty().extend(segments);
    }
    url
}
