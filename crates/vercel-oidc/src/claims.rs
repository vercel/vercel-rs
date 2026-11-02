//! Decoding a token's claims.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use secrecy::zeroize::Zeroizing;
use serde_json::{Map, Value};
use vercel_core::Token;

use crate::{Error, Result};

/// The claims of a Vercel OIDC token: the standard JWT claims, Vercel's own,
/// and every other claim in [`extra`](Self::extra).
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Claims {
    issuer: Option<String>,
    subject: Option<String>,
    audience: Vec<String>,
    expires_at: Option<SystemTime>,
    issued_at: Option<SystemTime>,
    not_before: Option<SystemTime>,
    owner: Option<String>,
    owner_id: Option<String>,
    project: Option<String>,
    project_id: Option<String>,
    environment: Option<String>,
    extra: Map<String, Value>,
}

/// Claims with a typed accessor; everything else goes to `extra`.
const TYPED: [&str; 11] = [
    "iss",
    "sub",
    "aud",
    "exp",
    "iat",
    "nbf",
    "owner",
    "owner_id",
    "project",
    "project_id",
    "environment",
];

/// JWT segments are base64url; padding is optional. The standard alphabet is
/// accepted too.
const URL_SAFE: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);
const STANDARD: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

impl Claims {
    /// Decodes a token's claims **without verifying** its signature, issuer
    /// or expiry: for reading a token this process is about to send, never
    /// for deciding whether to trust one it received.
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
            URL_SAFE
                .decode(payload)
                .or_else(|_| STANDARD.decode(payload))
                .map_err(|_| Error::Invalid("the payload is not base64url".into()))?,
        );
        match serde_json::from_slice(&bytes) {
            Ok(Value::Object(map)) => Ok(Self::from_map(map)),
            _ => Err(Error::Invalid("the payload is not a JSON object".into())),
        }
    }

    pub(crate) fn from_map(mut map: Map<String, Value>) -> Self {
        let text = |map: &Map<String, Value>, name: &str| {
            map.get(name)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let audience = match map.get("aud") {
            Some(Value::String(aud)) => vec![aud.clone()],
            Some(Value::Array(auds)) => auds
                .iter()
                .filter_map(|aud| aud.as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        };
        let claims = Self {
            issuer: text(&map, "iss"),
            subject: text(&map, "sub"),
            audience,
            expires_at: time(&map, "exp"),
            issued_at: time(&map, "iat"),
            not_before: time(&map, "nbf"),
            owner: text(&map, "owner"),
            owner_id: text(&map, "owner_id"),
            project: text(&map, "project"),
            project_id: text(&map, "project_id"),
            environment: text(&map, "environment"),
            extra: Map::new(),
        };
        for name in TYPED {
            map.remove(name);
        }
        Self {
            extra: map,
            ..claims
        }
    }

    /// The issuer (`iss`).
    pub fn issuer(&self) -> Option<&str> {
        self.issuer.as_deref()
    }

    /// The subject (`sub`).
    pub fn subject(&self) -> Option<&str> {
        self.subject.as_deref()
    }

    /// The audiences (`aud`, a string or an array).
    pub fn audience(&self) -> &[String] {
        &self.audience
    }

    /// When the token expires (`exp`).
    pub fn expires_at(&self) -> Option<SystemTime> {
        self.expires_at
    }

    /// When the token was issued (`iat`).
    pub fn issued_at(&self) -> Option<SystemTime> {
        self.issued_at
    }

    /// Before when the token must not be accepted (`nbf`).
    pub fn not_before(&self) -> Option<SystemTime> {
        self.not_before
    }

    /// The team or user slug that owns the project (`owner`).
    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    /// The team or user id that owns the project (`owner_id`).
    pub fn owner_id(&self) -> Option<&str> {
        self.owner_id.as_deref()
    }

    /// The project slug (`project`).
    pub fn project(&self) -> Option<&str> {
        self.project.as_deref()
    }

    /// The project id (`project_id`).
    pub fn project_id(&self) -> Option<&str> {
        self.project_id.as_deref()
    }

    /// The deployment environment (`environment`), such as `production`.
    pub fn environment(&self) -> Option<&str> {
        self.environment.as_deref()
    }

    /// Every other claim, as JSON.
    pub fn extra(&self) -> &Map<String, Value> {
        &self.extra
    }

    /// `true` if the token has expired at `now`. A token without `exp`
    /// counts as expired.
    pub fn is_expired_at(&self, now: SystemTime) -> bool {
        self.expires_at.is_none_or(|exp| exp <= now)
    }
}

/// A NumericDate claim; out-of-range values count as absent rather than
/// panicking.
fn time(map: &Map<String, Value>, name: &str) -> Option<SystemTime> {
    let secs = map.get(name)?.as_f64()?;
    let secs = Duration::try_from_secs_f64(secs).ok()?;
    UNIX_EPOCH.checked_add(secs)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fake JWT with the given JSON payload (unsigned; never verified).
    pub(crate) fn jwt(payload: &str) -> Token {
        Token::from(format!(
            "e30.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload)
        ))
    }

    #[test]
    fn decodes_every_claim() {
        let claims = Claims::decode(&jwt(
            r#"{"iss":"https://oidc.vercel.com/acme","sub":"owner:acme:project:shop:environment:production",
                "aud":["https://vercel.com/acme","api"],"exp":4102444800,"iat":1700000000,"nbf":1700000000,
                "owner":"acme","owner_id":"team_1","project":"shop","project_id":"prj_1",
                "environment":"production","scope":"x"}"#,
        ))
        .unwrap();
        assert_eq!(claims.issuer(), Some("https://oidc.vercel.com/acme"));
        assert_eq!(claims.audience(), ["https://vercel.com/acme", "api"]);
        assert_eq!(claims.owner(), Some("acme"));
        assert_eq!(claims.project(), Some("shop"));
        assert_eq!(claims.environment(), Some("production"));
        assert_eq!(
            claims.issued_at(),
            Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        );
        assert_eq!(claims.extra().get("scope"), Some(&Value::from("x")));
        assert!(!claims.extra().contains_key("project_id"));
        // A single audience is a string.
        let claims = Claims::decode(&jwt(r#"{"aud":"api"}"#)).unwrap();
        assert_eq!(claims.audience(), ["api"]);
    }

    #[test]
    fn out_of_range_times_are_ignored() {
        for exp in ["1e19", "1e300", "-1"] {
            let claims = Claims::decode(&jwt(&format!(r#"{{"exp":{exp}}}"#))).unwrap();
            assert_eq!(claims.expires_at(), None, "exp {exp}");
        }
    }

    #[test]
    fn a_token_without_exp_counts_as_expired() {
        let claims = Claims::decode(&jwt(r#"{"project_id":"prj_1"}"#)).unwrap();
        assert!(claims.is_expired_at(SystemTime::now()));
    }

    #[test]
    fn accepts_both_alphabets_with_or_without_padding() {
        // `??>` encodes with `+` in the standard alphabet and `-` in base64url.
        let payload = r#"{"sub":"??>"}"#;
        let standard = base64::engine::general_purpose::STANDARD.encode(payload);
        let token = Token::from(format!("e30.{standard}.sig"));
        assert_eq!(Claims::decode(&token).unwrap().subject(), Some("??>"));
        let padded = base64::engine::general_purpose::URL_SAFE.encode(payload);
        let token = Token::from(format!("e30.{padded}.sig"));
        assert_eq!(Claims::decode(&token).unwrap().subject(), Some("??>"));
    }

    #[test]
    fn rejects_malformed_tokens() {
        assert!(Claims::decode(&Token::from("not-a-jwt")).is_err());
        assert!(Claims::decode(&Token::from("a.b$.c")).is_err());
        assert!(Claims::decode(&Token::from("e30.bm90IGpzb24.sig")).is_err()); // "not json"
        assert!(Claims::decode(&Token::from("e30.WzFd.sig")).is_err()); // [1]
    }
}
