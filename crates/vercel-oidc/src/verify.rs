//! Verifying Vercel OIDC tokens this process receives (feature `verify`),
//! built on vercel-jwt:
//! - vercel-jwt checks the RS256 signature against the key Vercel publishes
//!   under the token's `kid`, the time claims, the audience, and the issuer,
//!   pinned here to Vercel's OIDC issuer and its team issuers; Passport
//!   tokens, signed with the same key, are rejected.
//! - Expectations are resolved before any network request, and verification
//!   fails closed when the expected audience, project or environment is
//!   unknown.

use std::fmt;
use std::future::IntoFuture;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Map, Value};
use vercel_core::Token;
use vercel_core::token::BoxFuture;
use vercel_jwt::{Expect, Issuer, Validation, Verifier};

use crate::{Claims, Error, OidcClient, Result};

const DEFAULT_LEEWAY: Duration = Duration::from_secs(60);

/// The issuer of Vercel OIDC tokens; team issuers are `<ISSUER>/<team>`.
///
/// Passport tokens are signed with the same key but are not accepted: telling
/// them apart takes more than the issuer (`typ` and their own claims).
const ISSUER: &str = "https://oidc.vercel.com";

/// The verifier for Vercel's keys at `<oidc_url>/.well-known/jwks`, beside
/// the issuer's `token_url` (`<oidc_url>/~token`). A custom `oidc_url` moves
/// the keys, never the accepted issuers.
pub(crate) fn verifier(http: &reqwest::Client, token_url: &str) -> Result<Verifier> {
    let invalid = || vercel_core::Error::config(format!("invalid Vercel OIDC URL: {token_url}"));
    let mut jwks_url = reqwest::Url::parse(token_url).map_err(|_| invalid())?;
    jwks_url
        .path_segments_mut()
        .map_err(|_| invalid())?
        .pop()
        .extend([".well-known", "jwks"]);
    let mut builder = Verifier::builder(http.clone(), jwks_url, Issuer::scoped(ISSUER));
    if let Ok(user_agent) = vercel_core::http::user_agent("oidc", env!("CARGO_PKG_VERSION")).parse()
    {
        builder = builder.user_agent(user_agent);
    }
    Ok(builder.build())
}

impl From<vercel_jwt::Error> for Error {
    fn from(err: vercel_jwt::Error) -> Self {
        match err {
            vercel_jwt::Error::KeysUnavailable(why) => Self::KeysUnavailable(why),
            vercel_jwt::Error::Verification(why) => Self::Verification(why),
            other => Self::Verification(other.to_string().into()),
        }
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
    /// By default the token must be for this deployment's team, project and
    /// environment, read from the client's context: its audience must be
    /// `https://vercel.com/<team>`, the team (`owner`) named by the context's
    /// own OIDC token, and its `project_id` and `environment` must be
    /// `VERCEL_PROJECT_ID` and `VERCEL_TARGET_ENV` (else `VERCEL_ENV`). The
    /// audience is what keeps a token sent to another service from being
    /// replayed to this one. Verification fails before any key is fetched
    /// when the audience, project or environment is neither given nor known.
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
            audience: None,
            leeway: DEFAULT_LEEWAY,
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
        }
    }

    /// `https://vercel.com/<owner>` from the context's own OIDC token, read
    /// without verifying it: it is this deployment's credential, and the
    /// fixed prefix keeps the default to audiences Vercel mints for teams.
    /// Without an own token, or one naming no `owner`, the audience is
    /// unknown (`Verification`); a lookup that failed for now is `Core`.
    async fn own_audience(&self) -> Result<Expect> {
        let unknown = |why: String| {
            Error::Verification(
                format!("the expected audience is unknown: pass `audience`, or `Expect::Any` to accept any ({why})").into(),
            )
        };
        let token = match self.context.oidc_token().send().await {
            Ok(token) => token,
            Err(err) if err.is_missing_credentials() => {
                return Err(unknown(format!(
                    "no OIDC token of this deployment's to derive it from: {err}"
                )));
            }
            Err(err) => return Err(err.into()),
        };
        let owner = unverified_claims(&token)
            .and_then(|claims| claims.get("owner")?.as_str().map(str::to_owned))
            .filter(|owner| !owner.is_empty())
            .ok_or_else(|| unknown("this deployment's OIDC token names no `owner`".to_owned()))?;
        Ok(Expect::from(format!("https://vercel.com/{owner}")))
    }

    // @lat: [[oidc#Verification]]
    /// Checks the signature, time claims, issuer and audience.
    async fn verified(
        &self,
        token: &Token,
        audience: Expect,
        leeway: Duration,
    ) -> Result<Verified> {
        let validation = Validation::new(audience).leeway(leeway);
        let raw = self.verifier.verify(token.expose(), &validation).await?;
        Ok(Verified {
            claims: Claims::from_map(raw.clone()),
            raw,
        })
    }
}

