//! What local refresh reads from the context's environment snapshot: whether
//! it runs on Vercel, the working directory and where the shared token cache
//! lives.

use std::path::PathBuf;

/// The values local refresh uses from the environment snapshot, so it never
/// reads process state and tests can supply their own.
#[derive(Clone, Default)]
pub(crate) struct LocalEnv {
    /// `VERCEL` is set: running on Vercel, where nothing is linked.
    pub(crate) on_vercel: bool,
    xdg_data_home: Option<PathBuf>,
    home: Option<PathBuf>,
    local_app_data: Option<PathBuf>,
    pub(crate) cwd: Option<PathBuf>,
}

impl LocalEnv {
    /// The values local refresh reads from `env`.
    pub(crate) fn new(env: &crate::env::Env) -> Self {
        Self {
            on_vercel: env.on_vercel(),
            // The XDG spec ignores relative values.
            xdg_data_home: env.path("XDG_DATA_HOME").filter(|p| p.is_absolute()),
            home: env
                .path("HOME")
                .or_else(|| env.path("USERPROFILE"))
                .or_else(|| env.home_dir().map(PathBuf::from)),
            local_app_data: env.path("LOCALAPPDATA"),
            cwd: env.current_dir().map(PathBuf::from),
        }
    }

    /// The user's home directory.
    pub(crate) fn home(&self) -> Option<PathBuf> {
        self.home.clone()
    }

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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> LocalEnv {
        LocalEnv::new(&vars.iter().copied().collect())
    }

    #[test]
    fn xdg_data_home_wins_on_every_platform() {
        // An absolute path on this platform: `/xdg` is not one on Windows.
        let xdg = if cfg!(windows) { r"C:\xdg" } else { "/xdg" };
        let env = env(&[("XDG_DATA_HOME", xdg), ("HOME", "/home/u")]);
        assert_eq!(env.data_dir(), Some(PathBuf::from(xdg)));
    }

    #[test]
    fn relative_and_empty_xdg_values_are_ignored() {
        let env = env(&[("XDG_DATA_HOME", "relative"), ("HOME", "/home/u")]);
        assert_ne!(env.data_dir(), Some(PathBuf::from("relative")));
    }

    #[test]
    fn reads_only_the_given_variables() {
        let env = env(&[("VERCEL", "1")]);
        assert!(env.on_vercel);
        assert_eq!(env.cwd, None);
    }
}
