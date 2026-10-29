//! Refreshing the token in local development, for a project linked with
//! `vercel link`, with the Vercel CLI's login.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use secrecy::zeroize::Zeroizing;
use serde::Deserialize;
use vercel_context::Env;
use vercel_core::Token;

use crate::client::{OidcClient, endpoint};
use crate::{Error, Result, http_util, jwt};

const NOT_LINKED: &str =
    "Unable to find the project root directory. Have you linked your project with `vercel link`?";
const NO_PROJECT_JSON: &str =
    ".vercel/project.json not found. Have you linked your project with `vercel link`?";
const NO_PROJECT: &str = "No project specified. Try re-linking your project with `vercel link`.";
const NOT_LOGGED_IN: &str =
    "No authentication found. Please log in with the Vercel CLI (`vercel login`).";
const LOGIN_EXPIRED: &str = "The Vercel CLI login has expired. Run `vercel login` to refresh it.";

/// The token refreshed by an earlier call, reused while it is valid.
#[derive(Default)]
pub(crate) struct RefreshedToken(ArcSwapOption<(Token, u64)>);

impl RefreshedToken {
    /// The refreshed token, unless it has expired.
    pub(crate) fn get(&self) -> Option<Token> {
        let cached = self.0.load_full()?;
        let (token, exp) = &*cached;
        (!jwt::expired_at(*exp, Duration::ZERO)).then(|| token.clone())
    }

    fn set(&self, token: Token, exp: u64) {
        self.0.store(Some(Arc::new((token, exp))));
    }
}

// @lat: [[oidc#Development Refresh]]
/// Returns a token for the linked project: the one stored by an earlier
/// refresh while it is valid, else a fresh one from the API.
pub(crate) async fn refresh(
    client: &OidcClient,
    project: Option<String>,
    team: Option<String>,
    buffer: Duration,
) -> Result<Token> {
    let inner = &client.inner;
    let (project, team) = resolve_project(inner.project_dir.as_deref(), project, team).await?;

    let data_dir = match &inner.data_dir {
        Some(dir) => dir.clone(),
        None => user_data_dir(&inner.env).ok_or_else(|| {
            Error::refresh("Unable to find the user data directory. Set XDG_DATA_HOME.")
        })?,
    };
    let path = data_dir
        .join("com.vercel.token")
        .join(format!("{project}.json"));

    let token = match load_token(&path).await? {
        Some(token) if !jwt::is_expired(token.expose(), buffer)? => token,
        _ => {
            let config_dir = match &inner.cli_config_dir {
                Some(dir) => dir.clone(),
                None => cli_config_dir(&inner.env).ok_or_else(|| {
                    Error::refresh("Unable to find the Vercel CLI configuration.")
                })?,
            };
            let auth = cli_token(&inner.env, &config_dir, buffer).await?;
            let token = fetch(client, &auth, &project, team.as_deref()).await?;
            save_token(&path, &token).await?;
            token
        }
    };
    let claims = jwt::decode_unverified(token.expose());
    if let Ok(claims) = claims {
        inner.refreshed.set(token.clone(), claims.exp);
    }
    Ok(token)
}

/// Explicit values win; `.vercel/project.json` fills what is missing.
async fn resolve_project(
    start: Option<&Path>,
    project: Option<String>,
    team: Option<String>,
) -> Result<(String, Option<String>)> {
    if let (Some(project), Some(team)) = (&project, &team) {
        return Ok((project.clone(), Some(team.clone())));
    }
    let linked = match find_project_info(start).await {
        Ok(linked) => Some(linked),
        // An explicit project is enough on its own.
        Err(_) if project.is_some() => None,
        Err(err) => return Err(err),
    };
    let (linked_project, linked_team) = linked.unwrap_or_default();
    let project = project
        .or(linked_project)
        .filter(|project| !project.is_empty())
        .ok_or_else(|| Error::refresh(NO_PROJECT))?;
    Ok((project, team.or(linked_team)))
}

