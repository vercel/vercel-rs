//! Minting OIDC tokens from the Vercel CLI login in local development
//! (feature `local-refresh`), as vercel-py does: read the linked project from
//! `.vercel/project.json`, reuse a cached token, otherwise exchange the CLI's
//! `auth.json` token for a new one and cache it.
//!
//! It never runs the `vercel` binary and never writes the CLI's own files.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwapOption;
use secrecy::zeroize::Zeroizing;
use vercel_core::Token;

use crate::token::read_token_file;
use crate::{Claims, Error, Result};

const API: &str = "https://api.vercel.com/v1";
const TIMEOUT: Duration = Duration::from_secs(10);
/// After a failed mint, a still-valid cached token is served this long
/// before minting again.
const RETRY_AFTER_SECS: u64 = 30;

pub(crate) struct LocalRefresh {
    enabled: bool,
    configured: Option<reqwest::Client>,
    built: ArcSwapOption<reqwest::Client>,
    /// Seconds since the epoch before which no mint is attempted.
    next_mint: AtomicU64,
}

struct Project {
    id: String,
    team: Option<String>,
}

impl LocalRefresh {
    pub(crate) fn new(http: Option<reqwest::Client>, enabled: bool) -> Self {
        Self {
            enabled,
            configured: http,
            built: ArcSwapOption::empty(),
            next_mint: AtomicU64::new(0),
        }
    }

    // @lat: [[oidc#Local Refresh]]
    /// A token for the linked project, or `None` when not in a linked
    /// project directory (so the caller reports the usual missing error).
    pub(crate) async fn token(&self) -> Result<Option<Token>> {
        if !self.enabled {
            return Ok(None);
        }
        let Some(project) = find_project(&std::env::current_dir().unwrap_or_default()) else {
            return Ok(None);
        };
        let cache = data_dir().map(|dir| {
            dir.join("com.vercel.token")
                .join(format!("{}.json", project.id))
        });
        let valid_at = |token: &Token, at: SystemTime| {
            Claims::decode(token).is_ok_and(|c| !c.is_expired_at(at))
        };
        let now = SystemTime::now();
        let now_secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let cached = cache
            .as_deref()
            .and_then(read_cached)
            .filter(|token| valid_at(token, now));
        // A cached token is reused until 15 minutes before it expires (as
        // vercel-py does), and after a failed mint until the retry delay
        // passes.
        if let Some(cached) = &cached
            && (valid_at(cached, now + crate::token::REFRESH_BUFFER)
                || now_secs < self.next_mint.load(Ordering::Relaxed))
        {
            return Ok(Some(cached.clone()));
        }
        let Some(login) = cli_token() else {
            if cached.is_some() {
                return Ok(cached);
            }
            return Err(Error::Missing(
                "no Vercel CLI login found; run `vercel login`, or `vercel env pull` to write \
                 VERCEL_OIDC_TOKEN (CLI logins kept in the OS keyring are not read)"
                    .into(),
            ));
        };
        let token = match self.mint(&login, &project).await {
            Ok(token) => token,
            Err(err) => {
                self.next_mint
                    .store(now_secs + RETRY_AFTER_SECS, Ordering::Relaxed);
                // The mint took time: the fallback must still be valid now.
                return match cached.filter(|token| valid_at(token, SystemTime::now())) {
                    Some(cached) => Ok(Some(cached)),
                    None => Err(err),
                };
            }
        };
        if let Some(path) = cache {
            save_cached(&path, &token);
        }
        Ok(Some(token))
    }

