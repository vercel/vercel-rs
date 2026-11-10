//! Reading environment variables without leaving copies of secrets behind.
//!
//! `std::env::var` copies a value into a plain `String`, and on invalid UTF-8
//! returns the raw bytes inside the error; both are later freed unwiped. Use
//! these helpers for any variable that holds, or may hold, a secret.
//!
//! Copies made by the OS or by std while reading the environment (for example
//! UTF-16 buffers on Windows) are outside our control.
//!
//! [`Env`] is an immutable snapshot of the environment, taken once at the
//! edge of the application and handed to every SDK client, so consumers can
//! avoid reading process state per call and tests can supply their own values.
//! The module-level helpers continue to read the live process environment.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use secrecy::zeroize::Zeroize;
use secrecy::{ExposeSecret, SecretBox};

use crate::{Error, Result, Token};

/// `true` if `name` is set to a non-empty value.
///
/// The value is read only to check that it is non-empty, then wiped, so this is
/// safe for variables that hold credentials.
pub fn is_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| {
        let mut bytes = value.into_encoded_bytes();
        let set = !bytes.is_empty();
        bytes.zeroize();
        set
    })
}

/// Reads a secret into a [`Token`], wiping every intermediate copy we own.
///
/// Returns `Ok(None)` if the variable is unset or empty, and an error naming
/// the variable (never its value) if it is not valid UTF-8.
pub fn token(name: &str) -> Result<Option<Token>> {
    let Some(value) = std::env::var_os(name) else {
        return Ok(None);
    };
    // Converts in place: the `OsString` buffer becomes the `String` buffer.
    match String::from_utf8(value.into_encoded_bytes()) {
        Ok(value) if value.is_empty() => Ok(None),
        // `Token::from(String)` zeroizes the source buffer.
        Ok(value) => Ok(Some(Token::from(value))),
        Err(invalid) => {
            let mut bytes = invalid.into_bytes();
            bytes.zeroize();
            Err(Error::config(format!(
                "environment variable {name} is not valid UTF-8"
            )))
        }
    }
}

// @lat: [[architecture#Crates#vercel-core#Environment Snapshot]]
/// An immutable snapshot of environment variables, plus the home and
/// working directories, for configuring SDK clients.
///
/// Take one with [`Env::from_process`] at start-up and share it with components
/// that accept a snapshot, or build one from pairs in tests:
///
/// ```
/// use vercel_core::env::Env;
///
/// let env = Env::from_iter([("VERCEL_ENV", "preview"), ("VERCEL_OIDC_TOKEN", "")]);
/// assert_eq!(env.get("VERCEL_ENV"), Some("preview"));
/// assert_eq!(env.get("VERCEL_OIDC_TOKEN"), None); // empty counts as unset
/// assert_eq!(format!("{env:?}"), r#"Env { vars: ["VERCEL_ENV", "VERCEL_OIDC_TOKEN"], .. }"#);
/// ```
///
/// - Cheap to clone: clones share one allocation.
/// - UTF-8 values are kept as [`Token`]s; other OS values use zeroizing secret
///   storage. Values are wiped when their last clone drops.
/// - `Debug` lists variable names only, never values or directory paths.
/// - [`Default`] and [`FromIterator`] create isolated snapshots without
///   reading any process variables or directories.
/// - Empty values count as unset, as they do for [`token`] and [`is_set`].
#[derive(Clone, Default)]
pub struct Env {
    inner: Arc<Snapshot>,
}

#[derive(Clone, Default)]
struct Snapshot {
    vars: HashMap<String, Value>,
    home_dir: Option<PathBuf>,
    current_dir: Option<PathBuf>,
}

#[derive(Clone)]
enum Value {
    Text(Token),
    // Invalid credentials may still contain secrets; keep paths losslessly
    // without leaving the buffer unwiped when it is dropped.
    Os(Arc<SecretBox<OsValue>>),
}

