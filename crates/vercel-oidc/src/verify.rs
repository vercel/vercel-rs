//! Verifying Vercel OIDC tokens this process receives (feature `verify`).
//!
//! Deliberately narrow, because the known JWT attacks are algorithm and key
//! confusion:
//! - RS256 is the only algorithm; the token's own `alg` never chooses a
//!   verifier, so `none` and HMAC confusion cannot happen.
//! - The key is the RSA key Vercel publishes under the token's `kid`; there
//!   is no "try every key" fallback, and the key set's URL never comes from
//!   the token.
//! - The issuer is pinned to one of Vercel's issuer families.
//! - Expectations are resolved before any network request, and verification
//!   fails closed when the expected project or environment is unknown.

use std::fmt;
use std::future::IntoFuture;
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use serde_json::{Map, Value};
use vercel_core::Token;
use vercel_core::token::BoxFuture;

use crate::{Claims, Error, OidcClient, Result};

pub(crate) const DEFAULT_OIDC_URL: &str = "https://oidc.vercel.com";
const DEFAULT_LEEWAY: Duration = Duration::from_secs(60);

/// A Vercel issuer family a token may come from. A closed set, so the
/// accepted issuer can never widen beyond Vercel's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Issuer {
    /// Vercel's OIDC service: `https://oidc.vercel.com` and its team issuers
    /// (`https://oidc.vercel.com/<team>`).
    #[default]
    Oidc,
    /// Vercel Passport identity tokens: `https://passport.vercel.com` and its
    /// owner issuers. Same signing key.
    Passport,
}

impl Issuer {
    fn root(self) -> &'static str {
        match self {
            Self::Oidc => "https://oidc.vercel.com",
            Self::Passport => "https://passport.vercel.com",
        }
    }

    /// `true` for the root itself or `<root>/<slug>`: a lookalike host such
    /// as `https://oidc.vercel.com.evil.example` never matches.
    fn accepts(self, issuer: &str) -> bool {
        let root = self.root();
        if issuer == root {
            return true;
        }
        issuer
            .strip_prefix(root)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|slug| {
                !slug.is_empty()
                    && slug
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            })
    }
}

/// An expected claim value.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Expect {
    /// Any value. For the project, only together with an expected owner or
    /// audience, so a token from any Vercel project cannot pass.
    Any,
    /// One of these values.
    OneOf(Vec<String>),
}

impl Expect {
    /// One of `values`.
    pub fn one_of<I: IntoIterator<Item = S>, S: Into<String>>(values: I) -> Self {
        Self::OneOf(values.into_iter().map(Into::into).collect())
    }

