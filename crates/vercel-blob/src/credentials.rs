//! Blob credentials: what a request authenticates with, and where they come
//! from.
//!
//! A client asks its [`BlobCredentialsProvider`] for [`BlobCredentials`]
//! before every request attempt, passing its context (a request's context,
//! for a client from [`BlobClient::with_context`](crate::BlobClient::with_context)).
//! Without one, clients use [`DefaultCredentials`]:
//!
//! 1. with `BLOB_STORE_ID` in the context's environment, the context's
//!    Vercel OIDC token for that store, else the read-write token;
//! 2. else the read-write token from `BLOB_READ_WRITE_TOKEN` or
//!    `VERCEL_BLOB_READ_WRITE_TOKEN`.
//!
//! ```no_run
//! # async fn run(ctx: vercel_blob::vercel_core::Context) -> vercel_blob::Result<()> {
//! use vercel_blob::BlobClient;
//! use vercel_blob::credentials::{self, BlobCredentials};
//!
//! // A fixed read-write token (also `BlobClient::builder(&ctx).token(..)`).
//! let fixed = BlobClient::builder(&ctx)
//!     .credentials(BlobCredentials::read_write("vercel_blob_rw_..."))
//!     .build()?;
//!
//! // Credentials fetched before every attempt, e.g. from a secret store.
//! let fetched = BlobClient::builder(&ctx)
//!     .credentials(credentials::from_fn(|_ctx| async {
//!         let token = String::from("an OIDC token"); // fetch it here
//!         BlobCredentials::new(token, "store_abc123")
//!     }))
//!     .build()?;
//! # drop((fixed, fetched)); Ok(()) }
//! ```

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use vercel_core::token::BoxFuture;
use vercel_core::{Context, Token, TokenProvider};

use crate::{BlobClient, Error, Result, pathname};

const MISSING: &str = "no Blob credentials found: set `BLOB_STORE_ID` (with a Vercel OIDC \
    token) or `BLOB_READ_WRITE_TOKEN` / `VERCEL_BLOB_READ_WRITE_TOKEN`, or pass credentials \
    with `BlobClient::builder(&ctx).token(..)` or `.credentials(..)`";

/// What one request authenticates with: a bearer token and the store it is
/// for.
///
/// The store id builds the store-id header, request ids and pathname URLs.
/// Without one (a token that does not include it), a `get` by pathname
/// looks the blob's URL up first.
///
/// Cheap to clone. `Debug` never prints the token.
#[derive(Clone)]
pub struct BlobCredentials {
    token: Token,
    store_id: Option<String>,
}

impl fmt::Debug for BlobCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlobCredentials")
            .field("token", &self.token)
            .field("store_id", &self.store_id)
            .finish()
    }
}

impl BlobCredentials {
    /// A read-write token (`vercel_blob_rw_<storeId>_...`), for the store
    /// it includes.
    pub fn read_write(token: impl Into<Token>) -> Self {
        let token = token.into();
        let store_id = pathname::store_id(token.expose()).map(str::to_owned);
        Self { token, store_id }
    }

    /// A token for `store_id` (`store_<id>` or `<id>`), such as a Vercel
    /// OIDC token, which includes no store id. Fails if `store_id` is not a
    /// valid store id.
    pub fn new(token: impl Into<Token>, store_id: impl AsRef<str>) -> Result<Self> {
        Ok(Self {
            token: token.into(),
            store_id: Some(normalize_store_id(store_id.as_ref())?),
        })
    }

    /// The bearer token.
    pub fn token(&self) -> &Token {
        &self.token
    }

    /// The store the token is for, if known.
    pub fn store_id(&self) -> Option<&str> {
        self.store_id.as_deref()
    }
}

/// Supplies [`BlobCredentials`] before every request attempt, so
/// short-lived credentials can be refreshed transparently.
///
/// `context` is the client's: the app's, or a request's for a client from
/// [`BlobClient::with_context`](crate::BlobClient::with_context). The
/// returned future is `'static`: clone what it needs out of `context`.
pub trait BlobCredentialsProvider: Send + Sync + 'static {
    /// The credentials for the next request attempt.
    fn credentials(&self, context: &Context) -> BoxFuture<'static, Result<BlobCredentials>>;
}

/// Fixed credentials.
impl BlobCredentialsProvider for BlobCredentials {
    fn credentials(&self, _context: &Context) -> BoxFuture<'static, Result<BlobCredentials>> {
        let credentials = self.clone();
        Box::pin(async move { Ok(credentials) })
    }
}

impl<T: BlobCredentialsProvider + ?Sized> BlobCredentialsProvider for Arc<T> {
    fn credentials(&self, context: &Context) -> BoxFuture<'static, Result<BlobCredentials>> {
        (**self).credentials(context)
    }
}