struct OsValue(OsString);

impl Zeroize for OsValue {
    fn zeroize(&mut self) {
        // Consumes the allocation without a lossy conversion or unsafe
        // reconstruction; also works for Windows unpaired surrogates.
        let mut bytes = std::mem::take(&mut self.0).into_encoded_bytes();
        bytes.zeroize();
    }
}

impl From<OsString> for Value {
    fn from(value: OsString) -> Self {
        match value.into_string() {
            Ok(text) => Self::Text(Token::from(text)),
            Err(os) => Self::Os(Arc::new(SecretBox::new(Box::new(OsValue(os))))),
        }
    }
}

impl Env {
    /// Reads the process environment and home and working directories now.
    ///
    /// Non-UTF-8 variable names are ignored; their values are still wiped.
    /// Non-UTF-8 values are preserved for paths and rejected by [`Self::token`].
    /// A directory that the OS cannot determine is stored as `None`.
    /// Capturing variables and directories is not an atomic OS operation.
    pub fn from_process() -> Self {
        let vars = std::env::vars_os()
            .filter_map(|(name, value)| {
                let value = Value::from(value);
                Some((name.into_string().ok()?, value))
            })
            .collect();
        Self {
            inner: Arc::new(Snapshot {
                vars,
                home_dir: std::env::home_dir(),
                current_dir: std::env::current_dir().ok(),
            }),
        }
    }

    /// This snapshot with `dir` as the user's home directory.
    #[must_use]
    pub fn with_home_dir(self, dir: impl Into<PathBuf>) -> Self {
        self.map(|snapshot| snapshot.home_dir = Some(dir.into()))
    }

    /// This snapshot with `dir` as the working directory.
    #[must_use]
    pub fn with_current_dir(self, dir: impl Into<PathBuf>) -> Self {
        self.map(|snapshot| snapshot.current_dir = Some(dir.into()))
    }

    fn map(mut self, f: impl FnOnce(&mut Snapshot)) -> Self {
        f(Arc::make_mut(&mut self.inner));
        self
    }

    /// The value of `name`, if it is set, non-empty and valid UTF-8.
    pub fn get(&self, name: &str) -> Option<&str> {
        match self.inner.vars.get(name)? {
            Value::Text(token) => Some(token.expose()).filter(|v| !v.is_empty()),
            Value::Os(_) => None,
        }
    }

    /// The value of `name` as a [`Token`], for credentials: `Ok(None)` if
    /// unset or empty, an error naming the variable (never its value) if it
    /// is not valid UTF-8.
    pub fn token(&self, name: &str) -> Result<Option<Token>> {
        match self.inner.vars.get(name) {
            Some(Value::Text(token)) if !token.expose().is_empty() => Ok(Some(token.clone())),
            Some(Value::Os(_)) => Err(Error::config(format!(
                "environment variable {name} is not valid UTF-8"
            ))),
            _ => Ok(None),
        }
    }

    /// The value of `name` as an OS string, if set and non-empty; for paths,
    /// which need not be UTF-8.
    pub fn get_os(&self, name: &str) -> Option<&OsStr> {
        let value: &OsStr = match self.inner.vars.get(name)? {
            Value::Text(token) => token.expose().as_ref(),
            Value::Os(os) => &os.expose_secret().0,
        };
        Some(value).filter(|v| !v.is_empty())
    }

    /// The value of `name` as a path, if set and non-empty.
    ///
    /// The returned copy is not zeroized; use this only for path settings.
    pub fn path(&self, name: &str) -> Option<PathBuf> {
        self.get_os(name).map(PathBuf::from)
    }

    /// `true` if `name` is set to a non-empty value.
    pub fn is_set(&self, name: &str) -> bool {
        self.get_os(name).is_some()
    }

    /// `true` when running on Vercel (`VERCEL` is set), in a build or a
    /// function. This is a configuration hint, not proof that any incoming
    /// request headers are trusted. Any non-empty value, including `"0"`, counts.
    pub fn on_vercel(&self) -> bool {
        self.is_set("VERCEL")
    }

