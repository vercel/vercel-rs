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
//! edge of the application and handed to every SDK client, so no client
//! reads process state per call and tests can supply their own values.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use secrecy::zeroize::Zeroize;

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
/// Take one with [`Env::from_process`] at start-up and pass it to every
/// client's builder, or build one from pairs in tests:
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
/// - Values are kept as [`Token`]s, so they are wiped when the last clone is
///   dropped; `Debug` lists variable names only.
/// - Empty values count as unset, as they do for [`token`] and [`is_set`].
#[derive(Clone, Default)]
pub struct Env {
    inner: Arc<Snapshot>,
}

#[derive(Default)]
struct Snapshot {
    vars: HashMap<String, Value>,
    home_dir: Option<PathBuf>,
    current_dir: Option<PathBuf>,
}

#[derive(Clone)]
enum Value {
    Text(Token),
    /// Not valid UTF-8, so not a credential; kept for paths.
    Os(OsString),
}

impl Env {
    /// The process environment, the user's home directory and the working
    /// directory, read now.
    pub fn from_process() -> Self {
        let vars = std::env::vars_os()
            .filter_map(|(name, value)| {
                let name = name.into_string().ok()?;
                let value = match String::from_utf8(value.into_encoded_bytes()) {
                    // `Token::from(String)` wipes the source buffer.
                    Ok(text) => Value::Text(Token::from(text)),
                    Err(invalid) => {
                        let bytes = invalid.into_bytes();
                        Value::Os(os_string(bytes)?)
                    }
                };
                Some((name, value))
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

    fn map(self, f: impl FnOnce(&mut Snapshot)) -> Self {
        let mut snapshot = match Arc::try_unwrap(self.inner) {
            Ok(snapshot) => snapshot,
            Err(shared) => Snapshot {
                vars: shared
                    .vars
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect(),
                home_dir: shared.home_dir.clone(),
                current_dir: shared.current_dir.clone(),
            },
        };
        f(&mut snapshot);
        Self {
            inner: Arc::new(snapshot),
        }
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
            Value::Os(os) => os,
        };
        Some(value).filter(|v| !v.is_empty())
    }

    /// The value of `name` as a path, if set and non-empty.
    pub fn path(&self, name: &str) -> Option<PathBuf> {
        self.get_os(name).map(PathBuf::from)
    }

    /// `true` if `name` is set to a non-empty value.
    pub fn is_set(&self, name: &str) -> bool {
        self.get_os(name).is_some()
    }

    /// `true` when running on Vercel (`VERCEL` is set), in a build or a
    /// function.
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
impl<K, V> FromIterator<(K, V)> for Env
where
    K: Into<String>,
    V: Into<String>,
{
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        Self {
            inner: Arc::new(Snapshot {
                vars: iter
                    .into_iter()
                    .map(|(name, value)| (name.into(), Value::Text(Token::from(value.into()))))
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

/// Rebuilds a non-UTF-8 value from its encoded bytes; on platforms where that
/// needs `unsafe`, the value is dropped (it cannot be a usable path anyway).
fn os_string(bytes: Vec<u8>) -> Option<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(OsString::from_vec(bytes))
    }
    #[cfg(not(unix))]
    {
        drop(bytes);
        None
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

    #[test]
    fn snapshots_read_only_their_own_values() {
        let env = Env::from_iter([("A", "1"), ("EMPTY", ""), ("SECRET", "s3cret")]);
        assert_eq!(env.get("A"), Some("1"));
        assert!(env.is_set("A"));
        assert!(!env.is_set("EMPTY"));
        assert_eq!(env.get("PATH"), None, "the process is not read");
        assert_eq!(env.token("SECRET").unwrap().unwrap().expose(), "s3cret");
        assert!(env.token("EMPTY").unwrap().is_none());
        assert_eq!(env.path("A"), Some(PathBuf::from("1")));
        assert!(!env.on_vercel());
        assert!(env.home_dir().is_none() && env.current_dir().is_none());
        let debug = format!("{env:?}");
        assert!(!debug.contains("s3cret"), "{debug}");
        // Overrides copy a shared snapshot rather than changing it.
        let other = env
            .clone()
            .with_home_dir("/home/u")
            .with_current_dir("/src");
        assert_eq!(other.home_dir(), Some(Path::new("/home/u")));
        assert_eq!(other.current_dir(), Some(Path::new("/src")));
        assert_eq!(other.get("A"), Some("1"));
        assert!(env.home_dir().is_none());
    }

    #[test]
    fn process_snapshots_include_the_directories() {
        let env = Env::from_process();
        assert_eq!(env.current_dir(), std::env::current_dir().ok().as_deref());
    }
}
