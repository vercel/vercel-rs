//! Minting tokens from the Vercel CLI login in local development (feature
//! `local-refresh`): find the linked project, reuse a cached token, otherwise
//! exchange the CLI's login for a new one and cache it.
//!
//! It never runs the `vercel` binary and never writes the CLI's own files.

use std::fmt;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use http::StatusCode;
use secrecy::zeroize::Zeroizing;
use tokio::sync::Notify;

use super::Context;
use super::dirs::LocalEnv;
use super::jwt;
use crate::retry::{self, RetryDecision};
use crate::{ApiError, Error, Result, RetryPolicy, Token};

/// The Vercel API, where tokens are minted.
const DEFAULT_API_URL: &str = "https://api.vercel.com";
const TIMEOUT: Duration = Duration::from_secs(10);
/// After a failed mint, a still-valid cached token is served this long
/// before minting again.
const RETRY_AFTER: Duration = Duration::from_secs(30);
/// Mint responses are tiny; anything bigger is not one.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// Targets whose minted tokens are kept in memory.
const MAX_MINTED: usize = 16;

// @lat: [[architecture#Crates#vercel-core#Context#Local Refresh]]
/// Mints OIDC tokens from the Vercel CLI login in local development, for the
/// project linked with `vercel link` (or one named here or per lookup), and
/// caches them on disk. Minting uses the context's connection pool.
///
/// Every context has one (feature `local-refresh`) unless built
/// [`without_local_refresh`](super::ContextBuilder::without_local_refresh);
/// [`ContextBuilder::local_refresh`](super::ContextBuilder::local_refresh)
/// configures it. It does nothing when `VERCEL` is set.
///
/// ```no_run
/// # fn run() -> vercel_core::Result<()> {
/// use vercel_core::Context;
/// use vercel_core::context::LocalRefresh;
///
/// let refresh = LocalRefresh::builder().project("my-project").team("my-team").build()?;
/// let ctx = Context::builder().local_refresh(refresh).build()?;
/// # drop(ctx); Ok(()) }
/// ```
pub struct LocalRefresh {
    /// `None`: [`DEFAULT_API_URL`].
    api_url: Option<reqwest::Url>,
    retry: RetryPolicy,
    target: Target,
    project_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    cli_config_dir: Option<PathBuf>,
    flight: Flight,
}

impl fmt::Debug for LocalRefresh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalRefresh")
            .field("api_url", &self.api_url.as_ref().map(reqwest::Url::as_str))
            .field("project", &self.target.project)
            .field("team", &self.target.team)
            .finish_non_exhaustive()
    }
}

impl Default for LocalRefresh {
    fn default() -> Self {
        Self::new()
    }
}

/// Which project to mint for, beyond (or instead of) the linked one.
#[derive(Clone, Debug, Default)]
struct Target {
    project: Option<String>,
    team: Option<String>,
}

/// One mint at a time: concurrent callers wait for it and share its token.
#[derive(Default)]
struct Flight {
    busy: AtomicBool,
    done: Notify,
    /// Tokens minted here, newest first, at most one per target.
    minted: ArcSwap<Vec<Arc<Minted>>>,
    /// Recent mint failures, repeated while they throttle minting: at most
    /// one for every target and one per target.
    failures: ArcSwap<Vec<Arc<Failure>>>,
}

/// A token minted for one project of one team: slugs are unique only within
/// a team, so the team is part of the key.
struct Minted {
    project: String,
    team: Option<String>,
    token: Token,
    expires_at: SystemTime,
}

/// A failed mint, as far as it can be repeated to later callers.
struct Failure {
    /// The project and team it was for, when only that target is affected;
    /// `None` when the login or the API failed, which affects every target.
    target: Option<(String, Option<String>)>,
    /// Seconds since the epoch until which it throttles minting.
    until: u64,
    missing: bool,
    message: String,
}