    fn matches(&self, actual: Option<&str>) -> bool {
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

/// Extracts the token from an `Authorization: Bearer <token>` header. The
/// scheme is case-insensitive and any whitespace separates it.
///
/// ```
/// let mut headers = http::HeaderMap::new();
/// headers.insert("authorization", "bearer abc".parse().unwrap());
/// assert_eq!(vercel_oidc::bearer_token(&headers)?.expose(), "abc");
/// # Ok::<(), vercel_oidc::Error>(())
/// ```
pub fn bearer_token(headers: &http::HeaderMap) -> Result<Token> {
    let invalid = |why: &'static str| Error::Verification(why.into());
    let header = headers
        .get(http::header::AUTHORIZATION)
        .ok_or_else(|| invalid("the request has no Authorization header"))?
        .to_str()
        .map_err(|_| invalid("the Authorization header is not text"))?;
    let mut parts = header.trim().splitn(2, char::is_whitespace);
    match (parts.next(), parts.next().map(str::trim)) {
        (Some(scheme), Some(token))
            if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() =>
        {
            Ok(Token::from(token))
        }
        (Some(scheme), _) if scheme.eq_ignore_ascii_case("bearer") => Err(invalid(
            "the Authorization header has an empty bearer credential",
        )),
        _ => Err(invalid(
            "the Authorization header is not a bearer credential",
        )),
    }
}

impl OidcClient {
    /// Verifies a token this process received, and returns its claims.
    ///
    /// By default the token must be for this deployment's project
    /// (`VERCEL_PROJECT_ID`) and environment (`VERCEL_TARGET_ENV`, else
    /// `VERCEL_ENV`); verification fails before any request when either is
    /// unknown.
    ///
    /// ```no_run
    /// # async fn run(oidc: vercel_oidc::OidcClient, headers: http::HeaderMap) -> vercel_oidc::Result<()> {
    /// let token = vercel_oidc::bearer_token(&headers)?;
    /// let claims = oidc.verify(token).owner_id("team_1").await?;
    /// # Ok(()) }
    /// ```
    #[cfg_attr(docsrs, doc(cfg(feature = "verify")))]
    pub fn verify(&self, token: impl Into<Token>) -> VerifyRequest {
        VerifyRequest {
            client: self.clone(),
            token: token.into(),
            project_id: None,
            environment: None,
            owner_id: None,
            audience: Vec::new(),
            leeway: DEFAULT_LEEWAY,
            issuer: Issuer::Oidc,
        }
    }

    /// Verifies a token's signature, issuer and time claims, and returns a
    /// stable digest of the identity it names, the same for every token
    /// issued to that identity. Safe to log; **not** an authorization check
    /// (use [`verify`](Self::verify) for that).
    ///
    /// The digest is the SHA-256 of canonical JSON over `aud` (sorted),
    /// `environment`, `iss`, `owner_id`, `project_id` and `sub`, so it matches
    /// the one other Vercel SDKs compute.
    #[cfg_attr(docsrs, doc(cfg(feature = "verify")))]
    pub fn identity(&self, token: impl Into<Token>) -> IdentityRequest {
        IdentityRequest {
            client: self.clone(),
            token: token.into(),
            leeway: DEFAULT_LEEWAY,
            issuer: Issuer::Oidc,
        }
    }

    /// Checks the signature, issuer and time claims.
    async fn verified(&self, token: &Token, leeway: Duration, issuer: Issuer) -> Result<Verified> {
        let fail = |why: String| Error::Verification(why.into());
        let mut parts = token.expose().split('.');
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
        let http = self.inner.http.client()?;
        let key = self
            .inner
            .jwks
            .key(&http, kid)
            .await?
            .ok_or_else(|| fail(format!("no signing key matches kid `{kid}`")))?;
        let signed = token
            .expose()
            .rsplit_once('.')
            .map_or("", |(signed, _)| signed);
        if !crate::crypto::verify_rs256(&key.n, &key.e, signed.as_bytes(), &signature) {
            return Err(fail("the signature does not verify".to_owned()));
        }
        // Only now is the payload read.
        let raw: Map<String, Value> = decode(payload)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| fail("the payload is not a JSON object".to_owned()))?;
        let claims = Claims::from_map(raw.clone());
        let now = SystemTime::now();
        let late = now.checked_sub(leeway).unwrap_or(now);
        let early = now.checked_add(leeway).unwrap_or(now);
        match claims.expires_at() {
            None => return Err(fail("the token has no `exp`".to_owned())),
            Some(exp) if exp <= late => return Err(fail("the token has expired".to_owned())),
            Some(_) => {}
        }
        if claims.not_before().is_some_and(|nbf| nbf > early) {
            return Err(fail("the token is not valid yet (`nbf`)".to_owned()));
        }
        if claims.issued_at().is_some_and(|iat| iat > early) {
            return Err(fail(
                "the token was issued in the future (`iat`)".to_owned(),
            ));
        }
        match claims.issuer() {
            Some(iss) if issuer.accepts(iss) => {}
            Some(iss) => {
                return Err(fail(format!(
                    "the issuer `{iss}` is not {} or one of its team issuers",
                    issuer.root()
                )));
            }
            None => return Err(fail("the token has no `iss`".to_owned())),
        }
        Ok(Verified { claims, raw })
    }
}

struct Verified {
    claims: Claims,
    raw: Map<String, Value>,
}

/// Verifies a token. Created by [`OidcClient::verify`]; set expectations,
/// then `.await` it for the verified [`Claims`].
#[must_use = "requests do nothing until awaited"]
pub struct VerifyRequest {
    client: OidcClient,
    token: Token,
    project_id: Option<Expect>,
    environment: Option<Expect>,
    owner_id: Option<String>,
    audience: Vec<String>,
    leeway: Duration,
    issuer: Issuer,
}

impl fmt::Debug for VerifyRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifyRequest")
            .field("project_id", &self.project_id)
            .field("environment", &self.environment)
            .field("owner_id", &self.owner_id)
            .field("audience", &self.audience)
            .finish_non_exhaustive()
    }
}