#[derive(Deserialize)]
struct ProjectJson {
    #[serde(rename = "projectId")]
    project_id: Option<serde_json::Value>,
    #[serde(rename = "orgId")]
    org_id: Option<serde_json::Value>,
}

/// Walks up from `start` (or the current directory) to the first directory
/// holding `.vercel`, and reads its `project.json`.
async fn find_project_info(start: Option<&Path>) -> Result<(Option<String>, Option<String>)> {
    let start = match start {
        Some(start) => start.to_owned(),
        None => std::env::current_dir()
            .map_err(|_| Error::refresh("Token refresh needs a current directory."))?,
    };
    let mut root = None;
    for dir in start.ancestors() {
        if tokio::fs::try_exists(dir.join(".vercel"))
            .await
            .unwrap_or(false)
        {
            root = Some(dir.to_owned());
            break;
        }
    }
    let root = root.ok_or_else(|| Error::refresh(NOT_LINKED))?;
    let path = root.join(".vercel").join("project.json");
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::refresh(NO_PROJECT_JSON));
        }
        Err(err) => {
            return Err(Error::refresh(format!(
                "cannot read {}: {err}",
                path.display()
            )));
        }
    };
    let json: ProjectJson = serde_json::from_slice(&bytes)
        .map_err(|err| Error::refresh(format!("{} is malformed: {err}", path.display())))?;
    let text = |value: Option<serde_json::Value>| match value {
        Some(serde_json::Value::String(text)) => Some(text),
        _ => None,
    };
    let (project, team) = (text(json.project_id), text(json.org_id));
    if project.is_none() && team.is_none() {
        return Err(Error::refresh(
            "Expected a string-valued projectId in .vercel/project.json. Try re-linking with `vercel link`.",
        ));
    }
    Ok((project, team))
}

#[derive(Deserialize)]
struct TokenJson {
    token: Option<serde_json::Value>,
}

/// The token stored by an earlier refresh, if any.
async fn load_token(path: &Path) -> Result<Option<Token>> {
    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => Zeroizing::new(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(Error::refresh(format!(
                "cannot read {}: {err}",
                path.display()
            )));
        }
    };
    parse_token(&bytes)
        .map(Some)
        .ok_or_else(|| Error::refresh(format!("{} is malformed", path.display())))
}

/// `{"token": "<jwt>"}`, as the token store and the API use.
fn parse_token(bytes: &[u8]) -> Option<Token> {
    match serde_json::from_slice::<TokenJson>(bytes).ok()?.token? {
        serde_json::Value::String(token) => Some(Token::from(token)),
        _ => None,
    }
}

/// Stores the token for later processes, readable by the owner only. Written
/// to a temporary file first, then renamed, so readers never see a partial
/// file.
async fn save_token(path: &Path, token: &Token) -> Result<()> {
    let fail = |err: std::io::Error| Error::refresh(format!("cannot store the token: {err}"));
    let dir = path.parent().unwrap_or(Path::new("."));
    create_private_dir(dir).await.map_err(fail)?;
    let json = Zeroizing::new(
        serde_json::to_vec(&serde_json::json!({ "token": token.expose() }))
            .map_err(|err| Error::Core(vercel_core::Error::Decode(err)))?,
    );
    let temp = dir.join(format!(
        ".{}.{:016x}.tmp",
        file_name(path),
        fastrand::u64(..)
    ));
    let written = write_private(&temp, &json).await;
    let result = match written {
        Ok(()) => tokio::fs::rename(&temp, path).await,
        Err(err) => Err(err),
    };
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    result.map_err(fail)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

async fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir).await
}

async fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path).await?;
    file.write_all(contents).await?;
    file.sync_all().await
}