impl Failure {
    fn applies_to(&self, project: &Project, now: u64) -> bool {
        now < self.until
            && self
                .target
                .as_ref()
                .is_none_or(|(id, team)| *id == project.id && *team == project.team)
    }
}

/// What a failed mint says something about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    /// The login, the API or the network: every target would fail too.
    Client,
    /// Only the project and team it was for (a 403, or another rejection of
    /// that request).
    Target,
}

/// Releases the flight when the minting caller finishes or is dropped.
struct Release<'a>(&'a Flight);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::Release);
        self.0.done.notify_waiters();
    }
}

#[derive(Debug)]
struct Project {
    id: String,
    team: Option<String>,
    /// Exactly the linked project: its id is globally unique, so its token
    /// is cached on disk under the name other Vercel tools share.
    linked: bool,
}

/// The Vercel CLI's login, as far as it can be used here.
enum Login {
    Token(Token),
    /// An OAuth login whose access token has expired.
    Expired,
    /// The CLI keeps credentials in the OS keyring, which is not read.
    Keyring,
    None,
}

impl LocalRefresh {
    /// Mints from `https://api.vercel.com` for the linked project, caching
    /// tokens in the user data directory.
    pub fn new() -> Self {
        Self::builder().build_default()
    }

    /// Configures local refresh.
    pub fn builder() -> LocalRefreshBuilder {
        LocalRefreshBuilder::default()
    }

    /// What the context's lookup asks for: `project` and `team` override
    /// the builder's.
    pub(super) async fn token(
        &self,
        context: &Context,
        project: Option<&str>,
        team: Option<&str>,
        need: SystemTime,
        fresh: SystemTime,
    ) -> Result<Option<Token>> {
        let env = LocalEnv::new(context.env());
        let target = Target {
            project: project
                .map(str::to_owned)
                .or_else(|| self.target.project.clone()),
            team: team.map(str::to_owned).or_else(|| self.target.team.clone()),
        };
        self.resolve(context, &env, &target, need, fresh).await
    }

    /// A token for the target or linked project that is valid at `need`, or
    /// `None` when no project is known (so the caller reports the usual
    /// missing error). `fresh` is when a cached token is due for replacement.
    async fn resolve(
        &self,
        context: &Context,
        env: &LocalEnv,
        target: &Target,
        need: SystemTime,
        fresh: SystemTime,
    ) -> Result<Option<Token>> {
        // Deployments have no linked project and no CLI login.
        if env.on_vercel {
            return Ok(None);
        }
        let Some(project) = self.project(env, target).await else {
            return Ok(None);
        };
        let valid_at = |token: &Token, at: SystemTime| jwt::valid_at(token, at).unwrap_or(false);
        if let Some(token) = self.minted(&project, fresh) {
            return Ok(Some(token));
        }
        // Explicit targets are kept in memory only: a slug names a project
        // only within its team.
        let cache = match project.linked {
            true => self.data_dir.clone().or_else(|| env.data_dir()),
            false => None,
        }
        .map(|dir| {
            dir.join("com.vercel.token")
                .join(format!("{}.json", project.id))
        });
        let cached = match &cache {
            Some(path) => read_cached(path)
                .await
                .filter(|token| valid_at(token, need)),
            None => None,
        };
        if let Some(cached) = &cached
            && (valid_at(cached, fresh) || self.failure(&project).is_some())
        {
            return Ok(Some(cached.clone()));
        }
        let login = match self.cli_login(env).await {
            Login::Token(token) => token,
            other => {
                return match cached {
                    Some(cached) => Ok(Some(cached)),
                    None => Err(other.error(&project.id)),
                };
            }
        };
        match self
            .mint_shared(context, &login, &project, need, fresh)
            .await
        {
            Ok(token) => {
                if let Some(path) = cache {
                    save_cached(path, token.clone()).await;
                }
                Ok(Some(token))
            }
            // The mint took time: the fallback must still be valid.
            Err(err) => match cached.filter(|token| valid_at(token, need)) {
                Some(cached) => Ok(Some(cached)),
                None => Err(err),
            },
        }
    }

