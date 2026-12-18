//! What authenticates the client: an SDK key, a token provider, or the
//! deployment's OIDC token.

use std::fmt;
use std::sync::Arc;

use vercel_core::{Token, TokenProvider};

use crate::{Error, Result};

#[derive(Clone)]
pub(crate) enum Credential {
    SdkKey(Token),
    Provider(Arc<dyn TokenProvider>),
    /// The Vercel OIDC token of the context, or of the latest request.
    Oidc,
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SdkKey(_) => "SdkKey(***)",
            Self::Provider(_) => "Provider",
            Self::Oidc => "Oidc",
        })
    }
}

/// The environment variable holding an SDK key.
pub(crate) const SDK_KEY_VAR: &str = "FLAGS";

/// Accepts `vf_server_…`/`vf_client_…` keys and `flags:…&sdkKey=vf_…`
/// connection strings, as `@vercel/flags-core` does.
pub(crate) fn parse_sdk_key(value: &Token) -> Result<Token> {
    let text = value.expose();
    if is_sdk_key(text) {
        return Ok(value.clone());
    }
    let params = text.strip_prefix("flags:").ok_or(Error::InvalidSdkKey)?;
    params
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| *name == "sdkKey")
        .map(|(_, key)| percent_encoding::percent_decode_str(key).decode_utf8_lossy())
        .filter(|key| is_sdk_key(key))
        .map(|key| Token::new(key.into_owned()))
        .ok_or(Error::InvalidSdkKey)
}

fn is_sdk_key(text: &str) -> bool {
    text.starts_with("vf_server_") || text.starts_with("vf_client_")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sdk_keys_and_connection_strings() {
        let key = parse_sdk_key(&Token::new("vf_server_abc")).unwrap();
        assert_eq!(key.expose(), "vf_server_abc");
        let key = parse_sdk_key(&Token::new(
            "flags:edgeConfigId=ecfg_1&edgeConfigToken=t&sdkKey=vf_client_xyz",
        ))
        .unwrap();
        assert_eq!(key.expose(), "vf_client_xyz");
        // Stripe identity flow ids also start with `vf_`.
        assert!(parse_sdk_key(&Token::new("vf_1PyHabc")).is_err());
        assert!(parse_sdk_key(&Token::new("flags:sdkKey=nope")).is_err());
    }
}
