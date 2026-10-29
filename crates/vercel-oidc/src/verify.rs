//! Verifying incoming Vercel OIDC tokens.
//!
//! Verification is deliberately narrow, because JWT vulnerabilities are
//! almost always algorithm or key confusion:
//!
//! - `RS256` is the only algorithm. The token's `alg` is checked, never used
//!   to choose a verifier, so `none` and HMAC confusion cannot happen.
//! - Keys are RSA public keys selected by `kid` from the configured key set;
//!   an unknown `kid` is rejected and no other key is tried.
//! - The issuer is pinned to Vercel's OIDC service, root or team-scoped.
//! - Claims are read only after the signature verifies, and verification
//!   fails closed: an expectation that cannot be determined rejects every
//!   token, before any network request.

use std::fmt;
use std::future::IntoFuture;
use std::time::Duration;

use http::HeaderMap;
use serde::Deserialize;
use vercel_core::Token;
use vercel_core::token::BoxFuture;

use crate::client::{Inner, OidcClient};
use crate::jwt::{self, Claims, Parts};
use crate::{Error, Result, crypto};

/// What a claim must be.
///
/// Converts from a string (exact match) or a list of strings (any of them).
/// There is no wildcard string: `"*"` is matched literally; use
/// [`Expect::Any`].
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Expect {
    /// Any value, including none. For the project, verification then also
    /// requires an [owner](VerifyRequest::owner_id) or an
    /// [audience](VerifyRequest::audience), so a token of *some* project is
    /// never enough.
    Any,
    /// Exactly this value.
    Exact(String),
    /// One of these values.
    OneOf(Vec<String>),
}

impl Expect {
    fn matches(&self, actual: Option<&str>) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(expected) => actual == Some(expected.as_str()),
            Self::OneOf(expected) => {
                actual.is_some_and(|actual| expected.iter().any(|e| e == actual))
            }
        }
    }

    /// An expectation that can never match counts as undetermined.
    fn is_determined(&self) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(expected) => !expected.is_empty(),
            Self::OneOf(expected) => expected.iter().any(|e| !e.is_empty()),
        }
    }
}

impl fmt::Debug for Expect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Any => f.write_str("Any"),
            Self::Exact(value) => write!(f, "{value:?}"),
            Self::OneOf(values) => write!(f, "one of {values:?}"),
        }
    }
}

impl fmt::Display for Expect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Any => f.write_str("any value"),
            Self::Exact(value) => write!(f, "{value:?}"),
            Self::OneOf(values) => {
                f.write_str("one of: ")?;
                for (i, value) in values.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{value:?}")?;
                }
                Ok(())
            }
        }
    }
}

impl From<&str> for Expect {
    fn from(value: &str) -> Self {
        Self::Exact(value.to_owned())
    }
}

impl From<String> for Expect {
    fn from(value: String) -> Self {
        Self::Exact(value)
    }
}

impl From<Vec<String>> for Expect {
    fn from(values: Vec<String>) -> Self {
        Self::OneOf(values)
    }
}

impl From<&[&str]> for Expect {
    fn from(values: &[&str]) -> Self {
        Self::OneOf(values.iter().map(|value| (*value).to_owned()).collect())
    }
}

impl<const N: usize> From<[&str; N]> for Expect {
    fn from(values: [&str; N]) -> Self {
        Self::from(&values[..])
    }
}

/// Verifies an incoming token. Created by [`OidcClient::verify`].
///
/// Checks, in order:
///
/// 1. The expected project and environment are determined: set here, on the
///    client, or from `VERCEL_PROJECT_ID` and `VERCEL_TARGET_ENV`/`VERCEL_ENV`.
///    Otherwise every token is rejected without a request.
/// 2. The token is an `RS256` JWS with a `kid`, signed by that key from
///    Vercel's key set.
/// 3. `exp` has not passed, and `nbf` and `iat` are not in the future, within
///    the [leeway](Self::leeway).
/// 4. `iss` is `https://oidc.vercel.com` or `https://oidc.vercel.com/<team>`.
/// 5. `aud` includes one of the [audiences](Self::audience), if any are set.
/// 6. `environment`, `project_id` and (if set) `owner_id` match.
///
/// ```no_run
/// # async fn run(oidc: vercel_oidc::OidcClient, headers: http::HeaderMap) -> vercel_oidc::Result<()> {
/// use vercel_oidc::{Expect, bearer_token};
///
/// let claims = oidc
///     .verify(bearer_token(&headers)?)
///     .environment(["production", "preview"])
///     .send()
///     .await?;
/// println!("request from {}", claims.sub);
/// # Ok(()) }
/// ```
#[must_use = "requests do nothing until sent"]
pub struct VerifyRequest {
    client: OidcClient,
    token: Token,
    project_id: Option<Expect>,
    environment: Option<Expect>,
    owner_id: Option<String>,
    audience: Vec<String>,
    leeway: Option<Duration>,
}