    /// The recent failure that still throttles minting for `project`: one
    /// for the whole client, or one for this target.
    fn failure(&self, project: &Project) -> Option<Arc<Failure>> {
        let now = now_secs();
        self.flight
            .failures
            .load()
            .iter()
            .find(|failure| failure.applies_to(project, now))
            .cloned()
    }

    /// While a recent failure throttles minting for `project`, that failure
    /// again.
    fn throttled_error(&self, project: &Project) -> Option<Error> {
        let failure = self.failure(project)?;
        Some(match failure.missing {
            true => Error::missing_credentials(failure.message.clone()),
            false => Error::credentials_unavailable(format!(
                "minting a token from the Vercel CLI login failed moments ago: {}",
                failure.message
            )),
        })
    }

    /// Throttles minting after a failure: for every target, or only for
    /// `project`'s.
    fn record_failure(&self, project: &Project, err: &Error, scope: Scope) {
        let now = now_secs();
        let failure = Arc::new(Failure {
            target: match scope {
                Scope::Client => None,
                Scope::Target => Some((project.id.clone(), project.team.clone())),
            },
            until: now + RETRY_AFTER.as_secs(),
            missing: err.is_missing_credentials(),
            message: match err {
                Error::MissingCredentials(message) => message.to_string(),
                Error::CredentialsUnavailable(source) => source.to_string(),
                other => other.to_string(),
            },
        });
        self.flight.failures.rcu(|all| {
            // Expired failures and the one this replaces go; the client's
            // and at most `MAX_MINTED` targets' remain.
            let others = all
                .iter()
                .filter(|f| now < f.until && f.target != failure.target)
                .take(MAX_MINTED)
                .cloned();
            std::iter::once(failure.clone())
                .chain(others)
                .collect::<Vec<_>>()
        });
    }

    /// A token this client minted for `project` that is valid after `at`.
    fn minted(&self, project: &Project, at: SystemTime) -> Option<Token> {
        self.flight
            .minted
            .load()
            .iter()
            .find(|minted| minted.project == project.id && minted.team == project.team)
            .filter(|minted| minted.expires_at > at)
            .map(|minted| minted.token.clone())
    }

    fn remember(&self, project: &Project, token: &Token, expires_at: SystemTime) {
        let minted = Arc::new(Minted {
            project: project.id.clone(),
            team: project.team.clone(),
            token: token.clone(),
            expires_at,
        });
        self.flight.minted.rcu(|all| {
            let others = all
                .iter()
                .filter(|m| m.project != minted.project || m.team != minted.team)
                .take(MAX_MINTED - 1)
                .cloned();
            std::iter::once(minted.clone())
                .chain(others)
                .collect::<Vec<_>>()
        });
    }

    /// The project to mint for: explicit ids win over `.vercel/project.json`,
    /// which fills in whichever is missing; an explicit project alone is
    /// enough when nothing is linked.
    async fn project(&self, env: &LocalEnv, target: &Target) -> Option<Project> {
        if let (Some(id), Some(team)) = (&target.project, &target.team) {
            return Some(Project {
                id: id.clone(),
                team: Some(team.clone()),
                linked: false,
            })
            .filter(|p| is_name(&p.id));
        }
        let start = self.project_dir.clone().or_else(|| env.cwd.clone());
        let linked = match start {
            Some(start) => find_project(&start).await,
            None => None,
        };
        let explicit = target.project.is_some() || target.team.is_some();
        let id = target
            .project
            .clone()
            .or_else(|| linked.as_ref().map(|p| p.id.clone()))?;
        let team = target.team.clone().or_else(|| linked.and_then(|p| p.team));
        is_name(&id).then_some(Project {
            id,
            team,
            linked: !explicit,
        })
    }

