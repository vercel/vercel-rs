//! Minting tokens with the Vercel CLI in local development (feature
//! `local-refresh`): find the linked project, reuse a cached token, otherwise
//! run `vercel project token` and cache what it prints.
//!
//! The CLI owns its login: where it keeps it, the OS keyring, refreshing an
//! expired one and signing requests with a bound key are all left to it.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use secrecy::zeroize::Zeroizing;

use super::Context;
use super::dirs::LocalEnv;
use super::jwt;
use crate::{Error, Result, Token};

/// The CLI retries failed API calls itself, for about 15 s.
const TIMEOUT: Duration = Duration::from_secs(30);
/// After a failed mint, a still-valid cached token is served this long
/// before minting again.
const RETRY_AFTER: Duration = Duration::from_secs(30);
/// Targets whose minted tokens are kept in memory.
const MAX_MINTED: usize = 16;
/// The longest CLI message kept in an error.
const MAX_MESSAGE: usize = 500;

const NO_CLI: &str = "the Vercel CLI (`vercel`) is not on PATH: install it (`npm i -g vercel`) and \
    run `vercel login`, or run `vercel env pull` to write VERCEL_OIDC_TOKEN";

// @lat: [[architecture#Crates#vercel-core#Context#Local Refresh]]
/// Mints OIDC tokens with the Vercel CLI in local development, for the
/// project linked with `vercel link` (or one named here or per lookup), and
/// caches them on disk.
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
/// let refresh = LocalRefresh::builder().project("my-project").team("my-team").build();
/// let ctx = Context::builder().local_refresh(refresh).build()?;
/// # drop(ctx); Ok(()) }
/// ```
pub struct LocalRefresh {
    cli: Option<PathBuf>,
    timeout: Duration,
    target: Target,
    project_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    flight: Flight,
}

impl fmt::Debug for LocalRefresh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalRefresh")
            .field("cli", &self.cli)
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
    minting: tokio::sync::Mutex<()>,
    /// Tokens minted here, newest first, at most one per target.
    minted: Mutex<Vec<Minted>>,
    /// Recent mint failures, repeated while they throttle minting: at most
    /// one for every target and one per target.
    failures: Mutex<Vec<Arc<Failure>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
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
    /// `None` when the CLI or its login failed, which affects every target.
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
    /// The CLI or its login: every target would fail too.
    Client,
    /// Only the project and team it was for.
    Target,
}

#[derive(Debug)]
struct Project {
    id: String,
    team: Option<String>,
    /// Exactly the linked project: its id is globally unique, so its token
    /// is cached on disk under the name other Vercel tools share.
    linked: bool,
}

impl LocalRefresh {
    /// Mints with the `vercel` found on the context's `PATH` for the linked
    /// project, caching tokens in the user data directory.
    pub fn new() -> Self {
        Self::builder().build()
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
        fresh: SystemTime,
    ) -> Result<Option<Token>> {
        let env = LocalEnv::new(context.env());
        let target = Target {
            project: project
                .map(str::to_owned)
                .or_else(|| self.target.project.clone()),
            team: team.map(str::to_owned).or_else(|| self.target.team.clone()),
        };
        self.resolve(context, &env, &target, fresh).await
    }