/// `POST /v1/projects/{project}/token`: a fresh token for the project.
async fn fetch(
    client: &OidcClient,
    auth: &Token,
    project: &str,
    team: Option<&str>,
) -> Result<Token> {
    let inner = &client.inner;
    let mut url = endpoint(&inner.api_url, &["v1", "projects", project, "token"]);
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("source", "vercel-oidc-refresh");
        if let Some(team) = team.filter(|team| !team.is_empty()) {
            query.append_pair("teamId", team);
        }
    }
    let response = http_util::send(&inner.retry, || {
        inner
            .http
            .post(url.clone())
            .timeout(inner.timeout)
            .bearer_auth(auth.expose())
            .header(http::header::USER_AGENT, inner.user_agent.clone())
    })
    .await?;
    let status = response.status();
    let body = http_util::read_capped(response).await?;
    if !status.is_success() {
        return Err(Error::refresh(format!(
            "the API answered {}",
            http_util::status_text(status)
        )));
    }
    parse_token(&body)
        .ok_or_else(|| Error::refresh("the API response has no string-valued token property"))
}

#[derive(Deserialize)]
struct AuthJson {
    token: Option<serde_json::Value>,
    #[serde(rename = "refreshToken")]
    refresh_token: Option<serde_json::Value>,
    #[serde(rename = "expiresAt")]
    expires_at: Option<serde_json::Value>,
}

impl AuthJson {
    fn token(&self) -> Option<&str> {
        match &self.token {
            Some(serde_json::Value::String(token)) if !token.is_empty() => Some(token),
            _ => None,
        }
    }

    fn has_refresh_token(&self) -> bool {
        matches!(&self.refresh_token, Some(serde_json::Value::String(token)) if !token.is_empty())
    }
}

/// The Vercel CLI's access token from `auth.json`.
///
/// Credentials kept in the OS keyring, and refreshing an expired CLI login,
/// are not supported: the error says how to provide a token instead.
async fn cli_token(env: &Env, config_dir: &Path, buffer: Duration) -> Result<Token> {
    let auth_path = config_dir.join("auth.json");
    let auth = match tokio::fs::read(&auth_path).await {
        Ok(bytes) => serde_json::from_slice::<AuthJson>(&Zeroizing::new(bytes)).ok(),
        Err(_) => None,
    };
    let usable = auth
        .as_ref()
        .is_some_and(|auth| auth.token().is_some() || auth.has_refresh_token());

    if cred_storage(env, config_dir, usable).await? == CredStorage::Keyring {
        return Err(Error::refresh(
            "The Vercel CLI keeps its credentials in the system keyring, which this SDK cannot \
             read. Provide a token instead: VERCEL_OIDC_TOKEN=$(vercel project token <project>).",
        ));
    }
    let auth = auth
        .filter(|_| usable)
        .ok_or_else(|| Error::refresh(NOT_LOGGED_IN))?;
    let Some(token) = auth.token() else {
        return Err(Error::refresh(LOGIN_EXPIRED));
    };
    // `--token` logins have no expiry: assume valid and let the API decide.
    let valid = match &auth.expires_at {
        Some(serde_json::Value::Number(expires_at)) => expires_at
            .as_f64()
            .is_some_and(|expires_at| expires_at >= (jwt::now() + buffer).as_secs_f64()),
        _ => true,
    };
    if !valid {
        return Err(Error::refresh(LOGIN_EXPIRED));
    }
    Ok(Token::from(token))
}

#[derive(Debug, PartialEq, Eq)]
enum CredStorage {
    File,
    Keyring,
}

/// Where the CLI keeps credentials: `VERCEL_TOKEN_STORAGE`, else
/// `credStorage` in its `config.json`. `auto` means the keyring unless
/// `auth.json` holds usable credentials; the default is `file`.
async fn cred_storage(env: &Env, config_dir: &Path, auth_usable: bool) -> Result<CredStorage> {
    // The name contains `TOKEN`, so `Env` files it with the secrets.
    let configured = match env.secret("VERCEL_TOKEN_STORAGE") {
        Some(value) => Some(value.expose().to_owned()),
        None => match tokio::fs::read(config_dir.join("config.json")).await {
            Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|config| config.get("credStorage")?.as_str().map(str::to_owned)),
            Err(_) => None,
        },
    };
    match configured.as_deref() {
        None | Some("file") => Ok(CredStorage::File),
        Some("keyring") => Ok(CredStorage::Keyring),
        Some("auto") if auth_usable => Ok(CredStorage::File),
        Some("auto") => Ok(CredStorage::Keyring),
        Some(other) => Err(Error::refresh(format!(
            "invalid Vercel CLI credential storage {other:?}; expected \"auto\", \"file\" or \"keyring\""
        ))),
    }
}

