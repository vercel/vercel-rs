//! Unverified OIDC token claims.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use secrecy::zeroize::Zeroizing;
use vercel_core::Token;

use crate::{Error, Result, base64url};

/// Claims read from a token's payload **without verifying its signature**.
///
/// Use them to pick a project or schedule a refresh, never to make
/// authorization decisions.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Claims {
    project_id: Option<String>,
    owner_id: Option<String>,
    expires_at: Option<SystemTime>,
}

impl Claims {
    /// The Vercel project id (`project_id` claim).
    pub fn project_id(&self) -> Option<&str> {
        self.project_id.as_deref()
    }

    /// The team or user id that owns the project (`owner_id` claim).
    pub fn owner_id(&self) -> Option<&str> {
        self.owner_id.as_deref()
    }

    /// When the token expires (`exp` claim).
    pub fn expires_at(&self) -> Option<SystemTime> {
        self.expires_at
    }

    /// `true` if the token has expired at `now`. A token without `exp`
    /// counts as expired, as in vercel-py.
    pub fn is_expired_at(&self, now: SystemTime) -> bool {
        self.expires_at.is_none_or(|exp| exp <= now)
    }

    /// Decodes a token's claims without verifying it.
    ///
    /// ```
    /// // header.payload.signature, with payload {"project_id":"prj_1","exp":1}
    /// let token = vercel_core::Token::from("e30.eyJwcm9qZWN0X2lkIjoicHJqXzEiLCJleHAiOjF9.sig");
    /// let claims = vercel_oidc::Claims::decode(&token)?;
    /// assert_eq!(claims.project_id(), Some("prj_1"));
    /// assert!(claims.is_expired_at(std::time::SystemTime::now()));
    /// # Ok::<(), vercel_oidc::Error>(())
    /// ```
    pub fn decode(token: &Token) -> Result<Self> {
        let mut parts = token.expose().split('.');
        let (Some(_), Some(payload), Some(_), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(Error::Invalid("expected three dot-separated parts".into()));
        };
        let bytes = Zeroizing::new(
            base64url::decode(payload)
                .ok_or_else(|| Error::Invalid("the payload is not base64url".into()))?,
        );
        let value: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|_| Error::Invalid("the payload is not JSON".into()))?;
        let text = |name: &str| {
            value
                .get(name)
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let expires_at = value
            .get("exp")
            .and_then(serde_json::Value::as_f64)
            // Out-of-range values (unrepresentable times) count as no expiry
            // claim rather than panicking.
            .and_then(|exp| Duration::try_from_secs_f64(exp).ok())
            .and_then(|exp| UNIX_EPOCH.checked_add(exp));
        Ok(Self {
            project_id: text("project_id"),
            owner_id: text("owner_id"),
            expires_at,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn out_of_range_expiry_is_ignored() {
        for exp in ["1e19", "1e300", "-1"] {
            let claims = Claims::decode(&jwt(&format!(r#"{{"exp":{exp}}}"#))).unwrap();
            assert_eq!(claims.expires_at(), None, "exp {exp}");
        }
    }

    /// A fake JWT with the given JSON payload (unsigned; never verified).
    pub(crate) fn jwt(payload: &str) -> Token {
        Token::from(format!("e30.{}.sig", encode(payload.as_bytes())))
    }

    fn encode(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
            let sextets = chunk.len() + 1;
            for i in 0..sextets {
                out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]));
            }
        }
        out
    }

    #[test]
    fn reads_claims() {
        let token = jwt(r#"{"project_id":"prj_1","owner_id":"team_1","exp":4102444800}"#);
        let claims = Claims::decode(&token).unwrap();
        assert_eq!(claims.project_id(), Some("prj_1"));
        assert_eq!(claims.owner_id(), Some("team_1"));
        assert!(!claims.is_expired_at(SystemTime::now()));
    }

    #[test]
    fn missing_exp_counts_as_expired() {
        let claims = Claims::decode(&jwt(r#"{"project_id":"prj_1"}"#)).unwrap();
        assert!(claims.is_expired_at(SystemTime::now()));
    }

    #[test]
    fn rejects_malformed_tokens() {
        assert!(Claims::decode(&Token::from("not-a-jwt")).is_err());
        assert!(Claims::decode(&Token::from("a.b$.c")).is_err());
        assert!(Claims::decode(&Token::from("e30.bm90IGpzb24.sig")).is_err()); // "not json"
    }
}