    /// Reads the CLI's login from its configuration directory.
    async fn cli_login(&self, env: &LocalEnv) -> Login {
        let Some(dir) = self.cli_config_dir(env).await else {
            return Login::None;
        };
        let auth = read_json(&dir.join("auth.json")).await;
        let usable = |auth: &serde_json::Value| {
            ["token", "refreshToken"].iter().any(|key| {
                auth.get(key)
                    .and_then(|v| v.as_str())
                    .is_some_and(|v| !v.is_empty())
            })
        };
        let storage = match &env.token_storage {
            Some(storage) => Some(storage.clone()),
            None => read_json(&dir.join("config.json"))
                .await
                .and_then(|config| config.get("credStorage")?.as_str().map(str::to_owned)),
        };
        match storage.as_deref() {
            Some("keyring") => return Login::Keyring,
            Some("auto") if !auth.as_ref().is_some_and(usable) => return Login::Keyring,
            _ => {}
        }
        let Some(auth) = auth else {
            return Login::None;
        };
        let token = auth
            .get("token")
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty());
        // Without `expiresAt` (a `--token` login) the token does not expire.
        let expired = auth
            .get("expiresAt")
            .and_then(serde_json::Value::as_f64)
            .is_some_and(|at| at < now_secs() as f64);
        match token {
            Some(token) if !expired => Login::Token(Token::from(token)),
            Some(_) => Login::Expired,
            None if usable(&auth) => Login::Expired,
            None => Login::None,
        }
    }

    /// The CLI's configuration directory: the override, else the first
    /// existing candidate, else the first candidate.
    async fn cli_config_dir(&self, env: &LocalEnv) -> Option<PathBuf> {
        if let Some(dir) = &self.cli_config_dir {
            return Some(dir.clone());
        }
        let candidates = env.cli_config_candidates();
        for dir in &candidates {
            if tokio::fs::metadata(dir).await.is_ok_and(|m| m.is_dir()) {
                return Some(dir.clone());
            }
        }
        candidates.into_iter().next()
    }

    /// Mints once for concurrent callers; a failure throttles minting before
    /// waiters are released, so they do not all retry at once, and later
    /// callers get the same failure until the throttle ends. A failure that
    /// concerns only its target throttles only that target.
    async fn mint_shared(
        &self,
        context: &Context,
        login: &Token,
        project: &Project,
        need: SystemTime,
        fresh: SystemTime,
    ) -> Result<Token> {
        let flight = &self.flight;
        loop {
            if let Some(err) = self.throttled_error(project) {
                return Err(err);
            }
            let mut done = pin!(flight.done.notified());
            done.as_mut().enable();
            if flight
                .busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let _release = Release(flight);
                // Another caller may have minted since this one last looked.
                if let Some(token) = self.minted(project, fresh) {
                    return Ok(token);
                }
                return match self.mint(context, login, project).await {
                    Ok(token) => {
                        if let Ok(Some(expires_at)) = jwt::expires_at(&token) {
                            self.remember(project, &token, expires_at);
                        }
                        Ok(token)
                    }
                    Err((err, scope)) => {
                        self.record_failure(project, &err, scope);
                        Err(err)
                    }
                };
            }
            done.await;
            if let Some(token) = self.minted(project, need) {
                return Ok(token);
            }
        }
    }

    /// Mints a token for `project`; a failure says whether it concerns only
    /// that target.
    async fn mint(
        &self,
        context: &Context,
        login: &Token,
        project: &Project,
    ) -> std::result::Result<Token, (Error, Scope)> {
        let http = context.http_client().map_err(|err| (err, Scope::Client))?;
        let mut url = match &self.api_url {
            Some(url) => url.clone(),
            None => reqwest::Url::parse(DEFAULT_API_URL).map_err(|_| {
                (
                    Error::credentials_unavailable("invalid API URL"),
                    Scope::Client,
                )
            })?,
        };
        url.path_segments_mut()
            .map_err(|_| {
                (
                    Error::credentials_unavailable("invalid API URL"),
                    Scope::Client,
                )
            })?
            .pop_if_empty()
            .extend(["v1", "projects", &project.id, "token"]);
        url.query_pairs_mut()
            .append_pair("source", "vercel-oidc-refresh");
        if let Some(team) = &project.team {
            url.query_pairs_mut().append_pair("teamId", team);
        }
        self.retry
            .run(
                |_attempt| {
                    let request = http
                        .post(url.clone())
                        .bearer_auth(login.expose())
                        .timeout(TIMEOUT);
                    let project = project.id.clone();
                    async move { mint_once(request, &project).await }
                },
                Attempt::decision,
            )
            .await
            .map_err(Attempt::into_error)
    }
}