    /// An unexpired token for the target or linked project, or `None` when
    /// no project is known (so the caller reports the usual missing error).
    /// `fresh` is when a cached token is due for replacement.
    async fn resolve(
        &self,
        context: &Context,
        env: &LocalEnv,
        target: &Target,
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
            Some(path) => read_cached(path).await,
            None => None,
        };
        if let Some(cached) = &cached
            && valid_at(cached, fresh)
        {
            return Ok(Some(cached.clone()));
        }
        // Due for replacement but still valid: served while minting is
        // paused, or if minting fails. Explicit targets have only the copy
        // in memory.
        let now = SystemTime::now();
        let fallback = self
            .minted(&project, now)
            .or_else(|| cached.filter(|token| valid_at(token, now)));
        if let Some(fallback) = &fallback
            && self.failure(&project).is_some()
        {
            return Ok(Some(fallback.clone()));
        }
        match self.mint_shared(context, &project, fresh).await {
            Ok(token) => {
                if let Some(path) = cache {
                    save_cached(path, token.clone()).await;
                }
                Ok(Some(token))
            }
            // The mint took time: the fallback must still be valid.
            Err(err) => match fallback.filter(|token| valid_at(token, SystemTime::now())) {
                Some(fallback) => Ok(Some(fallback)),
                None => Err(err),
            },
        }
    }

    /// The recent failure that still throttles minting for `project`: one
    /// for the whole client, or one for this target.
    fn failure(&self, project: &Project) -> Option<Arc<Failure>> {
        let now = now_secs();
        lock(&self.flight.failures)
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
                "minting a token with the Vercel CLI failed moments ago: {}",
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
        // Expired failures and the one this replaces go; the client's and
        // at most `MAX_MINTED` targets' remain.
        let mut all = lock(&self.flight.failures);
        all.retain(|f| now < f.until && f.target != failure.target);
        all.truncate(MAX_MINTED);
        all.insert(0, failure);
    }

    /// A token this client minted for `project` that is valid after `at`.
    fn minted(&self, project: &Project, at: SystemTime) -> Option<Token> {
        lock(&self.flight.minted)
            .iter()
            .find(|minted| minted.project == project.id && minted.team == project.team)
            .filter(|minted| minted.expires_at > at)
            .map(|minted| minted.token.clone())
    }

    fn remember(&self, project: &Project, token: &Token, expires_at: SystemTime) {
        let mut all = lock(&self.flight.minted);
        all.retain(|m| m.project != project.id || m.team != project.team);
        all.truncate(MAX_MINTED - 1);
        all.insert(
            0,
            Minted {
                project: project.id.clone(),
                team: project.team.clone(),
                token: token.clone(),
                expires_at,
            },
        );
    }

    /// The project to mint for: explicit ids win over `.vercel/project.json`,
    /// which fills in whichever is missing; an explicit project alone is
    /// enough when nothing is linked.
    async fn project(&self, env: &LocalEnv, target: &Target) -> Option<Project> {
        let project = if let (Some(id), Some(team)) = (&target.project, &target.team) {
            Project {
                id: id.clone(),
                team: Some(team.clone()),
                linked: false,
            }
        } else {
            let start = self.project_dir.clone().or_else(|| env.cwd.clone());
            let linked = match start {
                Some(start) => find_project(&start).await,
                None => None,
            };
            let explicit = target.project.is_some() || target.team.is_some();
            Project {
                id: target
                    .project
                    .clone()
                    .or_else(|| linked.as_ref().map(|p| p.id.clone()))?,
                team: target.team.clone().or_else(|| linked.and_then(|p| p.team)),
                linked: !explicit,
            }
        };
        let safe = is_name(&project.id) && project.team.as_deref().is_none_or(is_name);
        safe.then_some(project)
    }

    /// Mints once for concurrent callers; a failure throttles minting before
    /// waiters are released, so they do not all retry at once, and later
    /// callers get the same failure until the throttle ends. A failure that
    /// concerns only its target throttles only that target.
    async fn mint_shared(
        &self,
        context: &Context,
        project: &Project,
        fresh: SystemTime,
    ) -> Result<Token> {
        let _minting = self.flight.minting.lock().await;
        // The caller minting before this one may have failed or minted.
        if let Some(err) = self.throttled_error(project) {
            return Err(err);
        }
        if let Some(token) = self.minted(project, fresh) {
            return Ok(token);
        }
        match self.mint(context, project).await {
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
        }
    }

    /// Runs `vercel project token` for `project` with the context's
    /// environment; a failure says whether it concerns only that target.
    async fn mint(
        &self,
        context: &Context,
        project: &Project,
    ) -> std::result::Result<Token, (Error, Scope)> {
        let env = context.env();
        let trusted_path = env
            .vars_os()
            .find(|&(name, _)| is_path_var(name))
            .and_then(|(_, path)| trusted_path(path));
        let Some(trusted_path) = trusted_path else {
            return Err((Error::missing_credentials(NO_CLI), Scope::Client));
        };
        let cli = match &self.cli {
            Some(cli) => cli.clone(),
            None => find_cli(&trusted_path)
                .await
                .ok_or_else(|| (Error::missing_credentials(NO_CLI), Scope::Client))?,
        };
        let mut command = tokio::process::Command::new(&cli);
        command.args(["project", "token", &project.id, "--format=json"]);
        if let Some(team) = &project.team {
            command.args(["--scope", team]);
        }
        // The CLI is usually a script that finds `node` through PATH (and,
        // through cmd.exe on Windows, the working directory first), so
        // neither may lead into an untrusted directory such as a cloned
        // repository. The project is always passed explicitly, so the CLI
        // has no use for the working directory.
        command
            .env_clear()
            .envs(env.vars_os().filter(|&(name, _)| !is_path_var(name)))
            .env("PATH", &trusted_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = trusted_dir(&LocalEnv::new(env)).await {
            command.current_dir(dir);
        }
        #[cfg(windows)]
        command
            .env("NoDefaultCurrentDirectoryInExePath", "1")
            .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let output = match tokio::time::timeout(self.timeout, command.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound && self.cli.is_none() => {
                return Err((Error::missing_credentials(NO_CLI), Scope::Client));
            }
            Ok(Err(err)) => {
                return Err((
                    Error::credentials_unavailable(format!(
                        "running {} failed: {err}",
                        cli.display()
                    )),
                    Scope::Client,
                ));
            }
            Err(_) => {
                return Err((
                    Error::credentials_unavailable(format!(
                        "`vercel project token` did not finish within {:?}",
                        self.timeout
                    )),
                    Scope::Client,
                ));
            }
        };
        let stdout = Zeroizing::new(output.stdout);
        if output.status.success() {
            return token_field(&stdout).ok_or_else(|| {
                (
                    Error::credentials_unavailable("`vercel project token` printed no token"),
                    Scope::Target,
                )
            });
        }
        Err(cli_failure(&stdout, &output.stderr))
    }
}

