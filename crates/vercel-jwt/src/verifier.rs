use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{Map, Value};

use crate::jwks::Jwks;
use crate::{Error, Result};

const DEFAULT_LEEWAY: Duration = Duration::from_secs(60);

/// The issuers a [`Verifier`] accepts. There is no "any issuer".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issuer {
    root: String,
    scoped: bool,
}

impl Issuer {
    /// Exactly `issuer`.
    pub fn exact(issuer: impl Into<String>) -> Self {
        Self {
            root: issuer.into(),
            scoped: false,
        }
    }

    /// `root` itself, or `<root>/<slug>` where the slug is one or more ASCII
    /// letters, digits, `_` or `-` (Vercel's team issuers, for example). A
    /// lookalike host such as `<root>.evil.example` never matches.
    pub fn scoped(root: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            scoped: true,
        }
    }

    fn accepts(&self, issuer: &str) -> bool {
        if issuer == self.root {
            return true;
        }
        self.scoped
            && issuer
                .strip_prefix(self.root.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
                .is_some_and(|slug| {
                    !slug.is_empty()
                        && slug
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                })
    }
}

impl fmt::Display for Issuer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.scoped {
            write!(f, "{} or one of its scoped issuers", self.root)
        } else {
            f.write_str(&self.root)
        }
    }
}

/// An expected claim value.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Expect {
    /// Any value.
    Any,
    /// One of these values.
    OneOf(Vec<String>),
}

impl Expect {
    /// One of `values`.
    pub fn one_of<I: IntoIterator<Item = S>, S: Into<String>>(values: I) -> Self {
        Self::OneOf(values.into_iter().map(Into::into).collect())
    }

    /// Whether `actual` is accepted. An absent value matches only
    /// [`Any`](Self::Any).
    pub fn matches(&self, actual: Option<&str>) -> bool {
        match self {
            Self::Any => true,
            Self::OneOf(values) => actual.is_some_and(|actual| values.iter().any(|v| v == actual)),
        }
    }
}

impl From<&str> for Expect {
    fn from(value: &str) -> Self {
        Self::OneOf(vec![value.to_owned()])
    }
}

impl From<String> for Expect {
    fn from(value: String) -> Self {
        Self::OneOf(vec![value])
    }
}

/// What a token is checked against besides its signature and issuer: the
/// audience, which must be given, and the clock-skew leeway.
#[derive(Clone, Debug)]
pub struct Validation {
    audience: Expect,
    leeway: Duration,
}

impl Validation {
    /// The token's `aud` must contain one of `audience`'s values;
    /// [`Expect::Any`] opts out.
    pub fn new(audience: impl Into<Expect>) -> Self {
        Self {
            audience: audience.into(),
            leeway: DEFAULT_LEEWAY,
        }
    }

    /// Clock-skew allowance for `exp`, `nbf` and `iat` (default 60 s).
    pub fn leeway(mut self, leeway: Duration) -> Self {
        self.leeway = leeway;
        self
    }
}

/// Verifies RS256 JWTs against one published key set and one [`Issuer`].
///
/// Cheap to clone; clones share the key cache. Keys are fetched with the
/// `reqwest::Client` it was built with.
#[derive(Clone)]
pub struct Verifier {
    inner: Arc<Inner>,
}

struct Inner {
    http: reqwest::Client,
    jwks: Jwks,
    issuer: Issuer,
}

impl fmt::Debug for Verifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Verifier")
            .field("issuer", &self.inner.issuer)
            .finish_non_exhaustive()
    }
}

impl Verifier {
    /// A verifier accepting tokens from `issuer`, signed by a key in the key
    /// set at `jwks_url`. Same as `Verifier::builder(..).build()`.
    pub fn new(http: reqwest::Client, jwks_url: reqwest::Url, issuer: Issuer) -> Self {
        Self::builder(http, jwks_url, issuer).build()
    }

    /// Configures a verifier.
    pub fn builder(
        http: reqwest::Client,
        jwks_url: reqwest::Url,
        issuer: Issuer,
    ) -> VerifierBuilder {
        VerifierBuilder {
            http,
            jwks_url,
            issuer,
            user_agent: None,
        }
    }