impl VerifyRequest {
    pub(crate) fn new(client: OidcClient, token: Token) -> Self {
        Self {
            client,
            token,
            project_id: None,
            environment: None,
            owner_id: None,
            audience: Vec::new(),
            leeway: None,
        }
    }

    /// The expected `project_id`, overriding the client's.
    pub fn project_id(mut self, expect: impl Into<Expect>) -> Self {
        self.project_id = Some(expect.into());
        self
    }

    /// The expected `environment`, overriding the client's.
    pub fn environment(mut self, expect: impl Into<Expect>) -> Self {
        self.environment = Some(expect.into());
        self
    }

    /// The expected `owner_id` (team or user id). Unchecked when unset.
    pub fn owner_id(mut self, owner_id: impl Into<String>) -> Self {
        self.owner_id = Some(owner_id.into());
        self
    }

    /// Requires `aud` to include `audience`. Calling it again adds
    /// alternatives: any one of them is enough.
    pub fn audience(mut self, audience: impl Into<String>) -> Self {
        self.audience.push(audience.into());
        self
    }

    /// Clock-skew allowance, overriding the client's.
    pub fn leeway(mut self, leeway: Duration) -> Self {
        self.leeway = Some(leeway);
        self
    }

    /// Verifies the token and returns its claims.
    pub async fn send(self) -> Result<Claims> {
        let inner = &self.client.inner;
        let project = self.project_id.or_else(|| inner.expected_project.clone());
        let environment = self
            .environment
            .or_else(|| inner.expected_environment.clone());
        let project = project.filter(Expect::is_determined).ok_or_else(|| {
            Error::verification(
                "the expected project could not be determined; set it or VERCEL_PROJECT_ID",
            )
        })?;
        let environment = environment.filter(Expect::is_determined).ok_or_else(|| {
            Error::verification(
                "the expected environment could not be determined; set it or \
                 VERCEL_TARGET_ENV or VERCEL_ENV",
            )
        })?;
        if project == Expect::Any && self.owner_id.is_none() && self.audience.is_empty() {
            return Err(Error::verification(
                "any project is accepted only together with an expected owner or audience",
            ));
        }

        let leeway = self.leeway.unwrap_or(inner.leeway);
        let claims = verified_claims(inner, self.token.expose(), &self.audience, leeway).await?;

        check("environment", claims.environment.as_deref(), &environment)?;
        check("project_id", claims.project_id.as_deref(), &project)?;
        if let Some(owner) = &self.owner_id {
            check(
                "owner_id",
                claims.owner_id.as_deref(),
                &Expect::Exact(owner.clone()),
            )?;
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

impl fmt::Debug for VerifyRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifyRequest")
            .field("token", &self.token)
            .field("project_id", &self.project_id)
            .field("environment", &self.environment)
            .field("owner_id", &self.owner_id)
            .field("audience", &self.audience)
            .field("leeway", &self.leeway)
            .finish_non_exhaustive()
    }
}

fn check(claim: &str, actual: Option<&str>, expected: &Expect) -> Result<()> {
    if expected.matches(actual) {
        return Ok(());
    }
    Err(Error::verification(format!(
        "token {claim} {} does not match the expected {expected}",
        actual.map_or_else(|| "(none)".to_owned(), |actual| format!("{actual:?}"))
    )))
}

#[derive(Deserialize)]
struct Header {
    alg: Option<String>,
    kid: Option<String>,
    crit: Option<serde_json::Value>,
}

// @lat: [[oidc#Verification]]
/// Verifies signature, time claims, issuer and audience; returns the claims.
pub(crate) async fn verified_claims(
    inner: &Inner,
    token: &str,
    audience: &[String],
    leeway: Duration,
) -> Result<Claims> {
    let parts = Parts::split(token)?;
    let header: Header = serde_json::from_slice(&parts.header()?)
        .map_err(|_| Error::verification("token header is not readable"))?;
    if header.alg.as_deref() != Some("RS256") {
        return Err(Error::verification(format!(
            "token algorithm {:?} is not RS256",
            header.alg.unwrap_or_default()
        )));
    }
    if header.crit.is_some() {
        return Err(Error::verification(
            "token has unsupported critical headers",
        ));
    }
    let kid = header
        .kid
        .filter(|kid| !kid.is_empty())
        .ok_or_else(|| Error::verification("token has no 'kid' header"))?;

    let key = inner.jwks.key(inner, &kid).await?;
    let signature = parts.signature()?;
    if !crypto::verify_rs256(&key.n, &key.e, &parts.signing_input(), &signature) {
        return Err(Error::verification("token signature does not verify"));
    }

    let claims: Claims = serde_json::from_slice(&parts.payload()?)
        .map_err(|err| Error::verification(format!("token claims are malformed: {err}")))?;
    check_times(&claims, jwt::now().as_secs(), leeway.as_secs())?;
    check_issuer(&claims.iss)?;
    if !audience.is_empty() && !claims.aud.iter().any(|aud| audience.contains(aud)) {
        return Err(Error::verification(format!(
            "token audience {:?} does not include any of {audience:?}",
            claims.aud
        )));
    }
    Ok(claims)
}

fn check_times(claims: &Claims, now: u64, leeway: u64) -> Result<()> {
    if now >= claims.exp.saturating_add(leeway) {
        return Err(Error::verification("token has expired"));
    }
    if claims
        .nbf
        .is_some_and(|nbf| nbf > now.saturating_add(leeway))
    {
        return Err(Error::verification("token is not valid yet"));
    }
    if claims
        .iat
        .is_some_and(|iat| iat > now.saturating_add(leeway))
    {
        return Err(Error::verification("token was issued in the future"));
    }
    Ok(())
}

/// The root issuer or a team-scoped one under it. The separator must be `/`
/// and the team a plain slug, so lookalike hosts, extra path segments and
/// queries cannot match.
fn check_issuer(issuer: &str) -> Result<()> {
    let accepted = issuer == OidcClient::ISSUER
        || issuer
            .strip_prefix(OidcClient::ISSUER)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|team| {
                !team.is_empty()
                    && team
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
            });
    if accepted {
        Ok(())
    } else {
        Err(Error::verification(format!(
            "token issuer {issuer:?} is not {} or a team-scoped issuer under it",
            OidcClient::ISSUER
        )))
    }
}