/// Configures [`LocalRefresh`]. Created by [`LocalRefresh::builder`].
#[must_use]
pub struct LocalRefreshBuilder {
    cli: Option<PathBuf>,
    timeout: Duration,
    target: Target,
    project_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
}

impl Default for LocalRefreshBuilder {
    fn default() -> Self {
        Self {
            cli: None,
            timeout: TIMEOUT,
            target: Target::default(),
            project_dir: None,
            data_dir: None,
        }
    }
}

impl fmt::Debug for LocalRefreshBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalRefreshBuilder")
            .field("cli", &self.cli)
            .field("project", &self.target.project)
            .field("team", &self.target.team)
            .finish_non_exhaustive()
    }
}

impl LocalRefreshBuilder {
    /// Runs this executable instead of the `vercel` found on the context's
    /// `PATH`. The context's `PATH` must still have an absolute entry, as
    /// the CLI finds `node` through it.
    pub fn cli(mut self, path: impl Into<PathBuf>) -> Self {
        self.cli = Some(path.into());
        self
    }

    /// How long `vercel project token` may run (default 30 s).
    ///
    /// On timeout only the CLI's own process is killed. On Windows, when the
    /// CLI is `vercel.cmd`, that is cmd.exe, and the `node` it started
    /// keeps running until it finishes.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Mints for this project (an id or slug) instead of the linked one;
    /// enough on its own when nothing is linked. Tokens minted for explicit
    /// projects or teams are kept in memory, not in the shared disk cache.
    /// A lookup can specify another one.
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

    /// Builds it.
    pub fn build(self) -> LocalRefresh {
        LocalRefresh {
            cli: self.cli,
            timeout: self.timeout,
            target: self.target,
            project_dir: self.project_dir,
            data_dir: self.data_dir,
            flight: Flight::default(),
        }
    }
}

/// `PATH`, which Windows spells in any case.
fn is_path_var(name: &str) -> bool {
    match cfg!(windows) {
        true => name.eq_ignore_ascii_case("PATH"),
        false => name == "PATH",
    }
}

/// A directory to run the CLI in that the user, not a repository, controls:
/// the home directory, else the token cache's.
async fn trusted_dir(env: &LocalEnv) -> Option<PathBuf> {
    for dir in [env.home(), env.data_dir()].into_iter().flatten() {
        if tokio::fs::metadata(&dir).await.is_ok_and(|m| m.is_dir()) {
            return Some(dir);
        }
    }
    None
}

/// `path` without its relative entries (including empty ones, which mean
/// the working directory): through them, the CLI or the `node` its script
/// runs could be whatever a cloned repository provides. `None` when nothing
/// is left: an empty PATH also means the working directory, and with none,
/// bash (macOS's `/bin/sh`) searches a default that ends in `.`.
fn trusted_path(path: &OsStr) -> Option<OsString> {
    std::env::join_paths(std::env::split_paths(path).filter(|dir| dir.is_absolute()))
        .ok()
        .filter(|path| !path.is_empty())
}

/// The first `vercel` on `path`.
async fn find_cli(path: &OsStr) -> Option<PathBuf> {
    for candidate in cli_candidates(path) {
        if is_executable(&candidate).await {
            return Some(candidate);
        }
    }
    None
}

fn cli_candidates(path: &OsStr) -> impl Iterator<Item = PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["vercel.exe", "vercel.cmd"]
    } else {
        &["vercel"]
    };
    std::env::split_paths(path).flat_map(move |dir| names.iter().map(move |name| dir.join(name)))
}

async fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = tokio::fs::metadata(path).await else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

