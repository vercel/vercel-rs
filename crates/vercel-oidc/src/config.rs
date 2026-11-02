//! What the client reads from its environment, taken once when it is built:
//! environment variables, the home directory and the working directory.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;

use vercel_core::Token;

use crate::{OidcClient, Result};

/// A snapshot of the environment, read once at build so the chain never
/// reads process state per call, and tests can supply their own.
#[derive(Clone, Default)]
#[cfg_attr(not(feature = "local-refresh"), allow(dead_code))]
pub(crate) struct Env {
    pub(crate) oidc_token: Option<Token>,
    pub(crate) token_file: Option<PathBuf>,
    /// `VERCEL` is set: running on Vercel, where nothing is linked.
    pub(crate) on_vercel: bool,
    /// `VERCEL_TOKEN_STORAGE`: where the Vercel CLI keeps its login.
    pub(crate) token_storage: Option<String>,
    /// `VERCEL_PROJECT_ID`: this deployment's project.
    pub(crate) project_id: Option<String>,
    /// `VERCEL_TEAM_ID`: the team of this deployment's project.
    pub(crate) team_id: Option<String>,
    /// `VERCEL_TOKEN`: an account token, the fallback for credentials.
    pub(crate) vercel_token: Option<Token>,
    /// `VERCEL_TARGET_ENV`, else `VERCEL_ENV`: this deployment's environment.
    #[cfg_attr(not(feature = "verify"), allow(dead_code))]
    pub(crate) target_env: Option<String>,
    xdg_data_home: Option<PathBuf>,
    xdg_data_dirs: Vec<PathBuf>,
    home: Option<PathBuf>,
    app_data: Option<PathBuf>,
    local_app_data: Option<PathBuf>,
    pub(crate) cwd: Option<PathBuf>,
}

impl Env {
    /// The process environment, home and working directory.
    pub(crate) fn from_process() -> Result<Self> {
        let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
        let mut env = Self::from_lookup(|name| var(name));
        env.oidc_token = vercel_core::env::token(OidcClient::ENV_VAR)?;
        env.vercel_token = vercel_core::env::token("VERCEL_TOKEN")?;
        env.home = env.home.or_else(std::env::home_dir);
        env.cwd = std::env::current_dir().ok();
        Ok(env)
    }

    /// Only the given variables: nothing is read from the process.
    pub(crate) fn from_vars(vars: HashMap<String, String>) -> Self {
        let mut env = Self::from_lookup(|name| vars.get(name).map(OsString::from));
        let token = |name: &str| {
            vars.get(name)
                .filter(|v| !v.is_empty())
                .map(|v| Token::from(v.as_str()))
        };
        env.oidc_token = token(OidcClient::ENV_VAR);
        env.vercel_token = token("VERCEL_TOKEN");
        env
    }

    fn from_lookup(var: impl Fn(&str) -> Option<OsString>) -> Self {
        let path = |name: &str| var(name).map(PathBuf::from);
        let text = |name: &str| var(name).and_then(|v| v.into_string().ok());
        // The XDG spec ignores relative values.
        let absolute = |name: &str| path(name).filter(|p| p.is_absolute());
        Self {
            oidc_token: None,
            token_file: path(OidcClient::TOKEN_FILE_VAR),
            on_vercel: var("VERCEL").is_some(),
            token_storage: text("VERCEL_TOKEN_STORAGE"),
            project_id: text("VERCEL_PROJECT_ID"),
            team_id: text("VERCEL_TEAM_ID"),
            vercel_token: None,
            target_env: text("VERCEL_TARGET_ENV").or_else(|| text("VERCEL_ENV")),
            xdg_data_home: absolute("XDG_DATA_HOME"),
            xdg_data_dirs: var("XDG_DATA_DIRS")
                .map(|dirs| {
                    std::env::split_paths(&dirs)
                        .filter(|p| p.is_absolute())
                        .collect()
                })
                .unwrap_or_default(),
            home: path("HOME").or_else(|| path("USERPROFILE")),
            app_data: path("APPDATA"),
            local_app_data: path("LOCALAPPDATA"),
            cwd: None,
        }
    }