/// Where development tokens are stored: `XDG_DATA_HOME`, else the platform's
/// per-user data directory.
pub(crate) fn user_data_dir(env: &Env) -> Option<PathBuf> {
    if let Some(dir) = env.get("XDG_DATA_HOME") {
        return Some(dir.into());
    }
    if cfg!(windows) {
        return env.get("LOCALAPPDATA").map(PathBuf::from);
    }
    let home = env.home_dir()?;
    Some(if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support")
    } else {
        home.join(".local").join("share")
    })
}

/// The Vercel CLI's configuration directory: the first that exists of its
/// data directories, the legacy `~/.now` and the legacy `now` data
/// directories; else the first candidate.
pub(crate) fn cli_config_dir(env: &Env) -> Option<PathBuf> {
    let data_dirs = xdg_data_dirs(env);
    let mut candidates: Vec<PathBuf> = data_dirs
        .iter()
        .map(|dir| dir.join("com.vercel.cli"))
        .collect();
    if let Some(home) = env.home_dir() {
        candidates.push(home.join(".now"));
    }
    candidates.extend(data_dirs.iter().map(|dir| dir.join("now")));
    candidates
        .iter()
        .find(|dir| dir.is_dir())
        .or_else(|| candidates.first())
        .cloned()
}

/// The XDG data home (with platform defaults) followed by `XDG_DATA_DIRS`.
fn xdg_data_dirs(env: &Env) -> Vec<PathBuf> {
    let home = env.home_dir();
    let data_home = env.get("XDG_DATA_HOME").map(PathBuf::from).or_else(|| {
        if cfg!(windows) {
            let app_data = env
                .get("APPDATA")
                .map(PathBuf::from)
                .or_else(|| home.map(|home| home.join("AppData").join("Roaming")))?;
            Some(app_data.join("xdg.data"))
        } else if cfg!(target_os = "macos") {
            home.map(|home| home.join("Library").join("Application Support"))
        } else {
            home.map(|home| home.join(".local").join("share"))
        }
    });
    let mut dirs: Vec<PathBuf> = data_home.into_iter().collect();
    if let Some(extra) = env.get("XDG_DATA_DIRS") {
        dirs.extend(std::env::split_paths(extra).filter(|dir| !dir.as_os_str().is_empty()));
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_dirs_follow_xdg_then_platform() {
        let env = Env::builder()
            .set("XDG_DATA_HOME", "/xdg")
            .home_dir("/home/me")
            .build();
        assert_eq!(user_data_dir(&env), Some(PathBuf::from("/xdg")));

        let env = Env::builder().home_dir("/home/me").build();
        let expected = if cfg!(windows) {
            None
        } else if cfg!(target_os = "macos") {
            Some(PathBuf::from("/home/me/Library/Application Support"))
        } else {
            Some(PathBuf::from("/home/me/.local/share"))
        };
        assert_eq!(user_data_dir(&env), expected);
    }

    #[test]
    fn cli_config_dir_prefers_existing_candidates() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let home = root.path().join("home");
        let env = Env::builder()
            .set("XDG_DATA_HOME", data.to_str().unwrap())
            .home_dir(&home)
            .build();
        // Nothing exists: the first candidate.
        assert_eq!(cli_config_dir(&env), Some(data.join("com.vercel.cli")));
        // Only the legacy `~/.now` exists.
        std::fs::create_dir_all(home.join(".now")).unwrap();
        assert_eq!(cli_config_dir(&env), Some(home.join(".now")));
        // The current directory wins once it exists.
        std::fs::create_dir_all(data.join("com.vercel.cli")).unwrap();
        assert_eq!(cli_config_dir(&env), Some(data.join("com.vercel.cli")));
    }
}
