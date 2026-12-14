use std::fmt;
use std::sync::Arc;

use vercel_core::Context;

use crate::Result;
use crate::exchange::ExchangeRequest;

// @lat: [[oidc#OIDC Client]]
/// Exchanges OIDC tokens at Vercel's OIDC issuer.
///
/// Cheap to clone. Build one from the app's [`Context`] and derive a
/// request's with [`with_context`](Self::with_context), so the request's
/// token is the one exchanged.
#[derive(Clone)]
pub struct OidcClient {
    pub(crate) inner: Arc<Inner>,
    pub(crate) context: Context,
}

pub(crate) struct Inner {
    /// `<oidc_url>/~token`.
    token_url: String,
    pub(crate) http: reqwest::Client,
    #[cfg(feature = "verify")]
    pub(crate) verifier: vercel_jwt::Verifier,
}

impl fmt::Debug for OidcClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcClient")
            .field("token_url", &self.inner.token_url)
            .field("context", &self.context)
            .finish()
    }
}

impl OidcClient {
    /// Vercel's OIDC issuer.
    pub const DEFAULT_OIDC_URL: &str = "https://oidc.vercel.com";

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
            inner: Arc::clone(&self.inner),
            context: context.clone(),
        }
    }

    /// Exchanges the context's OIDC token (or one given with
    /// [`ExchangeRequest::token`]) for one with this audience. The exchanged
    /// token expires when the original does. Every call exchanges again:
    /// nothing is cached.
    pub fn exchange(&self, audience: impl Into<String>) -> ExchangeRequest {
        ExchangeRequest::new(
            self.context.clone(),
            self.inner.token_url.clone(),
            self.inner.http.clone(),
            audience.into(),
        )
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
    /// Uses this OIDC issuer instead of [`OidcClient::DEFAULT_OIDC_URL`],
    /// for exchanges and (feature `verify`) its signing keys. The issuers
    /// verified tokens must carry stay Vercel's own.
    pub fn oidc_url(mut self, url: impl Into<String>) -> Self {
        self.oidc_url = Some(url.into());
        self
    }

    /// Builds the client. Fails if the [`oidc_url`](Self::oidc_url) is not
    /// a URL, or the context's pool cannot be built.
    pub fn build(self) -> Result<OidcClient> {
        let http = self.context.http_client()?;
        let url = self
            .oidc_url
            .unwrap_or_else(|| OidcClient::DEFAULT_OIDC_URL.to_owned());
        let invalid = || vercel_core::Error::config(format!("invalid Vercel OIDC URL: {url}"));
        let oidc_url = reqwest::Url::parse(&url).map_err(|_| invalid())?;
        let mut token_url = oidc_url.clone();
        token_url
            .path_segments_mut()
            .map_err(|_| invalid())?
            .pop_if_empty()
            .push("~token");
        Ok(OidcClient {
            inner: Arc::new(Inner {
                token_url: token_url.into(),
                #[cfg(feature = "verify")]
                verifier: crate::verify::verifier(&http, &oidc_url),
                http,
            }),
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
        let oidc = OidcClient::new(&ctx).unwrap();
        assert_eq!(oidc.inner.token_url, "https://oidc.vercel.com/~token");
    }
}