/// Configures [`LocalRefresh`]. Created by [`LocalRefresh::builder`].
#[derive(Default)]
#[must_use]
pub struct LocalRefreshBuilder {
    api_url: Option<String>,
    retry: Option<RetryPolicy>,
    target: Target,
    project_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    cli_config_dir: Option<PathBuf>,
}

impl fmt::Debug for LocalRefreshBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalRefreshBuilder")
            .field("api_url", &self.api_url)
            .field("project", &self.target.project)
            .field("team", &self.target.team)
            .finish_non_exhaustive()
    }
}

impl LocalRefreshBuilder {
    /// The Vercel API to mint tokens from (default `https://api.vercel.com`).
    pub fn api_url(mut self, url: impl Into<String>) -> Self {
        self.api_url = Some(url.into());
        self
    }

    /// Retries for minting (default: vercel-core's default policy):
    /// transport errors, 429 and 5xx.
    pub fn retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = Some(retry);
        self
    }

    /// Mints for this project (an id or slug) instead of the linked one;
    /// enough on its own when nothing is linked. Tokens minted for explicit
    /// projects or teams are kept in memory, not in the shared disk cache.
    /// A lookup can name another one.
    pub fn project(mut self, project: impl Into<String>) -> Self {
        self.target.project = Some(project.into());
        self
    }

    /// Mints for a project of this team (an id or slug) instead of the
    /// linked one's.
    pub fn team(mut self, team: impl Into<String>) -> Self {
        self.target.team = Some(team.into());
        self
    }

    /// Looks for `.vercel/project.json` from this directory upwards,
    /// instead of the context's working directory.
    pub fn project_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.project_dir = Some(dir.into());
        self
    }

    /// Keeps the token cache (`com.vercel.token/`) under this directory
    /// instead of the user data directory.
    pub fn data_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.data_dir = Some(dir.into());
        self
    }

    /// Reads the Vercel CLI's login (`auth.json`, `config.json`) from this
    /// directory instead of the CLI's own.
    pub fn cli_config_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cli_config_dir = Some(dir.into());
        self
    }

    /// Builds it; fails only on an invalid [`api_url`](Self::api_url).
    pub fn build(self) -> Result<LocalRefresh> {
        let api_url = self
            .api_url
            .as_deref()
            .map(|url| {
                reqwest::Url::parse(url)
                    .map_err(|_| Error::config(format!("invalid Vercel API URL: {url}")))
            })
            .transpose()?;
        Ok(LocalRefresh {
            api_url,
            ..self.build_default()
        })
    }

    fn build_default(self) -> LocalRefresh {
        LocalRefresh {
            api_url: None,
            retry: self.retry.unwrap_or_default(),
            target: self.target,
            project_dir: self.project_dir,
            data_dir: self.data_dir,
            cli_config_dir: self.cli_config_dir,
            flight: Flight::default(),
        }
    }
}