    /// The user's home directory, as the OS reports it; `None` for
    /// snapshots built from pairs unless set with
    /// [`with_home_dir`](Self::with_home_dir).
    pub fn home_dir(&self) -> Option<&Path> {
        self.inner.home_dir.as_deref()
    }

    /// The working directory when the snapshot was taken; `None` for
    /// snapshots built from pairs unless set with
    /// [`with_current_dir`](Self::with_current_dir).
    pub fn current_dir(&self) -> Option<&Path> {
        self.inner.current_dir.as_deref()
    }
}

/// Only the given variables; nothing is read from the process.
///
/// Values may be strings or OS strings. Duplicate names use the last value;
/// names are case-sensitive on every platform. Directories start as `None`.
impl<K, V> FromIterator<(K, V)> for Env
where
    K: Into<String>,
    V: Into<OsString>,
{
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        Self {
            inner: Arc::new(Snapshot {
                vars: iter
                    .into_iter()
                    .map(|(name, value)| (name.into(), Value::from(value.into())))
                    .collect(),
                home_dir: None,
                current_dir: None,
            }),
        }
    }
}

impl fmt::Debug for Env {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut names: Vec<&str> = self.inner.vars.keys().map(String::as_str).collect();
        names.sort_unstable();
        f.debug_struct("Env")
            .field("vars", &names)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNSET: &str = "VERCEL_CORE_TEST_SURELY_UNSET_7F3A9C";

    #[test]
    fn unset_variables() {
        assert!(!is_set(UNSET));
        assert!(token(UNSET).unwrap().is_none());
    }

    // @lat: [[tests#vercel-core#Environment snapshots are isolated]]
    #[test]
    fn snapshots_read_only_their_own_values() {
        let mut values = HashMap::from([("A", "first"), ("EMPTY", ""), ("SECRET", "s3cret")]);
        let env = Env::from_iter(values.iter().map(|(&name, &value)| (name, value)));
        values.insert("A", "changed");
        values.insert("NEW", "new");
        assert_eq!(env.get("A"), Some("first"));
        assert!(env.is_set("A"));
        assert!(!env.is_set("EMPTY"));
        assert_eq!(env.get("NEW"), None);
        assert_eq!(env.get("PATH"), None, "the process is not read");
        assert_eq!(env.token("SECRET").unwrap().unwrap().expose(), "s3cret");
        assert!(env.token("EMPTY").unwrap().is_none());
        assert!(env.token("MISSING").unwrap().is_none());
        assert_eq!(env.get_os("EMPTY"), None);
        assert_eq!(env.path("A"), Some(PathBuf::from("first")));
        assert!(!env.on_vercel());
        assert!(!Env::from_iter([("VERCEL", "")]).on_vercel());
        assert!(Env::from_iter([("VERCEL", "0")]).on_vercel());
        assert!(env.home_dir().is_none() && env.current_dir().is_none());
        let empty = Env::default();
        assert!(empty.inner.vars.is_empty());
        assert!(empty.home_dir().is_none() && empty.current_dir().is_none());
        assert_eq!(
            Env::from_iter([("A", "old"), ("A", "new")]).get("A"),
            Some("new")
        );
    }

    // @lat: [[tests#vercel-core#Environment directory overrides preserve clones]]
    #[test]
    fn directory_overrides_preserve_clones() {
        fn assert_traits<T: Clone + Send + Sync>() {}
        assert_traits::<Env>();
        let env = Env::from_iter([("A", "1")]);
        let other = env
            .clone()
            .with_home_dir("home")
            .with_current_dir("project");
        assert_eq!(other.home_dir(), Some(Path::new("home")));
        assert_eq!(other.current_dir(), Some(Path::new("project")));
        assert_eq!(other.get("A"), Some("1"));
        assert!(env.home_dir().is_none() && env.current_dir().is_none());
        let replaced = other.clone().with_current_dir("other-project");
        assert_eq!(replaced.home_dir(), other.home_dir());
        assert_eq!(replaced.current_dir(), Some(Path::new("other-project")));
        assert_eq!(other.current_dir(), Some(Path::new("project")));
    }

