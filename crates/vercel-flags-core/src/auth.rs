//! Credentials: an SDK key, the deployment's OIDC token, or a custom provider.

use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

use arc_swap::ArcSwapOption;
use vercel_core::{Token, TokenProvider};
use vercel_oidc::{Claims, OidcClient};

use crate::request::RequestInfo;
use crate::{Error, Result};

/// The environment variable holding an SDK key, read by
/// [`FlagsClient::from_env`](crate::FlagsClient::from_env).
pub(crate) const SDK_KEY_ENV: &str = "FLAGS";

#[derive(Clone)]
pub(crate) enum Auth {
    /// With the deployment's own OIDC token, if any, which reports carry to
    /// say which deployment evaluated the flags.
    SdkKey(Token, DeploymentOidc),
    Oidc(DeploymentOidc),
    Provider(Arc<dyn TokenProvider>),
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SdkKey(..) => "SdkKey(***)",
            Self::Oidc(_) => "Oidc",
            Self::Provider(_) => "Provider",
        })
    }
}

/// The deployment's OIDC token: the request's while one is handled, else the
/// last one a Vercel request carried (for reports and `sync()`, which run
/// outside requests), else the OIDC client's chain.
///
/// Request tokens reach it only when `VERCEL` is set, where the platform
/// sets the header (`take_snapshot` drops it elsewhere, whatever the
/// freshness mode), and stay with this Flags client. Unlike the shared
/// `OidcClient`, it must remember one: a usage report sent after the
/// request ended has no other way to name the deployment.
#[derive(Clone)]
pub(crate) struct DeploymentOidc {
    client: OidcClient,
    last_request: Arc<ArcSwapOption<Token>>,
}

impl DeploymentOidc {
    pub(crate) fn new(client: OidcClient) -> Self {
        Self {
            client,
            last_request: Arc::default(),
        }
    }

    fn observe(&self, token: &Token) -> bool {
        let usable = usable(token);
        if usable {
            self.last_request.store(Some(Arc::new(token.clone())));
        }
        usable
    }

    pub(crate) async fn token(&self, request: Option<&RequestInfo>) -> Result<Token> {
        if let Some(token) = request.and_then(|r| r.oidc_token.as_ref())
            && self.observe(token)
        {
            return Ok(token.clone());
        }
        if let Some(token) = self.last_request.load_full()
            && usable(&token)
        {
            return Ok((*token).clone());
        }
        Ok(self.client.token().await?)
    }
}

/// Unexpired, or not a JWT (nothing to check).
fn usable(token: &Token) -> bool {
    Claims::decode(token).map_or(true, |claims| !claims.is_expired_at(SystemTime::now()))
}

impl Auth {
    /// The bearer token for one request, preferring a request's OIDC header.
    pub(crate) async fn token(&self, request: Option<&RequestInfo>) -> Result<Token> {
        match self {
            Self::SdkKey(token, _) => Ok(token.clone()),
            Self::Oidc(oidc) => oidc.token(request).await,
            Self::Provider(provider) => Ok(provider.token().await?),
        }
    }

    /// Records a Vercel request's OIDC token, even when the read is served
    /// from the cache, so work without a request (reports, `sync()`,
    /// background refreshes) can authenticate with it.
    pub(crate) fn observe(&self, request: Option<&RequestInfo>) {
        let Some(token) = request.and_then(|r| r.oidc_token.as_ref()) else {
            return;
        };
        match self {
            Self::SdkKey(_, oidc) | Self::Oidc(oidc) => {
                oidc.observe(token);
            }
            Self::Provider(_) => {}
        }
    }

    /// The deployment's OIDC token source when authenticating with an SDK
    /// key.
    pub(crate) fn deployment_oidc(&self) -> Option<&DeploymentOidc> {
        match self {
            Self::SdkKey(_, oidc) => Some(oidc),
            _ => None,
        }
    }
}

// @lat: [[flags#Wire Protocol#Authentication]]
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
        .map(|key| Token::from(key.into_owned()))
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
        let key = parse_sdk_key(&Token::from("vf_server_abc")).unwrap();
        assert_eq!(key.expose(), "vf_server_abc");
        let key = parse_sdk_key(&Token::from(
            "flags:edgeConfigId=ecfg_1&edgeConfigToken=t&sdkKey=vf_client_xyz",
        ))
        .unwrap();
        assert_eq!(key.expose(), "vf_client_xyz");
        // Stripe identity flow ids also start with `vf_`.
        assert!(parse_sdk_key(&Token::from("vf_1PyHabc")).is_err());
        assert!(parse_sdk_key(&Token::from("flags:sdkKey=nope")).is_err());
    }
}