impl VerifyRequest {
    /// The expected `project_id` (default `VERCEL_PROJECT_ID`).
    pub fn project_id(mut self, expected: impl Into<Expect>) -> Self {
        self.project_id = Some(expected.into());
        self
    }

    /// The expected `environment` (default `VERCEL_TARGET_ENV`, else
    /// `VERCEL_ENV`).
    pub fn environment(mut self, expected: impl Into<Expect>) -> Self {
        self.environment = Some(expected.into());
        self
    }

    /// The expected `owner_id` (team or user id).
    pub fn owner_id(mut self, expected: impl Into<String>) -> Self {
        self.owner_id = Some(expected.into());
        self
    }

    /// An accepted audience; the token's `aud` must contain one of those
    /// given.
    pub fn audience(mut self, audience: impl Into<String>) -> Self {
        self.audience.push(audience.into());
        self
    }

    /// Clock-skew allowance for `exp`, `nbf` and `iat` (default 60 s).
    pub fn leeway(mut self, leeway: Duration) -> Self {
        self.leeway = leeway;
        self
    }

    /// The issuer family to accept (default [`Issuer::Oidc`]).
    pub fn issuer(mut self, issuer: Issuer) -> Self {
        self.issuer = issuer;
        self
    }

    /// Verifies the token.
    pub async fn send(self) -> Result<Claims> {
        let fail = |why: String| Error::Verification(why.into());
        let env = &self.client.inner.env;
        let project = self
            .project_id
            .or_else(|| env.project_id.clone().map(Expect::from))
            .ok_or_else(|| {
                fail(
                    "the expected project is unknown: pass `project_id` or set VERCEL_PROJECT_ID"
                        .to_owned(),
                )
            })?;
        let environment = self
            .environment
            .or_else(|| env.target_env.clone().map(Expect::from))
            .ok_or_else(|| {
                fail("the expected environment is unknown: pass `environment` or set VERCEL_TARGET_ENV or VERCEL_ENV".to_owned())
            })?;
        if project == Expect::Any && self.owner_id.is_none() && self.audience.is_empty() {
            return Err(fail(
                "any project is accepted only with an expected owner or audience".to_owned(),
            ));
        }
        let Verified { claims, .. } = self
            .client
            .verified(&self.token, self.leeway, self.issuer)
            .await?;
        if !self.audience.is_empty()
            && !claims
                .audience()
                .iter()
                .any(|aud| self.audience.contains(aud))
        {
            return Err(fail(
                "the token's audience is not an expected one".to_owned(),
            ));
        }
        if !environment.matches(claims.environment()) {
            return Err(fail(format!(
                "the environment {:?} is not the expected one",
                claims.environment()
            )));
        }
        if !project.matches(claims.project_id()) {
            return Err(fail(format!(
                "the project {:?} is not the expected one",
                claims.project_id()
            )));
        }
        if let Some(owner) = &self.owner_id
            && claims.owner_id() != Some(owner.as_str())
        {
            return Err(fail(format!(
                "the owner {:?} is not the expected one",
                claims.owner_id()
            )));
        }
        Ok(claims)
    }
}

impl IntoFuture for VerifyRequest {
    type Output = Result<Claims>;
    type IntoFuture = BoxFuture<'static, Result<Claims>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

/// Derives a token's identity. Created by [`OidcClient::identity`].
#[must_use = "requests do nothing until awaited"]
pub struct IdentityRequest {
    client: OidcClient,
    token: Token,
    leeway: Duration,
    issuer: Issuer,
}

impl fmt::Debug for IdentityRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IdentityRequest")
            .field("leeway", &self.leeway)
            .finish_non_exhaustive()
    }
}

impl IdentityRequest {
    /// Clock-skew allowance for `exp`, `nbf` and `iat` (default 60 s).
    pub fn leeway(mut self, leeway: Duration) -> Self {
        self.leeway = leeway;
        self
    }

    /// The issuer family to accept (default [`Issuer::Oidc`]).
    pub fn issuer(mut self, issuer: Issuer) -> Self {
        self.issuer = issuer;
        self
    }