    /// Verifies `token` and returns its claims:
    ///
    /// 1. The header must say `RS256` and name a `kid`; `crit` is rejected.
    /// 2. The signature must verify under the RSA key published with that
    ///    `kid`; no other key is tried.
    /// 3. Only then is the payload read: `exp` is required, and `exp`, `nbf`
    ///    and `iat` are checked with the leeway.
    /// 4. `iss` must be accepted by the [`Issuer`], and `aud` by the
    ///    validation's audience.
    pub async fn verify(&self, token: &str, validation: &Validation) -> Result<Map<String, Value>> {
        let fail = |why: String| Error::Verification(why.into());
        let mut parts = token.split('.');
        let (Some(header), Some(payload), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(fail("the token is not a JWT".to_owned()));
        };
        let decode = |part: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(part);
        let header: Map<String, Value> = decode(header)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| fail("the token header is not readable".to_owned()))?;
        if header.get("alg").and_then(Value::as_str) != Some("RS256") {
            return Err(fail("the token is not signed with RS256".to_owned()));
        }
        if header.contains_key("crit") {
            return Err(fail("the token requires extensions (`crit`)".to_owned()));
        }
        let kid = header
            .get("kid")
            .and_then(Value::as_str)
            .filter(|kid| !kid.is_empty())
            .ok_or_else(|| fail("the token has no `kid`".to_owned()))?;
        let signature =
            decode(signature).map_err(|_| fail("the signature is not base64url".to_owned()))?;
        let key = self
            .inner
            .jwks
            .key(&self.inner.http, kid)
            .await?
            .ok_or_else(|| fail(format!("no signing key matches kid `{kid}`")))?;
        let signed = token.rsplit_once('.').map_or("", |(signed, _)| signed);
        if !crate::crypto::verify_rs256(&key.n, &key.e, signed.as_bytes(), &signature) {
            return Err(fail("the signature does not verify".to_owned()));
        }
        // Only now is the payload read.
        let claims: Map<String, Value> = decode(payload)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| fail("the payload is not a JSON object".to_owned()))?;
        let now = SystemTime::now();
        let late = now.checked_sub(validation.leeway).unwrap_or(now);
        let early = now.checked_add(validation.leeway).unwrap_or(now);
        match numeric_date(&claims, "exp") {
            None => return Err(fail("the token has no `exp`".to_owned())),
            Some(exp) if exp <= late => return Err(fail("the token has expired".to_owned())),
            Some(_) => {}
        }
        if numeric_date(&claims, "nbf").is_some_and(|nbf| nbf > early) {
            return Err(fail("the token is not valid yet (`nbf`)".to_owned()));
        }
        if numeric_date(&claims, "iat").is_some_and(|iat| iat > early) {
            return Err(fail(
                "the token was issued in the future (`iat`)".to_owned(),
            ));
        }
        match claims.get("iss").and_then(Value::as_str) {
            Some(iss) if self.inner.issuer.accepts(iss) => {}
            Some(iss) => {
                return Err(fail(format!(
                    "the issuer `{iss}` is not {}",
                    self.inner.issuer
                )));
            }
            None => return Err(fail("the token has no `iss`".to_owned())),
        }
        let audience_matches = match &validation.audience {
            Expect::Any => true,
            Expect::OneOf(expected) => match claims.get("aud") {
                Some(Value::String(aud)) => expected.contains(aud),
                Some(Value::Array(auds)) => auds
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|aud| expected.iter().any(|e| e == aud)),
                _ => false,
            },
        };
        if !audience_matches {
            return Err(fail(
                "the token's audience is not an expected one".to_owned(),
            ));
        }
        Ok(claims)
    }
}

/// Configures a [`Verifier`]. Created by [`Verifier::builder`].
#[must_use]
pub struct VerifierBuilder {
    http: reqwest::Client,
    jwks_url: reqwest::Url,
    issuer: Issuer,
    user_agent: Option<http::HeaderValue>,
}

impl fmt::Debug for VerifierBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifierBuilder")
            .field("jwks_url", &self.jwks_url.as_str())
            .field("issuer", &self.issuer)
            .finish_non_exhaustive()
    }
}

impl VerifierBuilder {
    /// The `User-Agent` key set requests send, when the client sets none of
    /// its own.
    pub fn user_agent(mut self, user_agent: http::HeaderValue) -> Self {
        self.user_agent = Some(user_agent);
        self
    }

    /// Builds the verifier. Nothing is fetched until a token is verified.
    pub fn build(self) -> Verifier {
        Verifier {
            inner: Arc::new(Inner {
                http: self.http,
                jwks: Jwks::new(self.jwks_url, self.user_agent),
                issuer: self.issuer,
            }),
        }
    }
}

/// A NumericDate claim; out-of-range values count as absent rather than
/// panicking.
fn numeric_date(claims: &Map<String, Value>, name: &str) -> Option<SystemTime> {
    let secs = claims.get(name)?.as_f64()?;
    let secs = Duration::try_from_secs_f64(secs).ok()?;
    UNIX_EPOCH.checked_add(secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_issuers_never_match_lookalikes() {
        let issuer = Issuer::scoped("https://oidc.vercel.com");
        assert!(issuer.accepts("https://oidc.vercel.com"));
        assert!(issuer.accepts("https://oidc.vercel.com/acme"));
        for bad in [
            "https://oidc.vercel.com.evil.example",
            "https://oidc.vercel.com/",
            "https://oidc.vercel.com/acme/extra",
            "https://oidc.vercel.com/a?b",
            "https://passport.vercel.com",
            "https://passport.vercel.com/acme",
        ] {
            assert!(!issuer.accepts(bad), "{bad}");
        }
        let exact = Issuer::exact("https://issuer.example");
        assert!(exact.accepts("https://issuer.example"));
        assert!(!exact.accepts("https://issuer.example/acme"));
    }

    #[test]
    fn out_of_range_times_are_absent() {
        for exp in ["1e19", "1e300", "-1", "\"soon\""] {
            let claims: Map<String, Value> =
                serde_json::from_str(&format!(r#"{{"exp":{exp}}}"#)).unwrap();
            assert_eq!(numeric_date(&claims, "exp"), None, "exp {exp}");
        }
    }
}
