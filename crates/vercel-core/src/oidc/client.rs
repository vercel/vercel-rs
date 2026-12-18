use std::fmt;
use std::sync::Arc;

use crate::{Context, Result};

use super::exchange::ExchangeRequest;

// @lat: [[oidc#OIDC Client]]
/// Exchanges OIDC tokens at Vercel's OIDC issuer.
///
/// Cheap to clone. Build one from the app's [`Context`] and derive a
/// request's with [`with_context`](Self::with_context), so the request's
/// token is the one exchanged.
#[derive(Clone)]
pub struct OidcClient {
    /// Overrides the context's issuer.
    token_url: Option<Arc<str>>,
    context: Context,
}

impl fmt::Debug for OidcClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcClient")
            .field("token_url", &self.token_url())
            .field("context", &self.context)
            .finish()
    }
}

impl OidcClient {
    /// Vercel's OIDC issuer.
    pub const DEFAULT_OIDC_URL: &str = super::DEFAULT_OIDC_URL;

    /// A client for Vercel's OIDC issuer, using `context`'s token and pool.
    /// Same as `OidcClient::builder(context).build()`.
    pub fn new(context: &Context) -> Result<Self> {
        Self::builder(context).build()
    }

    /// Configures a client.
    pub fn builder(context: &Context) -> OidcClientBuilder {
        OidcClientBuilder {
            context: context.clone(),
            oidc_url: None,
        }
    }

    /// This client for another context, e.g. a request's: its token is the
    /// one exchanged.
    pub fn with_context(&self, context: &Context) -> Self {
        Self {
            token_url: self.token_url.clone(),
            context: context.clone(),
        }
    }

    /// Exchanges the context's OIDC token (or one given with
    /// [`ExchangeRequest::token`]) for one with this audience. The exchanged
    /// token expires when the original does, and is reused until then for
    /// the same token, audience and `jti` by every client built from this
    /// context or the contexts derived from it.
    pub fn exchange(&self, audience: impl Into<String>) -> ExchangeRequest {
        ExchangeRequest::new(
            self.context.clone(),
            self.token_url.clone(),
            audience.into(),
        )
    }

    fn token_url(&self) -> &str {
        self.token_url
            .as_deref()
            .unwrap_or_else(|| self.context.oidc_token_url())
    }
}

/// Configures an [`OidcClient`]. Created by [`OidcClient::builder`].
#[must_use]
pub struct OidcClientBuilder {
    context: Context,
    oidc_url: Option<String>,
}

impl fmt::Debug for OidcClientBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcClientBuilder")
            .field("oidc_url", &self.oidc_url)
            .finish_non_exhaustive()
    }
}

impl OidcClientBuilder {
    /// Uses this OIDC issuer instead of [`OidcClient::DEFAULT_OIDC_URL`].
    pub fn oidc_url(mut self, url: impl Into<String>) -> Self {
        self.oidc_url = Some(url.into());
        self
    }

    /// Builds the client. Fails if the [`oidc_url`](Self::oidc_url) is not
    /// a URL, or the context's pool cannot be built.
    pub fn build(self) -> Result<OidcClient> {
        self.context.http_client()?;
        let token_url = self
            .oidc_url
            .map(|url| super::token_url(&url))
            .transpose()?;
        Ok(OidcClient {
            token_url,
            context: self.context,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;

    #[test]
    fn invalid_urls_are_rejected() {
        let ctx = Context::builder().env(Default::default()).build().unwrap();
        for url in ["not a url", "mailto:oidc@vercel.com"] {
            let err = OidcClient::builder(&ctx).oidc_url(url).build().unwrap_err();
            assert!(matches!(err, Error::Config(_)), "{url}: {err}");
            let err = Context::builder()
                .env(Default::default())
                .oidc_url(url)
                .build()
                .unwrap_err();
            assert!(matches!(err, Error::Config(_)), "{url}: {err}");
        }
        let oidc = OidcClient::new(&ctx).unwrap();
        assert_eq!(oidc.token_url(), "https://oidc.vercel.com/~token");
    }
}