impl Login {
    fn error(self, project: &str) -> Error {
        Error::missing_credentials(match self {
            Self::Expired => "the Vercel CLI login has expired; run `vercel login`".to_owned(),
            Self::Keyring => format!(
                "the Vercel CLI keeps its login in the OS keyring, which is not read; set \
                 VERCEL_OIDC_TOKEN=$(vercel project token {project}), or run `vercel env pull`"
            ),
            Self::Token(_) | Self::None => "no Vercel CLI login found; run `vercel login`, or \
                 `vercel env pull` to write VERCEL_OIDC_TOKEN"
                .to_owned(),
        })
    }
}

/// A failed mint attempt and whether to retry it: transport failures, 429
/// and 5xx retry; a rejected login and other responses do not.
enum Attempt {
    Retry(Error),
    RetryAfter(Error, Duration),
    Stop(Error),
    /// Stop: the request for this target was refused, other targets may
    /// still mint.
    StopTarget(Error),
}

impl Attempt {
    fn decision(&self) -> RetryDecision {
        match self {
            Self::Retry(_) => RetryDecision::Retry,
            Self::RetryAfter(_, delay) => RetryDecision::RetryAfter(*delay),
            Self::Stop(_) | Self::StopTarget(_) => RetryDecision::Stop,
        }
    }

    fn into_error(self) -> (Error, Scope) {
        match self {
            Self::Retry(err) | Self::RetryAfter(err, _) | Self::Stop(err) => (err, Scope::Client),
            Self::StopTarget(err) => (err, Scope::Target),
        }
    }
}

async fn mint_once(
    request: reqwest::RequestBuilder,
    project: &str,
) -> std::result::Result<Token, Attempt> {
    let transport = |err: reqwest::Error| {
        let transient = retry::is_transient(&err);
        let err = Error::Http(err);
        if transient {
            Attempt::Retry(err)
        } else {
            Attempt::Stop(err)
        }
    };
    let response = request.send().await.map_err(transport)?;
    let status = response.status();
    // Retrying cannot fix either: the login is rejected, or it cannot read
    // this project.
    if status == StatusCode::UNAUTHORIZED {
        return Err(Attempt::Stop(Error::missing_credentials(
            "the Vercel API rejected the CLI login (401); run `vercel login`",
        )));
    }
    if status == StatusCode::FORBIDDEN {
        return Err(Attempt::StopTarget(Error::missing_credentials(format!(
            "the Vercel CLI login cannot mint a token for project `{project}` (403); check \
             the project and team, or run `vercel login` with an account that has access"
        ))));
    }
    let headers = response.headers().clone();
    let body = read_capped(response).await.map_err(|err| match err {
        Error::Http(err) => transport(err),
        other => Attempt::Stop(other),
    })?;
    if status.is_success() {
        return token_field(&body).ok_or_else(|| {
            Attempt::Stop(Error::credentials_unavailable("the response has no token"))
        });
    }
    let err: Error = ApiError::from_parts(status, &headers, &body).into();
    Err(match status {
        StatusCode::TOO_MANY_REQUESTS => match retry::retry_after(&headers) {
            Some(delay) => Attempt::RetryAfter(err, delay),
            None => Attempt::Retry(err),
        },
        status if status.is_server_error() => Attempt::Retry(err),
        // Another refusal (a project that does not exist, a bad team):
        // about this request, not the login.
        status if status.is_client_error() => Attempt::StopTarget(err),
        _ => Attempt::Stop(err),
    })
}

