//! The stable identity a token names.

use std::fmt;
use std::fmt::Write as _;
use std::future::IntoFuture;
use std::time::Duration;

use vercel_core::Token;
use vercel_core::token::BoxFuture;

use crate::client::OidcClient;
use crate::jwt::Claims;
use crate::verify::verified_claims;
use crate::{Error, Result, crypto};

/// Resolves the identity a token names. Created by [`OidcClient::identity`].
///
/// A deployment identity is issued a new token whenever the previous one nears
/// expiry, so the token itself is no key for identity-scoped state; every
/// token of one identity yields the same [`Identity`].
///
/// The signature, issuer and time claims are verified first. This is **not**
/// an authorization check: the project, environment, owner and audience are
/// not compared with anything. Use [`OidcClient::verify`] to decide whether a
/// request is allowed.
#[derive(Debug)]
#[must_use = "requests do nothing until sent"]
pub struct IdentityRequest {
    client: OidcClient,
    token: Token,
    leeway: Option<Duration>,
}

impl IdentityRequest {
    pub(crate) fn new(client: OidcClient, token: Token) -> Self {
        Self {
            client,
            token,
            leeway: None,
        }
    }

    /// Clock-skew allowance, overriding the client's.
    pub fn leeway(mut self, leeway: Duration) -> Self {
        self.leeway = Some(leeway);
        self
    }

    /// Verifies the token and returns its identity.
    pub async fn send(self) -> Result<Identity> {
        let inner = &self.client.inner;
        let leeway = self.leeway.unwrap_or(inner.leeway);
        let claims = verified_claims(inner, self.token.expose(), &[], leeway).await?;
        Identity::from_claims(&claims)
    }
}

impl IntoFuture for IdentityRequest {
    type Output = Result<Identity>;
    type IntoFuture = BoxFuture<'static, Result<Identity>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

/// An opaque, stable digest of the identity claims of a token: `iss`, `sub`,
/// `owner_id`, `project_id`, `environment` and the set of audiences.
///
/// It carries no credential and is safe to log. The digest is lower-case hex
/// SHA-256 over those claims as compact JSON with sorted keys and ASCII-only
/// escapes, so other implementations can reproduce it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Identity(String);

impl Identity {
    /// The hex digest.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    // @lat: [[oidc#Identity]]
    /// The identity of already verified claims.
    pub fn from_claims(claims: &Claims) -> Result<Self> {
        if claims.sub.is_empty() {
            return Err(Error::verification("token has no 'sub' claim"));
        }
        let mut audiences: Vec<&str> = claims.aud.iter().map(String::as_str).collect();
        // Audience order is not part of the identity.
        audiences.sort_unstable();

        let mut json = String::from("{\"aud\":[");
        for (i, aud) in audiences.iter().enumerate() {
            if i > 0 {
                json.push(',');
            }
            push_json_string(&mut json, aud);
        }
        json.push(']');
        let fields = [
            ("environment", claims.environment.as_deref()),
            ("iss", Some(claims.iss.as_str())),
            ("owner_id", claims.owner_id.as_deref()),
            ("project_id", claims.project_id.as_deref()),
            ("sub", Some(claims.sub.as_str())),
        ];
        for (name, value) in fields {
            json.push_str(",\"");
            json.push_str(name);
            json.push_str("\":");
            match value {
                Some(value) => push_json_string(&mut json, value),
                None => json.push_str("null"),
            }
        }
        json.push('}');
        Ok(Self(crypto::sha256_hex(json.as_bytes())))
    }
}

impl fmt::Display for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for Identity {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// A JSON string with every non-ASCII character escaped as `\uXXXX` (UTF-16
/// surrogate pairs above the BMP), the canonical form the digest is defined
/// over.
fn push_json_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            ' '..='~' => out.push(ch),
            _ => {
                let mut units = [0u16; 2];
                for unit in ch.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims() -> Claims {
        let mut claims = Claims::new(
            "https://oidc.vercel.com/acme",
            "owner:acme:project:web:environment:production",
            1_900_000_000,
        );
        claims.owner_id = Some("team_1".into());
        claims.project_id = Some("prj_1".into());
        claims.environment = Some("production".into());
        claims.aud = vec!["https://vercel.com/acme".into(), "api://b".into()];
        claims
    }

    // @lat: [[tests#vercel-oidc#Identity digests are canonical]]
    #[test]
    fn digest_is_canonical_and_stable() {
        // Reference digest over
        // {"aud":["api://b","https://vercel.com/acme"],"environment":"production",
        //  "iss":"https://oidc.vercel.com/acme","owner_id":"team_1","project_id":"prj_1",
        //  "sub":"owner:acme:project:web:environment:production"}
        let identity = Identity::from_claims(&claims()).unwrap();
        assert_eq!(identity.as_str(), REFERENCE);

        // A reissued token: new expiry, issue time and jti, reordered audiences.
        let mut reissued = claims();
        reissued.exp += 3600;
        reissued.iat = Some(1_900_000_100);
        reissued.extra.insert("jti".into(), "other".into());
        reissued.aud.reverse();
        assert_eq!(Identity::from_claims(&reissued).unwrap(), identity);

        let mut other = claims();
        other.environment = Some("preview".into());
        assert_ne!(Identity::from_claims(&other).unwrap(), identity);

        let mut missing = claims();
        missing.sub.clear();
        assert!(Identity::from_claims(&missing).is_err());
    }

    const REFERENCE: &str = "bf9c3d3634ba9c810817003989e9947bf65ad4168bad5d99884da3f3241abdef";

    #[test]
    fn json_escapes_are_ascii_only() {
        let mut out = String::new();
        push_json_string(&mut out, "a\"\\\n\u{1}é😀\u{7f}");
        assert_eq!(out, "\"a\\\"\\\\\\n\\u0001\\u00e9\\ud83d\\ude00\\u007f\"");
    }
}
