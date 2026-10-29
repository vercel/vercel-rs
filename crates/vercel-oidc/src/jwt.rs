//! Compact JWT parsing and the typed claims of Vercel OIDC tokens.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::{DecodePaddingMode, general_purpose};
use serde::{Deserialize, Deserializer};

use crate::{Error, Result};

/// URL-safe base64, with or without padding.
const BASE64URL: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// The claims of a Vercel OIDC token.
///
/// Returned by verification and by [`decode_unverified`]. Vercel-specific
/// claims are optional here because tokens exchanged for a custom audience may
/// omit them; verification checks the ones it is asked to. Other claims are in
/// [`Claims::extra`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct Claims {
    /// Issuer: `https://oidc.vercel.com` or `https://oidc.vercel.com/<team>`.
    pub iss: String,
    /// Subject: `owner:<team>:project:<project>:environment:<environment>`.
    pub sub: String,
    /// Audiences (a single string audience becomes one entry).
    #[serde(default, deserialize_with = "audiences")]
    pub aud: Vec<String>,
    /// Expiry, in seconds since the Unix epoch.
    #[serde(deserialize_with = "numeric_date")]
    pub exp: u64,
    /// Issued at, in seconds since the Unix epoch.
    #[serde(default, deserialize_with = "optional_numeric_date")]
    pub iat: Option<u64>,
    /// Not before, in seconds since the Unix epoch.
    #[serde(default, deserialize_with = "optional_numeric_date")]
    pub nbf: Option<u64>,
    /// Id of the team (or user) that owns the project.
    #[serde(default)]
    pub owner_id: Option<String>,
    /// Slug of the owner.
    #[serde(default)]
    pub owner: Option<String>,
    /// Id of the project.
    #[serde(default)]
    pub project_id: Option<String>,
    /// Name of the project.
    #[serde(default)]
    pub project: Option<String>,
    /// Environment: `production`, `preview`, `development` or a custom one.
    #[serde(default)]
    pub environment: Option<String>,
    /// The subject of the token this one was exchanged from, if any.
    #[serde(default)]
    pub external_sub: Option<String>,
    /// Every other claim, as JSON.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Claims {
    /// Claims with the required fields set and everything else empty, e.g.
    /// for test doubles.
    pub fn new(iss: impl Into<String>, sub: impl Into<String>, exp: u64) -> Self {
        Self {
            iss: iss.into(),
            sub: sub.into(),
            aud: Vec::new(),
            exp,
            iat: None,
            nbf: None,
            owner_id: None,
            owner: None,
            project_id: None,
            project: None,
            environment: None,
            external_sub: None,
            extra: serde_json::Map::new(),
        }
    }

    /// The expiry as a [`SystemTime`].
    pub fn expires_at(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(self.exp)
    }
}

/// Decodes a token's claims **without verifying it**.
///
/// Use this only to read claims of a token you already trust, such as one
/// this crate resolved for the current deployment. To authenticate a request,
/// verify it with [`OidcClient::verify`](crate::OidcClient::verify).
pub fn decode_unverified(token: &str) -> Result<Claims> {
    let parts = Parts::split(token)?;
    serde_json::from_slice(&parts.payload()?)
        .map_err(|err| Error::invalid(format!("claims are malformed: {err}")))
}

/// The three segments of a compact JWS.
pub(crate) struct Parts<'a> {
    pub(crate) header: &'a str,
    pub(crate) payload: &'a str,
    pub(crate) signature: &'a str,
}

impl<'a> Parts<'a> {
    pub(crate) fn split(token: &'a str) -> Result<Self> {
        let mut segments = token.split('.');
        match (
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
        ) {
            (Some(header), Some(payload), Some(signature), None) => Ok(Self {
                header,
                payload,
                signature,
            }),
            _ => Err(Error::invalid("expected three dot-separated segments")),
        }
    }

    /// The bytes the signature covers: `header.payload`.
    pub(crate) fn signing_input(&self) -> Vec<u8> {
        let mut input = Vec::with_capacity(self.header.len() + 1 + self.payload.len());
        input.extend_from_slice(self.header.as_bytes());
        input.push(b'.');
        input.extend_from_slice(self.payload.as_bytes());
        input
    }

    pub(crate) fn header(&self) -> Result<Vec<u8>> {
        decode_segment(self.header, "header")
    }

    pub(crate) fn payload(&self) -> Result<Vec<u8>> {
        decode_segment(self.payload, "payload")
    }

    pub(crate) fn signature(&self) -> Result<Vec<u8>> {
        decode_segment(self.signature, "signature")
    }
}

