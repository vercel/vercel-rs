//! Deployment configuration from the environment, as an explicit value.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use secrecy::zeroize::Zeroize;
use vercel_core::Token;

/// A snapshot of the environment variables the Vercel SDKs read.
///
/// Configuration comes from the environment, but is read once, at the edge of
/// the application, and then passed around as a value: SDK client builders
/// take an `Env` instead of reading the process environment themselves. Tests
/// and hosts that configure applications some other way build one from a map.
///
/// - [`Env::from_env`] snapshots the process environment, keeping only the
///   variables the SDKs use (see there).
/// - [`Env::builder`] and [`FromIterator`] build one from any source.
///
/// Empty values count as unset. Variables that hold credentials (names
/// containing `TOKEN`, `SECRET`, `KEY` or `PASSWORD`, except paths ending in
/// `_FILE`) are kept in [`Token`]s, zeroized on drop and read only through
/// [`Env::secret`] and the typed secret accessors. `Debug` prints variable names
/// only.
///
/// Cheap to clone: clones share one snapshot.
///
/// ```
/// use vercel_env::Env;
///
/// let env = Env::builder()
///     .set("VERCEL_PROJECT_ID", "prj_123")
///     .set("VERCEL_ENV", "preview")
///     .set("VERCEL_OIDC_TOKEN", "eyJ...")
///     .build();
///
/// assert_eq!(env.project_id(), Some("prj_123"));
/// assert_eq!(env.target_env(), Some("preview"));
/// assert_eq!(env.oidc_token().map(|t| t.expose()), Some("eyJ..."));
/// assert!(!format!("{env:?}").contains("eyJ"));
/// ```
#[derive(Clone)]
pub struct Env {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    vars: BTreeMap<String, Value>,
    home_dir: Option<PathBuf>,
}

enum Value {
    Plain(String),
    Secret(Token),
}

impl Env {
    /// Snapshots the process environment.
    ///
    /// Keeps every `VERCEL_*` variable and the variables that locate per-user
    /// data directories (`XDG_*`, `APPDATA`, `LOCALAPPDATA`), plus the user's
    /// home directory. Other variables are not copied; their values are wiped
    /// as they are skipped. Values that are not valid UTF-8 are treated as
    /// unset.
    pub fn from_env() -> Self {
        let mut builder = EnvBuilder::default();
        for (name, value) in std::env::vars_os() {
            match name.into_string() {
                Ok(name) if is_kept(&name) => builder.insert_os(name, value),
                _ => wipe(value),
            }
        }
        builder.inner.home_dir = std::env::home_dir();
        builder.build()
    }

    /// Builds an environment by hand.
    pub fn builder() -> EnvBuilder {
        EnvBuilder::default()
    }

    /// The value of a non-secret variable. Credentials are read with
    /// [`Env::secret`] instead and are `None` here.
    pub fn get(&self, name: &str) -> Option<&str> {
        match self.inner.vars.get(name)? {
            Value::Plain(value) => Some(value),
            Value::Secret(_) => None,
        }
    }

    /// The value of a variable that holds a credential.
    pub fn secret(&self, name: &str) -> Option<&Token> {
        match self.inner.vars.get(name)? {
            Value::Secret(token) => Some(token),
            Value::Plain(_) => None,
        }
    }

    /// The user's home directory, captured by [`Env::from_env`] or set with
    /// [`EnvBuilder::home_dir`].
    pub fn home_dir(&self) -> Option<&Path> {
        self.inner.home_dir.as_deref()
    }

    /// `VERCEL_PROJECT_ID`: the id of the project.
    pub fn project_id(&self) -> Option<&str> {
        self.get("VERCEL_PROJECT_ID")
    }

    /// The deployment's target environment: `VERCEL_TARGET_ENV` (which names
    /// custom environments), else `VERCEL_ENV` (`production`, `preview` or
    /// `development`).
    pub fn target_env(&self) -> Option<&str> {
        self.get("VERCEL_TARGET_ENV")
            .or_else(|| self.get("VERCEL_ENV"))
    }

    /// `VERCEL_OIDC_TOKEN`: the deployment's OIDC token, when provided as a
    /// variable.
    pub fn oidc_token(&self) -> Option<&Token> {
        self.secret("VERCEL_OIDC_TOKEN")
    }

    /// `VERCEL_OIDC_TOKEN_FILE`: a file holding the deployment's OIDC token.
    pub fn oidc_token_file(&self) -> Option<&Path> {
        self.get("VERCEL_OIDC_TOKEN_FILE").map(Path::new)
    }
}

impl fmt::Debug for Env {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Env")
            .field("vars", &Names(&self.inner.vars))
            .finish_non_exhaustive()
    }
}

/// Lists variable names, never values.
struct Names<'a>(&'a BTreeMap<String, Value>);

impl fmt::Debug for Names<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for Env {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        iter.into_iter()
            .fold(EnvBuilder::default(), |builder, (name, value)| {
                builder.set(name, value)
            })
            .build()
    }
}

/// Builds an [`Env`]; see [`Env::builder`].
#[derive(Default)]
pub struct EnvBuilder {
    inner: Inner,
}

impl EnvBuilder {
    /// Sets a variable. An empty value unsets it.
    pub fn set(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.insert(name.into(), value.into());
        self
    }

