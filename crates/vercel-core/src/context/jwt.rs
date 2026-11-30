//! A JWT's claims, read without verifying the token.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use secrecy::zeroize::Zeroizing;
use serde_json::{Map, Value};

use crate::Token;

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

/// The token is not a JWT with a JSON object payload.
#[derive(Debug)]
pub(crate) struct NotJwt;

fn decode(payload: &str) -> Option<Map<String, Value>> {
    let bytes = Zeroizing::new(
        URL_SAFE
            .decode(payload)
            .or_else(|_| STANDARD.decode(payload))
            .ok()?,
    );
    match serde_json::from_slice(&bytes) {
        Ok(Value::Object(claims)) => Some(claims),
        _ => None,
    }
}

/// The claims in the token's second segment, if they are a JSON object.
pub(crate) fn claims(token: &Token) -> Option<Map<String, Value>> {
    decode(token.expose().split('.').nth(1)?)
}

/// The token's `exp`; `Ok(None)` when it has none, or an out-of-range one.
pub(crate) fn expires_at(token: &Token) -> Result<Option<SystemTime>, NotJwt> {
    let mut parts = token.expose().split('.');
    let (Some(_), Some(payload), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(NotJwt);
    };
    let claims = decode(payload).ok_or(NotJwt)?;
    Ok(claims
        .get("exp")
        .and_then(Value::as_f64)
        .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
        .and_then(|secs| UNIX_EPOCH.checked_add(secs)))
}

/// `true` if the token is still valid at `at`; a JWT without `exp` never is.
pub(crate) fn valid_at(token: &Token, at: SystemTime) -> Result<bool, NotJwt> {
    expires_at(token).map(|exp| exp.is_some_and(|exp| exp > at))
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

    /// A fake JWT expiring `secs` from now.
    pub(crate) fn expiring_in(secs: u64) -> Token {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        jwt(&format!(r#"{{"exp":{}}}"#, now + secs))
    }

    #[test]
    fn reads_exp() {
        let token = jwt(r#"{"exp":1700000000}"#);
        assert_eq!(
            expires_at(&token).unwrap(),
            Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        );
        assert!(!valid_at(&token, SystemTime::now()).unwrap());
        assert!(valid_at(&expiring_in(60), SystemTime::now()).unwrap());
    }

    #[test]
    fn missing_or_out_of_range_exp_is_never_valid() {
        for payload in [
            r#"{}"#,
            r#"{"exp":"soon"}"#,
            r#"{"exp":-1}"#,
            r#"{"exp":1e300}"#,
        ] {
            let token = jwt(payload);
            assert_eq!(expires_at(&token).unwrap(), None, "{payload}");
            assert!(!valid_at(&token, UNIX_EPOCH).unwrap(), "{payload}");
        }
    }

    #[test]
    fn rejects_what_is_not_a_jwt() {
        for token in ["opaque", "a.b$.c", "e30.bm90IGpzb24.sig", "e30.WzFd.sig"] {
            assert!(expires_at(&Token::from(token)).is_err(), "{token}");
        }
    }
}