/// Read-write tokens from a [`TokenProvider`]
/// ([`BlobClientBuilder::token_provider`](crate::BlobClientBuilder::token_provider)).
pub(crate) struct ReadWriteTokens(pub(crate) Arc<dyn TokenProvider>);

impl BlobCredentialsProvider for ReadWriteTokens {
    fn credentials(&self, _context: &Context) -> BoxFuture<'static, Result<BlobCredentials>> {
        let token = self.0.token();
        Box::pin(async move { Ok(BlobCredentials::read_write(token.await?)) })
    }
}

/// A provider from an async closure, called with the client's context.
///
/// ```
/// use vercel_blob::credentials::{self, BlobCredentials};
///
/// let provider = credentials::from_fn(|_ctx| async {
///     Ok(BlobCredentials::read_write("vercel_blob_rw_abc123_secret"))
/// });
/// # drop(provider);
/// ```
pub fn from_fn<F, Fut>(f: F) -> FnCredentials<F>
where
    F: Fn(&Context) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<BlobCredentials>> + Send + 'static,
{
    FnCredentials(f)
}

/// A [`BlobCredentialsProvider`] made by [`from_fn`].
pub struct FnCredentials<F>(F);

impl<F> fmt::Debug for FnCredentials<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FnCredentials")
    }
}

impl<F, Fut> BlobCredentialsProvider for FnCredentials<F>
where
    F: Fn(&Context) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<BlobCredentials>> + Send + 'static,
{
    fn credentials(&self, context: &Context) -> BoxFuture<'static, Result<BlobCredentials>> {
        Box::pin((self.0)(context))
    }
}

// @lat: [[blob#Authentication]]
/// The credentials a client uses unless given others, read from the
/// context on every attempt; see the [module docs](self) for the order.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultCredentials;

impl BlobCredentialsProvider for DefaultCredentials {
    fn credentials(&self, context: &Context) -> BoxFuture<'static, Result<BlobCredentials>> {
        let context = context.clone();
        Box::pin(async move { default_credentials(&context).await })
    }
}

async fn default_credentials(context: &Context) -> Result<BlobCredentials> {
    let env = context.env();
    let read_write = env_token(env)?.map(BlobCredentials::read_write);
    let Some(store_id) = env.get(BlobClient::STORE_ID_ENV_VAR) else {
        return read_write.ok_or_else(|| vercel_core::Error::missing_credentials(MISSING).into());
    };
    let store_id = normalize_store_id(store_id)?;
    match context.oidc_token().await {
        Ok(token) => Ok(BlobCredentials {
            token,
            store_id: Some(store_id),
        }),
        Err(vercel_core::Error::MissingCredentials(why)) => read_write.ok_or_else(|| {
            vercel_core::Error::missing_credentials(format!(
                "`BLOB_STORE_ID` is set but there is no Vercel OIDC token to use with it, and no \
                 `BLOB_READ_WRITE_TOKEN`: {why}"
            ))
            .into()
        }),
        Err(err) => Err(err.into()),
    }
}

/// The read-write token from the first of [`BlobClient::TOKEN_ENV_VARS`]
/// that is set.
fn env_token(env: &vercel_core::env::Env) -> Result<Option<Token>> {
    for name in BlobClient::TOKEN_ENV_VARS {
        if let Some(token) = env.token(name)? {
            return Ok(Some(token));
        }
    }
    Ok(None)
}

/// A store id as `BLOB_STORE_ID` gives it, `store_<id>` or `<id>`; it must
/// be a host label, as it is part of the store's host name.
fn normalize_store_id(raw: &str) -> Result<String> {
    let raw = raw.trim();
    let id = raw.strip_prefix("store_").unwrap_or(raw);
    if id.is_empty() || !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
        return Err(Error::Core(vercel_core::Error::config(format!(
            "invalid store id: {raw:?}"
        ))));
    }
    Ok(id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_ids_drop_the_prefix() {
        assert_eq!(normalize_store_id("store_abc123").unwrap(), "abc123");
        assert_eq!(normalize_store_id(" abc-123 ").unwrap(), "abc-123");
        for bad in ["", "store_", "a/b", "a.b"] {
            assert!(normalize_store_id(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn read_write_tokens_include_their_store() {
        let creds = BlobCredentials::read_write("vercel_blob_rw_abc123_secret");
        assert_eq!(creds.store_id(), Some("abc123"));
        assert_eq!(BlobCredentials::read_write("opaque").store_id(), None);
        assert!(!format!("{creds:?}").contains("secret"));
        assert!(BlobCredentials::new("t", "a/b").is_err());
    }
}