/// The body, wiped when dropped; at most `MAX_RESPONSE_BYTES`.
async fn read_capped(mut response: reqwest::Response) -> Result<Zeroizing<Vec<u8>>> {
    let mut body = Zeroizing::new(Vec::new());
    while let Some(chunk) = response.chunk().await.map_err(Error::Http)? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(Error::credentials_unavailable("the response is too large"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Walks up from `start` to the nearest `.vercel/project.json`.
async fn find_project(start: &Path) -> Option<Project> {
    for dir in start.ancestors() {
        let file = dir.join(".vercel").join("project.json");
        if let Some(value) = read_json(&file).await {
            let id = value.get("projectId")?.as_str()?.to_owned();
            let team = value
                .get("orgId")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            return Some(Project {
                id,
                team,
                linked: true,
            });
        }
    }
    None
}

/// A project id or slug names the cache file, so it must not be able to
/// leave its directory (a cloned repository's project.json is not trusted).
fn is_name(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// A JSON file, wiped after parsing; `None` if missing or not JSON.
async fn read_json(path: &Path) -> Option<serde_json::Value> {
    let bytes = Zeroizing::new(tokio::fs::read(path).await.ok()?);
    serde_json::from_slice(&bytes).ok()
}

async fn read_cached(path: &Path) -> Option<Token> {
    // Files written here hold `{"token": "..."}`; a bare token is accepted too.
    let bytes = Zeroizing::new(tokio::fs::read(path).await.ok()?);
    let text = std::str::from_utf8(&bytes).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    token_field(text.as_bytes()).or_else(|| Some(Token::from(text)))
}

/// Reads `{"token": "..."}` without leaving unwiped copies.
fn token_field(json: &[u8]) -> Option<Token> {
    let mut value: serde_json::Value = serde_json::from_slice(json).ok()?;
    match value.get_mut("token")?.take() {
        serde_json::Value::String(token) if !token.is_empty() => Some(Token::from(token)),
        _ => None,
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Caches a minted token off the async runtime; failures only skip caching.
async fn save_cached(path: PathBuf, token: Token) {
    let _ = tokio::task::spawn_blocking(move || save_cached_blocking(&path, &token)).await;
}

/// Writes a new owner-only (`0600`) file and renames it into place, so no
/// other user can open it in between and readers never see a partial file.
/// New directories are `0700`.
fn save_cached_blocking(path: &Path, token: &Token) {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return;
    };
    if create_private_dir(dir).is_err() {
        return;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    let mut temp_name = name.to_os_string();
    temp_name.push(format!(".{}.{nanos}.tmp", std::process::id()));
    let temp = dir.join(temp_name);
    let body = Zeroizing::new(serde_json::json!({ "token": token.expose() }).to_string());
    let written = write_private(&temp, body.as_bytes()).and_then(|()| std::fs::rename(&temp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    // @lat: [[tests#vercel-core#Local Refresh#Cached tokens are private from creation]]
    #[tokio::test]
    async fn cached_tokens_are_private_from_creation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("com.vercel.token").join("prj_1.json");
        save_cached(path.clone(), Token::from("first")).await;
        save_cached(path.clone(), Token::from("second")).await;
        assert_eq!(read_cached(&path).await.unwrap().expose(), "second");
        let leftovers = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(leftovers, 1, "no temporary files remain");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let dir_mode = std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(dir_mode & 0o777, 0o700);
        }
    }

    #[test]
    fn rejects_names_that_could_leave_the_cache_directory() {
        assert!(is_name("prj_test_123"));
        assert!(is_name("my-shop.v2"));
        for id in ["", "../../x", "/etc/passwd", "a/b", "a\\b", "..", ".hidden"] {
            assert!(!is_name(id), "{id}");
        }
    }

    #[tokio::test]
    async fn finds_the_linked_project_upwards() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let nested = root.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(root.join(".vercel")).unwrap();
        std::fs::write(
            root.join(".vercel").join("project.json"),
            r#"{"projectId":"prj_1","orgId":"team_1"}"#,
        )
        .unwrap();
        let project = find_project(&nested).await.unwrap();
        assert_eq!(project.id, "prj_1");
        assert_eq!(project.team.as_deref(), Some("team_1"));
    }

    #[test]
    fn reads_the_token_field() {
        assert_eq!(token_field(br#"{"token":"abc"}"#).unwrap().expose(), "abc");
        assert!(token_field(br#"{"token":""}"#).is_none());
        assert!(token_field(b"nope").is_none());
    }
}