    /// Sets the user's home directory.
    pub fn home_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.inner.home_dir = Some(path.into());
        self
    }

    /// Finishes the snapshot.
    pub fn build(self) -> Env {
        Env {
            inner: Arc::new(self.inner),
        }
    }

    fn insert(&mut self, name: String, value: String) {
        if value.is_empty() {
            self.inner.vars.remove(&name);
            return;
        }
        let value = if is_secret(&name) {
            // `Token::from(String)` wipes the source buffer.
            Value::Secret(Token::from(value))
        } else {
            Value::Plain(value)
        };
        self.inner.vars.insert(name, value);
    }

    fn insert_os(&mut self, name: String, value: OsString) {
        // Converts in place: the `OsString` buffer becomes the `String` buffer.
        match String::from_utf8(value.into_encoded_bytes()) {
            Ok(value) => self.insert(name, value),
            Err(invalid) => invalid.into_bytes().zeroize(),
        }
    }
}

impl fmt::Debug for EnvBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvBuilder")
            .field("vars", &Names(&self.inner.vars))
            .finish_non_exhaustive()
    }
}

/// Variables [`Env::from_env`] copies.
fn is_kept(name: &str) -> bool {
    name.starts_with("VERCEL_")
        || name.starts_with("XDG_")
        || name == "APPDATA"
        || name == "LOCALAPPDATA"
}

/// Whether a variable holds a credential. Paths to credential files do not.
fn is_secret(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    !upper.ends_with("_FILE")
        && ["TOKEN", "SECRET", "KEY", "PASSWORD"]
            .iter()
            .any(|word| upper.contains(word))
}

fn wipe(value: OsString) {
    value.into_encoded_bytes().zeroize();
}

#[cfg(test)]
mod tests {
    use super::*;

    // @lat: [[tests#vercel-env#Env normalizes values and hides secrets]]
    #[test]
    fn normalizes_values_and_hides_secrets() {
        let env: Env = [
            ("VERCEL_PROJECT_ID", ""),
            ("VERCEL_ENV", "production"),
            ("VERCEL_OIDC_TOKEN", "header.payload.sig"),
            ("VERCEL_OIDC_TOKEN_FILE", "/var/run/oidc"),
            ("VERCEL_AUTOMATION_BYPASS_SECRET", "bypass"),
        ]
        .into_iter()
        .collect();

        // Empty values are unset.
        assert_eq!(env.project_id(), None);

        // Secrets are only reachable through the secret accessors.
        assert_eq!(env.get("VERCEL_OIDC_TOKEN"), None);
        assert_eq!(
            env.oidc_token().map(Token::expose),
            Some("header.payload.sig")
        );
        assert_eq!(
            env.secret("VERCEL_AUTOMATION_BYPASS_SECRET")
                .map(Token::expose),
            Some("bypass")
        );
        // A path to a credential file is not itself a credential.
        assert_eq!(env.oidc_token_file(), Some(Path::new("/var/run/oidc")));

        let printed = format!("{env:?}");
        for value in [
            "header.payload.sig",
            "bypass",
            "/var/run/oidc",
            "production",
        ] {
            assert!(!printed.contains(value), "{printed}");
        }
        assert!(printed.contains("VERCEL_OIDC_TOKEN"), "{printed}");
    }

    #[test]
    fn secret_classification() {
        // Secrets are stored as `Token`, whose zeroize-on-drop is tested in
        // vercel-core; this pins the classification that routes them there.
        for name in [
            "VERCEL_OIDC_TOKEN",
            "VERCEL_AUTOMATION_BYPASS_SECRET",
            "VERCEL_API_KEY",
            "vercel_db_password",
        ] {
            assert!(is_secret(name), "{name}");
        }
        for name in [
            "VERCEL_OIDC_TOKEN_FILE",
            "VERCEL_URL",
            "VERCEL_GIT_COMMIT_SHA",
        ] {
            assert!(!is_secret(name), "{name}");
        }
    }

    #[test]
    fn target_env_falls_back_to_vercel_env() {
        let env = Env::builder().set("VERCEL_ENV", "preview").build();
        assert_eq!(env.target_env(), Some("preview"));

        let env = Env::builder()
            .set("VERCEL_ENV", "preview")
            .set("VERCEL_TARGET_ENV", "staging")
            .build();
        assert_eq!(env.target_env(), Some("staging"));
        assert_eq!(Env::builder().build().target_env(), None);
    }

    #[test]
    fn builder_overrides() {
        let env = Env::builder()
            .set("VERCEL_PROJECT_ID", "prj_1")
            .set("VERCEL_PROJECT_ID", "prj_2")
            .set("VERCEL_TARGET_ENV", "staging")
            .set("VERCEL_TARGET_ENV", "")
            .home_dir("/home/me")
            .build();
        assert_eq!(env.project_id(), Some("prj_2"));
        assert_eq!(env.target_env(), None);
        assert_eq!(env.home_dir(), Some(Path::new("/home/me")));
    }

    // @lat: [[tests#vercel-env#Process snapshots keep only SDK variables]]
    #[test]
    fn process_snapshot_keeps_only_sdk_variables() {
        for name in ["VERCEL_URL", "XDG_DATA_HOME", "APPDATA", "LOCALAPPDATA"] {
            assert!(is_kept(name), "{name}");
        }
        for name in [
            "PATH",
            "CI",
            "VERCEL",
            "AWS_SECRET_ACCESS_KEY",
            "BLOB_READ_WRITE_TOKEN",
        ] {
            assert!(!is_kept(name), "{name}");
        }

        // Every snapshotted name passes the filter, whatever the test process
        // environment holds.
        let env = Env::from_env();
        assert!(env.inner.vars.keys().all(|name| is_kept(name)));
    }
}