/// The error for a failed `vercel project token`. The CLI reports some
/// failures as JSON (`message`, `reason`, `retryable`) and others as text
/// on stderr; text failures may be a network error, so they count as
/// unavailable rather than missing.
fn cli_failure(stdout: &[u8], stderr: &[u8]) -> (Error, Scope) {
    let report = [stderr, stdout].into_iter().find_map(json_report);
    let Some((report, message)) = report else {
        let text = String::from_utf8_lossy(stderr);
        let text = text.trim();
        let text = text.split_once("Error: ").map_or(text, |(_, error)| error);
        return (
            Error::credentials_unavailable(format!(
                "`vercel project token` failed: {}",
                truncate(text)
            )),
            Scope::Target,
        );
    };
    let login = report.get("reason").and_then(serde_json::Value::as_str) == Some("login_required");
    let message = match login {
        true => format!(
            "{}; run `vercel login`",
            truncate(&message).trim_end_matches('.')
        ),
        false => truncate(&message).to_owned(),
    };
    let message = format!("`vercel project token` failed: {message}");
    let retryable = report
        .get("retryable")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let scope = match login {
        true => Scope::Client,
        false => Scope::Target,
    };
    match retryable {
        true => (Error::credentials_unavailable(message), scope),
        false => (Error::missing_credentials(message), scope),
    }
}

/// The CLI's JSON report and its message: an object starting a line, after
/// whatever the CLI printed first (notices, hints).
fn json_report(output: &[u8]) -> Option<(serde_json::Value, String)> {
    let newlines = output.iter().enumerate().filter(|&(_, &b)| b == b'\n');
    std::iter::once(0)
        .chain(newlines.map(|(at, _)| at + 1))
        .filter_map(|at| output.get(at..))
        .filter(|line| line.starts_with(b"{"))
        .find_map(|rest| {
            let value: serde_json::Value = serde_json::Deserializer::from_slice(rest)
                .into_iter()
                .next()?
                .ok()?;
            let message = value.get("message")?.as_str()?.to_owned();
            Some((value, message))
        })
}

fn truncate(text: &str) -> &str {
    match text.char_indices().nth(MAX_MESSAGE) {
        Some((end, _)) => text.get(..end).unwrap_or(text),
        None => text,
    }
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

/// A project or team id or slug. It names the cache file and is passed to
/// the CLI, so it must not be able to leave its directory or be read as an
/// option (a cloned repository's project.json is not trusted).
fn is_name(id: &str) -> bool {
    id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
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
    fn rejects_names_that_could_escape_or_be_options() {
        assert!(is_name("prj_test_123"));
        assert!(is_name("my-shop.v2"));
        for id in [
            "",
            "../../x",
            "/etc/passwd",
            "a/b",
            "a\\b",
            "..",
            ".hidden",
            "-x",
            "--api=https://example.com",
            "a b",
        ] {
            assert!(!is_name(id), "{id}");
        }
    }

    #[test]
    fn trusted_paths_keep_only_absolute_entries() {
        let (abs, rel) = if cfg!(windows) {
            (r"C:\bin", "bin")
        } else {
            ("/bin", "bin")
        };
        let path = std::env::join_paths([rel, abs, "", "."]).unwrap();
        assert_eq!(trusted_path(&path).unwrap(), OsStr::new(abs));
        let relative_only = std::env::join_paths([rel, "", "."]).unwrap();
        assert_eq!(trusted_path(&relative_only), None);
        assert_eq!(trusted_path(OsStr::new("")), None);
    }

    #[test]
    fn cli_failures_are_classified() {
        let login = b"<notice />\n{\"status\":\"error\",\"reason\":\"login_required\",\
            \"message\":\"You're not logged in.\",\"retryable\":false}\n";
        let (err, scope) = cli_failure(b"", login);
        assert!(err.is_missing_credentials(), "{err}");
        assert!(err.to_string().contains("run `vercel login`"), "{err}");
        assert_eq!(scope, Scope::Client);

        let retryable = b"{\n  \"message\": \"try again\",\n  \"retryable\": true\n}\nmore\n";
        let (err, scope) = cli_failure(retryable, b"");
        assert!(!err.is_missing_credentials(), "{err}");
        assert_eq!(scope, Scope::Target);

        let (err, scope) = cli_failure(b"", b"\nError: There is no project for \"x\"\n");
        assert!(!err.is_missing_credentials(), "{err}");
        assert!(
            err.to_string()
                .ends_with("failed: There is no project for \"x\""),
            "{err}"
        );
        assert_eq!(scope, Scope::Target);

        let long = "x".repeat(MAX_MESSAGE * 2);
        let (err, _) = cli_failure(b"", long.as_bytes());
        assert!(err.to_string().len() < MAX_MESSAGE + 100);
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