    #[cfg_attr(not(feature = "local-refresh"), allow(dead_code))]
    /// Where the shared token cache lives: `XDG_DATA_HOME` on every
    /// platform, else `~/Library/Application Support` (macOS),
    /// `%LOCALAPPDATA%` (Windows) or `~/.local/share`.
    pub(crate) fn data_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.xdg_data_home {
            return Some(dir.clone());
        }
        if cfg!(windows) {
            return self.local_app_data.clone();
        }
        let home = self.home.as_ref()?;
        Some(if cfg!(target_os = "macos") {
            home.join("Library").join("Application Support")
        } else {
            home.join(".local").join("share")
        })
    }

    #[cfg_attr(not(feature = "local-refresh"), allow(dead_code))]
    /// Where the Vercel CLI may keep its configuration, in the order the CLI
    /// searches: its XDG data directories for `com.vercel.cli`, the legacy
    /// `~/.now`, then the XDG directories for `now`. The CLI uses the first
    /// that exists, else the first.
    pub(crate) fn cli_config_candidates(&self) -> Vec<PathBuf> {
        let data_home = self.xdg_data_home.clone().or_else(|| {
            if cfg!(windows) {
                return self.app_data.as_ref().map(|dir| dir.join("xdg.data"));
            }
            let home = self.home.as_ref()?;
            Some(if cfg!(target_os = "macos") {
                home.join("Library").join("Application Support")
            } else {
                home.join(".local").join("share")
            })
        });
        let data_dirs: Vec<PathBuf> = data_home
            .into_iter()
            .chain(self.xdg_data_dirs.iter().cloned())
            .collect();
        let mut candidates: Vec<PathBuf> = data_dirs
            .iter()
            .map(|dir| dir.join("com.vercel.cli"))
            .collect();
        if let Some(home) = &self.home {
            candidates.push(home.join(".now"));
        }
        candidates.extend(data_dirs.iter().map(|dir| dir.join("now")));
        candidates
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> Env {
        Env::from_vars(
            vars.iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        )
    }

    #[test]
    fn xdg_data_home_wins_on_every_platform() {
        let env = env(&[("XDG_DATA_HOME", "/xdg"), ("HOME", "/home/u")]);
        assert_eq!(env.data_dir(), Some(PathBuf::from("/xdg")));
        assert_eq!(
            env.cli_config_candidates().first(),
            Some(&PathBuf::from("/xdg/com.vercel.cli"))
        );
    }

    #[test]
    fn relative_and_empty_xdg_values_are_ignored() {
        let env = env(&[("XDG_DATA_HOME", "relative"), ("HOME", "/home/u")]);
        assert_ne!(env.data_dir(), Some(PathBuf::from("relative")));
    }

    #[cfg(unix)]
    #[test]
    fn cli_candidates_follow_the_cli_search_order() {
        let env = env(&[("HOME", "/home/u"), ("XDG_DATA_DIRS", "/a:/b")]);
        let data_home = if cfg!(target_os = "macos") {
            "/home/u/Library/Application Support"
        } else {
            "/home/u/.local/share"
        };
        let expected: Vec<PathBuf> = [
            format!("{data_home}/com.vercel.cli"),
            "/a/com.vercel.cli".to_owned(),
            "/b/com.vercel.cli".to_owned(),
            "/home/u/.now".to_owned(),
            format!("{data_home}/now"),
            "/a/now".to_owned(),
            "/b/now".to_owned(),
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(env.cli_config_candidates(), expected);
    }

    #[test]
    fn reads_only_the_given_variables() {
        let env = env(&[
            (OidcClient::ENV_VAR, "tok"),
            (OidcClient::TOKEN_FILE_VAR, "/run/token"),
            ("VERCEL", "1"),
        ]);
        assert_eq!(env.oidc_token.as_ref().map(Token::expose), Some("tok"));
        assert_eq!(env.token_file, Some(PathBuf::from("/run/token")));
        assert!(env.on_vercel);
        assert_eq!(env.cwd, None);
    }
}