/// A JWT's payload, without verifying it.
fn unverified_claims(token: &Token) -> Option<Map<String, Value>> {
    let payload = token.expose().split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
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
    audience: Option<Expect>,
    leeway: Duration,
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
    /// The expected `project_id` (default the context's `VERCEL_PROJECT_ID`).
    /// [`Expect::Any`] only together with an expected owner or a specific
    /// audience given with [`audience`](Self::audience) (not the default),
    /// so a token from any Vercel project cannot pass.
    pub fn project_id(mut self, expected: impl Into<Expect>) -> Self {
        self.project_id = Some(expected.into());
        self
    }

    /// The expected `environment` (default the context's
    /// `VERCEL_TARGET_ENV`, else `VERCEL_ENV`).
    pub fn environment(mut self, expected: impl Into<Expect>) -> Self {
        self.environment = Some(expected.into());
        self
    }

    /// The expected `owner_id` (team or user id).
    pub fn owner_id(mut self, expected: impl Into<String>) -> Self {
        self.owner_id = Some(expected.into());
        self
    }

    /// The expected audience: the token's `aud` must contain one of the
    /// values. [`Expect::Any`] opts out. Default `https://vercel.com/<team>`,
    /// the team named by the context's own OIDC token: the audience of
    /// tokens Vercel mints for this team's deployments.
    pub fn audience(mut self, expected: impl Into<Expect>) -> Self {
        self.audience = Some(expected.into());
        self
    }

    /// Clock-skew allowance for `exp`, `nbf` and `iat` (default 60 s).
    pub fn leeway(mut self, leeway: Duration) -> Self {
        self.leeway = leeway;
        self
    }

    /// Verifies the token.
    pub async fn send(self) -> Result<Claims> {
        let fail = |why: String| Error::Verification(why.into());
        let env = self.client.context.env();
        let project = self
            .project_id
            .or_else(|| env.get("VERCEL_PROJECT_ID").map(Expect::from))
            .ok_or_else(|| {
                fail(
                    "the expected project is unknown: pass `project_id` or set VERCEL_PROJECT_ID"
                        .to_owned(),
                )
            })?;
        let environment = self
            .environment
            .or_else(|| {
                env.get("VERCEL_TARGET_ENV")
                    .or_else(|| env.get("VERCEL_ENV"))
                    .map(Expect::from)
            })
            .ok_or_else(|| {
                fail("the expected environment is unknown: pass `environment` or set VERCEL_TARGET_ENV or VERCEL_ENV".to_owned())
            })?;
        // A default audience does not count: it comes from an unverified token.
        if project == Expect::Any
            && self.owner_id.is_none()
            && !matches!(self.audience, Some(Expect::OneOf(_)))
        {
            return Err(fail(
                "any project is accepted only with an expected owner or a given audience"
                    .to_owned(),
            ));
        }
        let audience = match self.audience {
            Some(audience) => audience,
            None => self.client.own_audience().await?,
        };
        let Verified { claims, .. } = self
            .client
            .verified(&self.token, audience, self.leeway)
            .await?;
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

    /// Verifies the token and derives the identity: a lowercase hex digest.
    pub async fn send(self) -> Result<String> {
        let Verified { raw, .. } = self
            .client
            .verified(&self.token, Expect::Any, self.leeway)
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
