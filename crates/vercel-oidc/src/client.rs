use std::fmt;

use vercel_core::Context;
use vercel_core::oidc::{self as core, ExchangeRequest};

use crate::Result;

// @lat: [[oidc#OIDC Client]]
/// Exchanges OIDC tokens at Vercel's OIDC issuer.
///
/// Cheap to clone. Build one from the app's [`Context`] and derive a
/// request's with [`with_context`](Self::with_context), so the request's
/// token is the one exchanged.
#[derive(Clone)]
pub struct OidcClient {
    core: core::OidcClient,
    #[cfg_attr(not(feature = "verify"), allow(dead_code))]
    pub(crate) context: Context,
    #[cfg(feature = "verify")]
    pub(crate) verifier: vercel_jwt::Verifier,
}

impl fmt::Debug for OidcClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.core.fmt(f)
    }
}

impl OidcClient {
    /// Vercel's OIDC issuer.
    pub const DEFAULT_OIDC_URL: &str = core::DEFAULT_OIDC_URL;

    /// A client for Vercel's OIDC issuer, using `context`'s token and pool.
    /// Same as `OidcClient::builder(context).build()`.
    pub fn new(context: &Context) -> Result<Self> {
        Self::builder(context).build()
    }

    /// Configures a client.
    pub fn builder(context: &Context) -> OidcClientBuilder {
        OidcClientBuilder {
            core: core::OidcClient::builder(context),
            context: context.clone(),
        }
    }

    /// This client for another context, e.g. a request's: its token is the
    /// one exchanged.
    pub fn with_context(&self, context: &Context) -> Self {
        Self {
            core: self.core.with_context(context),
            context: context.clone(),
            #[cfg(feature = "verify")]
            verifier: self.verifier.clone(),
        }
    }

    /// Exchanges the context's OIDC token (or one given with
    /// [`ExchangeRequest::token`]) for one with this audience. The exchanged
    /// token expires when the original does. Every call exchanges again:
    /// nothing is cached. Its errors are vercel-core's, which convert into
    /// this crate's [`Error::Core`](crate::Error::Core).
    pub fn exchange(&self, audience: impl Into<String>) -> ExchangeRequest {
        self.core.exchange(audience)
    }
}

/// Configures an [`OidcClient`]. Created by [`OidcClient::builder`].
#[must_use]
pub struct OidcClientBuilder {
    core: core::OidcClientBuilder,
    context: Context,
}

impl fmt::Debug for OidcClientBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.core.fmt(f)
    }
}

impl OidcClientBuilder {
    /// Uses this OIDC issuer instead of the context's (default
    /// [`OidcClient::DEFAULT_OIDC_URL`]), for exchanges and (feature
    /// `verify`) its signing keys. The issuers verified tokens must carry
    /// stay Vercel's own.
    pub fn oidc_url(mut self, url: impl Into<String>) -> Self {
        self.core = self.core.oidc_url(url);
        self
    }

    /// Builds the client. Fails if the [`oidc_url`](Self::oidc_url) is not
    /// a URL, or the context's pool cannot be built.
    pub fn build(self) -> Result<OidcClient> {
        let core = self.core.build()?;
        Ok(OidcClient {
            #[cfg(feature = "verify")]
            verifier: crate::verify::verifier(&self.context.http_client()?, core.token_url())?,
            core,
            context: self.context,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_urls_are_rejected() {
        let ctx = Context::builder().env(Default::default()).build().unwrap();
        for url in ["not a url", "mailto:oidc@vercel.com"] {
            let err = OidcClient::builder(&ctx).oidc_url(url).build().unwrap_err();
            assert!(
                matches!(err, crate::Error::Core(vercel_core::Error::Config(_))),
                "{url}: {err}"
            );
        }
        OidcClient::new(&ctx).unwrap();
    }
}