/// Decodes base64url, standard base64 being a common mistake upstream too.
pub(crate) fn decode_segment(segment: &str, what: &str) -> Result<Vec<u8>> {
    BASE64URL
        .decode(segment)
        .or_else(|_| general_purpose::STANDARD.decode(segment))
        .map_err(|_| Error::invalid(format!("{what} is not base64url")))
}

/// Only `exp` matters for deciding whether a resolved token needs a refresh.
#[derive(Deserialize)]
struct Expiry {
    #[serde(default, deserialize_with = "optional_numeric_date")]
    exp: Option<u64>,
}

/// Whether a token expires within `buffer` (a token without `exp` counts as
/// expired). Fails only if the token is not a JWT.
pub(crate) fn is_expired(token: &str, buffer: Duration) -> Result<bool> {
    let parts = Parts::split(token)?;
    let expiry: Expiry = serde_json::from_slice(&parts.payload()?)
        .map_err(|err| Error::invalid(format!("claims are malformed: {err}")))?;
    Ok(expiry.exp.is_none_or(|exp| expired_at(exp, buffer)))
}

/// `exp` is earlier than now plus `buffer`, at millisecond precision.
pub(crate) fn expired_at(exp: u64, buffer: Duration) -> bool {
    let exp_ms = u128::from(exp) * 1000;
    exp_ms < now().as_millis() + buffer.as_millis()
}

/// Time since the Unix epoch.
pub(crate) fn now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

/// A JWT NumericDate: integral or fractional seconds since the epoch,
/// truncated to whole seconds.
fn numeric_date<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let value = serde_json::Number::deserialize(deserializer)?;
    to_seconds(&value).ok_or_else(|| serde::de::Error::custom("not a valid NumericDate"))
}

fn optional_numeric_date<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    match Option::<serde_json::Number>::deserialize(deserializer)? {
        None => Ok(None),
        Some(value) => to_seconds(&value)
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("not a valid NumericDate")),
    }
}

// Negative and non-finite dates are rejected; fractions are dropped.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn to_seconds(value: &serde_json::Number) -> Option<u64> {
    if let Some(seconds) = value.as_u64() {
        return Some(seconds);
    }
    let seconds = value.as_f64()?;
    (seconds.is_finite() && seconds >= 0.0 && seconds < u64::MAX as f64).then_some(seconds as u64)
}

/// `aud` is a string or an array of strings.
fn audiences<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Audience {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Option::<Audience>::deserialize(deserializer)? {
        None => Vec::new(),
        Some(Audience::One(one)) => vec![one],
        Some(Audience::Many(many)) => many,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(payload: &serde_json::Value) -> String {
        let encode = |bytes: &[u8]| general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        format!(
            "{}.{}.sig",
            encode(br#"{"alg":"RS256"}"#),
            encode(payload.to_string().as_bytes())
        )
    }

    #[test]
    fn decodes_typed_claims() {
        let claims = decode_unverified(&token(&serde_json::json!({
            "iss": "https://oidc.vercel.com/acme",
            "sub": "owner:acme:project:web:environment:preview",
            "aud": "https://vercel.com/acme",
            "exp": 1_900_000_000.75,
            "iat": 1_899_990_000,
            "owner_id": "team_1",
            "project_id": "prj_1",
            "environment": "preview",
            "user_id": "u_1",
        })))
        .unwrap();
        assert_eq!(claims.aud, ["https://vercel.com/acme"]);
        assert_eq!(claims.exp, 1_900_000_000);
        assert_eq!(claims.iat, Some(1_899_990_000));
        assert_eq!(claims.nbf, None);
        assert_eq!(claims.project_id.as_deref(), Some("prj_1"));
        assert_eq!(claims.extra["user_id"], "u_1");
        assert!(!claims.extra.contains_key("exp"));
    }

    #[test]
    fn rejects_malformed_tokens() {
        assert!(decode_unverified("a.b").unwrap_err().is_verification());
        assert!(decode_unverified("a.b.c.d").is_err());
        assert!(decode_unverified("a.!!!.c").is_err());
        let negative = token(&serde_json::json!({"iss": "i", "sub": "s", "exp": -1}));
        assert!(decode_unverified(&negative).is_err());
    }

    #[test]
    fn expiry_honours_the_buffer() {
        let in_a_minute = now().as_secs() + 60;
        let fresh = token(&serde_json::json!({ "exp": in_a_minute }));
        assert!(!is_expired(&fresh, Duration::ZERO).unwrap());
        assert!(is_expired(&fresh, Duration::from_secs(120)).unwrap());
        // No `exp`: treated as expired, so development refreshes it.
        assert!(is_expired(&token(&serde_json::json!({})), Duration::ZERO).unwrap());
        assert!(is_expired("not-a-jwt", Duration::ZERO).is_err());
    }
}