    async fn mint(&self, login: &Token, project: &Project) -> Result<Token> {
        let http = self.client()?;
        let mut url = reqwest::Url::parse(&format!("{API}/projects/"))
            .map_err(|_| Error::Refresh("invalid API URL".into()))?;
        url.path_segments_mut()
            .map_err(|_| Error::Refresh("invalid API URL".into()))?
            .pop_if_empty()
            .push(&project.id)
            .push("token");
        url.query_pairs_mut()
            .append_pair("source", "vercel-oidc-refresh");
        if let Some(team) = &project.team {
            url.query_pairs_mut().append_pair("teamId", team);
        }
        let response = http
            .post(url)
            .bearer_auth(login.expose())
            .timeout(TIMEOUT)
            .send()
            .await
            .map_err(vercel_core::Error::Http)?;
        let status = response.status();
        // A rejected login needs `vercel login`; other failures (5xx, 429)
        // keep their status and may succeed on retry.
        if status == http::StatusCode::UNAUTHORIZED || status == http::StatusCode::FORBIDDEN {
            return Err(Error::Missing(
                format!("the Vercel API rejected the CLI login ({status}); run `vercel login`")
                    .into(),
            ));
        }
        if !status.is_success() {
            let headers = response.headers().clone();
            let body = response.bytes().await.unwrap_or_default();
            return Err(Error::Core(
                vercel_core::ApiError::from_parts(status, &headers, &body).into(),
            ));
        }
        let body = Zeroizing::new(
            response
                .bytes()
                .await
                .map_err(vercel_core::Error::Http)?
                .to_vec(),
        );
        token_field(&body).ok_or_else(|| Error::Refresh("the response has no token".into()))
    }

    fn client(&self) -> Result<reqwest::Client> {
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

/// Walks up from `start` to the nearest `.vercel/project.json`.
fn find_project(start: &Path) -> Option<Project> {
    let file = start
        .ancestors()
        .map(|dir| dir.join(".vercel").join("project.json"))
        .find(|path| path.is_file())?;
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    // The id names the cache file: refuse anything that could leave its
    // directory (a cloned repository's project.json is not trusted).
    let id = value
        .get("projectId")?
        .as_str()
        .filter(|id| is_project_id(id))?
        .to_owned();
    let team = value
        .get("orgId")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Some(Project { id, team })
}

fn is_project_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The user data directory, as vercel-py resolves it.
fn data_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        return std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    if cfg!(target_os = "macos") {
        return Some(home.join("Library").join("Application Support"));
    }
    Some(
        // The XDG spec ignores empty and relative values.
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| home.join(".local").join("share")),
    )
}

/// The CLI's access token from `auth.json`, if logged in with file storage.
fn cli_token() -> Option<Token> {
    let path = data_dir()?.join("com.vercel.cli").join("auth.json");
    let bytes = Zeroizing::new(std::fs::read(path).ok()?);
    token_field(&bytes)
}

fn read_cached(path: &Path) -> Option<Token> {
    // Files we wrote hold `{"token": "..."}`; tolerate a bare token too.
    let raw = read_token_file(path)?;
    token_field(raw.expose().as_bytes()).or(Some(raw))
}

/// Reads `{"token": "..."}` without leaving unwiped copies we own.
fn token_field(json: &[u8]) -> Option<Token> {
    let mut value: serde_json::Value = serde_json::from_slice(json).ok()?;
    match value.get_mut("token")?.take() {
        serde_json::Value::String(token) if !token.is_empty() => Some(Token::from(token)),
        _ => None,
    }
}

/// Caches a minted token; failures only skip caching.
///
/// The file is created owner-only (`0600`) rather than restricted after the
/// write, so no other user can open it in between, and it is renamed into
/// place so readers never see a partial file. New directories are `0700`.
fn save_cached(path: &Path, token: &Token) {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return;
    };
    if create_private_dir(dir).is_err() {
        return;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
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

/// Writes a new file that only the owner can read, failing if it exists.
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

    // @lat: [[tests#vercel-oidc#Cached tokens are private from creation]]
    #[test]
    fn cached_tokens_are_private_from_creation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("com.vercel.token").join("prj_1.json");
        save_cached(&path, &Token::from("first".to_owned()));
        save_cached(&path, &Token::from("second".to_owned()));
        assert_eq!(read_cached(&path).unwrap().expose(), "second");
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
    fn rejects_project_ids_that_are_not_names() {
        assert!(is_project_id("prj_test_123"));
        for id in ["", "../../x", "/etc/passwd", "a/b", "a\\b", ".."] {
            assert!(!is_project_id(id), "{id}");
        }
    }

    #[test]
    fn finds_the_linked_project_upwards() {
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
        let project = find_project(&nested).unwrap();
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