    // @lat: [[tests#vercel-core#Environment Debug lists names only]]
    #[test]
    fn debug_lists_names_only() {
        let env = Env::from_iter([("SECRET", "s3cret"), ("EMPTY", "")])
            .with_home_dir("private-home")
            .with_current_dir("private-project");
        assert_eq!(
            format!("{env:?}"),
            r#"Env { vars: ["EMPTY", "SECRET"], .. }"#
        );
    }

    // @lat: [[tests#vercel-core#Process snapshots capture directories]]
    #[test]
    fn process_snapshots_include_the_directories() {
        let env = Env::from_process();
        assert_eq!(env.current_dir(), std::env::current_dir().ok().as_deref());
        assert_eq!(env.home_dir(), std::env::home_dir().as_deref());
    }

    #[cfg(unix)]
    fn invalid_os_value() -> OsString {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(b"private-credential-\xff".to_vec())
    }

    #[cfg(windows)]
    fn invalid_os_value() -> OsString {
        use std::os::windows::ffi::OsStringExt;
        let mut units: Vec<u16> = "private-credential-".encode_utf16().collect();
        units.push(0xd800); // An unpaired surrogate is a valid Windows path unit.
        OsString::from_wide(&units)
    }

    // @lat: [[tests#vercel-core#Environment preserves non-UTF8 paths and rejects credentials]]
    #[cfg(any(unix, windows))]
    #[test]
    fn non_utf8_paths_and_credentials() {
        let value = invalid_os_value();
        let env = Env::from_iter([("RAW", value.clone())])
            .with_home_dir(PathBuf::from(&value))
            .with_current_dir(PathBuf::from(&value));
        assert_eq!(env.get_os("RAW"), Some(value.as_os_str()));
        assert_eq!(env.path("RAW"), Some(PathBuf::from(&value)));
        assert_eq!(env.home_dir(), Some(Path::new(&value)));
        assert_eq!(env.current_dir(), Some(Path::new(&value)));
        assert_eq!(env.get("RAW"), None);
        assert!(env.is_set("RAW"));
        let err = env.token("RAW").unwrap_err();
        assert!(matches!(err, Error::Config(_)));
        assert_eq!(
            err.to_string(),
            "invalid configuration: environment variable RAW is not valid UTF-8"
        );
        assert!(!format!("{err:?}").contains("private-credential"));
        assert_eq!(format!("{env:?}"), r#"Env { vars: ["RAW"], .. }"#);
    }

    // @lat: [[tests#vercel-core#Environment raw values use shared zeroizing storage]]
    #[cfg(any(unix, windows))]
    #[test]
    fn raw_values_use_shared_zeroizing_storage() {
        fn assert_zeroize_on_drop<T: secrecy::zeroize::ZeroizeOnDrop>(_: &T) {}
        let env = Env::from_iter([("RAW", invalid_os_value())]);
        let cloned = env.clone().with_current_dir("project");
        let Value::Os(value) = env.inner.vars.get("RAW").unwrap() else {
            panic!("expected OS value")
        };
        let Value::Os(other) = cloned.inner.vars.get("RAW").unwrap() else {
            panic!("expected OS value")
        };
        assert_zeroize_on_drop(value.as_ref());
        assert!(Arc::ptr_eq(value, other));
        assert_eq!(
            format!("{value:?}"),
            "SecretBox<vercel_core::env::OsValue>([REDACTED])"
        );
        let mut raw = OsValue(invalid_os_value());
        raw.zeroize();
        assert!(raw.0.is_empty());
    }
}