/// The bearer token of a request's `Authorization` header.
///
/// The scheme is case-insensitive, any whitespace may separate it from the
/// token, and surrounding whitespace is ignored.
///
/// ```
/// let mut headers = http::HeaderMap::new();
/// headers.insert("authorization", "Bearer eyJ.abc.def".parse().unwrap());
/// assert_eq!(vercel_oidc::bearer_token(&headers).unwrap(), "eyJ.abc.def");
/// ```
pub fn bearer_token(headers: &HeaderMap) -> Result<&str> {
    let header = headers
        .get(http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::verification("request has no Authorization header"))?;
    let (scheme, token) = header
        .split_once(char::is_whitespace)
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .ok_or_else(|| Error::verification("Authorization header is not a bearer credential"))?;
    let token = token.trim();
    if token.is_empty() || scheme.is_empty() {
        return Err(Error::verification(
            "Authorization header has an empty bearer credential",
        ));
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(value: &'static str) -> HeaderMap {
        let mut map = HeaderMap::new();
        map.insert(http::header::AUTHORIZATION, value.parse().unwrap());
        map
    }

    // @lat: [[tests#vercel-oidc#Bearer tokens are parsed strictly]]
    #[test]
    fn bearer_tokens() {
        assert_eq!(bearer_token(&headers("Bearer abc")).unwrap(), "abc");
        assert_eq!(bearer_token(&headers("bearer   abc  ")).unwrap(), "abc");
        assert_eq!(bearer_token(&headers("BEARER\tabc")).unwrap(), "abc");
        for bad in ["Basic abc", "Bearer", "Bearer   ", "abc", "Bearerabc"] {
            assert!(
                bearer_token(&headers(bad)).unwrap_err().is_verification(),
                "{bad}"
            );
        }
        assert!(bearer_token(&HeaderMap::new()).is_err());
    }

    // @lat: [[tests#vercel-oidc#The issuer is pinned]]
    #[test]
    fn issuers() {
        for ok in [
            "https://oidc.vercel.com",
            "https://oidc.vercel.com/acme-inc_1",
        ] {
            assert!(check_issuer(ok).is_ok(), "{ok}");
        }
        for bad in [
            "https://oidc.vercel.com.evil.example",
            "https://oidc.vercel.com/",
            "https://oidc.vercel.com/acme/extra",
            "https://oidc.vercel.com/acme?x=1",
            "https://oidc.vercel.com/../evil",
            "http://oidc.vercel.com",
            "https://evil.example/https://oidc.vercel.com",
        ] {
            assert!(check_issuer(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn time_claims_use_leeway() {
        let mut claims = Claims::new("i", "s", 1000);
        assert!(check_times(&claims, 999, 0).is_ok());
        assert!(check_times(&claims, 1000, 0).is_err());
        assert!(check_times(&claims, 1050, 60).is_ok());
        claims.nbf = Some(1100);
        assert!(check_times(&claims, 999, 60).is_err());
        claims.nbf = Some(1050);
        assert!(check_times(&claims, 999, 60).is_ok());
        claims.iat = Some(2000);
        assert!(check_times(&claims, 999, 60).is_err());
    }

    #[test]
    fn expectations() {
        assert!(Expect::from("prj").matches(Some("prj")));
        assert!(!Expect::from("prj").matches(None));
        assert!(!Expect::from("*").matches(Some("prj")));
        assert!(Expect::from(["a", "b"]).matches(Some("b")));
        assert!(Expect::Any.matches(None));
        assert!(!Expect::from("").is_determined());
        assert!(!Expect::OneOf(Vec::new()).is_determined());
        assert_eq!(Expect::from(["a", "b"]).to_string(), r#"one of: "a", "b""#);
    }
}