    /// Verifies the token and derives the identity: a lowercase hex digest.
    pub async fn send(self) -> Result<String> {
        let Verified { raw, .. } = self
            .client
            .verified(&self.token, self.leeway, self.issuer)
            .await?;
        identity(&raw)
    }
}

impl IntoFuture for IdentityRequest {
    type Output = Result<String>;
    type IntoFuture = BoxFuture<'static, Result<String>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

/// The identity digest of verified claims.
fn identity(raw: &Map<String, Value>) -> Result<String> {
    if !raw
        .get("sub")
        .and_then(Value::as_str)
        .is_some_and(|sub| !sub.is_empty())
    {
        return Err(Error::Verification("the token has no `sub`".into()));
    }
    let mut audience: Vec<String> = match raw.get("aud") {
        Some(Value::String(aud)) => vec![aud.clone()],
        Some(Value::Array(auds)) => auds.iter().map(python_str).collect(),
        _ => Vec::new(),
    };
    audience.sort();
    let mut fields: Vec<(&str, Value)> = ["iss", "sub", "owner_id", "project_id", "environment"]
        .into_iter()
        .map(|name| (name, raw.get(name).cloned().unwrap_or(Value::Null)))
        .collect();
    fields.push(("aud", Value::from(audience)));
    fields.sort_by(|a, b| a.0.cmp(b.0));
    let mut json = String::from("{");
    for (index, (name, value)) in fields.iter().enumerate() {
        if index > 0 {
            json.push(',');
        }
        write_canonical(&mut json, &Value::from(*name));
        json.push(':');
        write_canonical(&mut json, value);
    }
    json.push('}');
    Ok(crate::crypto::sha256_hex(json.as_bytes()))
}

/// An audience entry as text, as the reference implementation converts it.
fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        other => other.to_string(),
    }
}

/// Compact JSON with sorted keys and every non-ASCII character escaped as
/// `\uXXXX`, the canonical form identity digests are computed over.
fn write_canonical(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => {
            out.push('"');
            for unit in text.encode_utf16() {
                match unit {
                    0x22 => out.push_str("\\\""),
                    0x5c => out.push_str("\\\\"),
                    0x0a => out.push_str("\\n"),
                    0x0d => out.push_str("\\r"),
                    0x09 => out.push_str("\\t"),
                    0x08 => out.push_str("\\b"),
                    0x0c => out.push_str("\\f"),
                    0x20..=0x7e => out.push(char::from(unit as u8)),
                    _ => out.push_str(&format!("\\u{unit:04x}")),
                }
            }
            out.push('"');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            out.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(out, &Value::from(key.as_str()));
                out.push(':');
                write_canonical(out, item);
            }
            out.push('}');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issuers_are_pinned_to_their_family() {
        assert!(Issuer::Oidc.accepts("https://oidc.vercel.com"));
        assert!(Issuer::Oidc.accepts("https://oidc.vercel.com/acme"));
        for bad in [
            "https://oidc.vercel.com.evil.example",
            "https://oidc.vercel.com/",
            "https://oidc.vercel.com/acme/extra",
            "https://oidc.vercel.com/a?b",
            "https://passport.vercel.com/acme",
        ] {
            assert!(!Issuer::Oidc.accepts(bad), "{bad}");
        }
        assert!(Issuer::Passport.accepts("https://passport.vercel.com/acme"));
    }

    #[test]
    fn canonical_json_escapes_like_the_reference() {
        let mut out = String::new();
        write_canonical(&mut out, &Value::from("a\"\\\n\u{7f}é😀\u{1}"));
        assert_eq!(out, r#""a\"\\\n\u007f\u00e9\ud83d\ude00\u0001""#);
    }

    #[test]
    fn bearer_tokens_are_extracted_strictly() {
        let headers = |value: &str| {
            let mut headers = http::HeaderMap::new();
            headers.insert(http::header::AUTHORIZATION, value.parse().unwrap());
            headers
        };
        assert_eq!(
            bearer_token(&headers("Bearer abc")).unwrap().expose(),
            "abc"
        );
        assert_eq!(
            bearer_token(&headers("BEARER\tabc ")).unwrap().expose(),
            "abc"
        );
        assert!(bearer_token(&headers("Bearer ")).is_err());
        assert!(bearer_token(&headers("Basic abc")).is_err());
        assert!(bearer_token(&http::HeaderMap::new()).is_err());
    }
}
