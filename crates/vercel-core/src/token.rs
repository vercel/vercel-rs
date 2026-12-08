//! Credentials: the zeroizing, redacting [`Token`] type and the
//! [`TokenProvider`] abstraction.
//!
//! # Memory handling
//!
//! A [`Token`] keeps its secret in a [`secrecy::SecretString`], which wipes the
//! bytes with volatile writes when the last clone is dropped, and is never
//! printed by `Debug`. This protects the long-lived copy a client holds.
//!
//! It cannot protect copies outside our control: the process environment (for
//! tokens read from env vars), and the transient `Authorization` header buffers
//! inside reqwest, hyper and rustls while a request is in flight. Treat
//! zeroization as defence-in-depth, not a guarantee.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use secrecy::zeroize::Zeroize;
use secrecy::{ExposeSecret, SecretString};

use crate::{Error, Result};

/// A boxed, `Send` future. Used instead of `async-trait` to keep traits
/// object-safe without an extra proc-macro dependency.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Implements `IntoFuture` for request builders by boxing `send()`, so the
/// future type is nameable and stays `Send + 'static`. `crate::Result` is the
/// invoking crate's.
#[doc(hidden)]
#[macro_export]
#[allow(clippy::crate_in_macro_def)]
macro_rules! into_future {
    ($($request:ty => $output:ty),* $(,)?) => {$(
        impl ::std::future::IntoFuture for $request {
            type Output = crate::Result<$output>;
            type IntoFuture = $crate::token::BoxFuture<'static, crate::Result<$output>>;

            fn into_future(self) -> Self::IntoFuture {
                Box::pin(self.send())
            }
        }
    )*};
}

/// A bearer token.
///
/// - Cheap to clone: clones share one allocation.
/// - Zeroized when the last clone is dropped.
/// - `Debug` prints `Token("***")`; there is no `Display`, `PartialEq` or
///   `Serialize`. Read the value only with [`Token::expose`].
///
/// ```
/// use vercel_core::Token;
///
/// let token = Token::from(String::from("vercel_blob_rw_secret"));
/// assert_eq!(format!("{token:?}"), "Token(\"***\")");
/// assert_eq!(token.expose(), "vercel_blob_rw_secret");
/// ```
#[derive(Clone)]
pub struct Token(Arc<SecretString>);

impl Token {
    /// Wraps a token, taking ownership so the source buffer can be wiped.
    pub fn new(token: impl Into<String>) -> Self {
        Self(Arc::new(take_secret(token.into())))
    }

    /// Returns the secret value. Call it only where the value is sent (e.g. when
    /// building the `Authorization` header); never log or copy it.
    pub fn expose(&self) -> &str {
        self.0.expose_secret()
    }
}

/// Moves a `String` into a `SecretString` without leaving an unwiped copy.
///
/// Converting a `String` directly can reallocate when it has spare capacity,
/// freeing the old buffer unwiped. Instead, copy into an exact-size secret and
/// zeroize the original, spare capacity included.
fn take_secret(mut source: String) -> SecretString {
    let secret = SecretString::from(source.as_str());
    source.zeroize();
    secret
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(\"***\")")
    }
}

impl From<String> for Token {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for Token {
    fn from(value: &str) -> Self {
        Self(Arc::new(SecretString::from(value)))
    }
}

/// Supplies bearer tokens for outgoing requests.
///
/// Called before every request attempt, so implementations can refresh
/// short-lived credentials (e.g. OIDC tokens) transparently.
///
/// The returned future is `'static`: it must not borrow `self`, so it can be
/// spawned or held across `.await`s independently of the provider. Clone what
/// it needs (e.g. an `Arc`) into the future.
pub trait TokenProvider: Send + Sync + 'static {
    /// Resolves the token to use for the next request.
    fn token(&self) -> BoxFuture<'static, Result<Token>>;
}

impl TokenProvider for Token {
    fn token(&self) -> BoxFuture<'static, Result<Token>> {
        let token = self.clone();
        Box::pin(async move { Ok(token) })
    }
}

impl<T: TokenProvider + ?Sized> TokenProvider for Arc<T> {
    fn token(&self) -> BoxFuture<'static, Result<Token>> {
        (**self).token()
    }
}

/// Reads a token from the first non-empty environment variable on every call.
#[derive(Clone, Debug)]
pub struct EnvToken {
    vars: &'static [&'static str],
    hint: &'static str,
}

impl EnvToken {
    /// Creates a provider that reads `vars` in order. `hint` is used in the
    /// error message when none is set.
    pub const fn new(vars: &'static [&'static str], hint: &'static str) -> Self {
        Self { vars, hint }
    }

    /// Resolves the token synchronously.
    ///
    /// Values are read with [`crate::env::token`], so no unwiped copy is left
    /// behind, even for values that are not valid UTF-8 (which are an error).
    pub fn resolve(&self) -> Result<Token> {
        for var in self.vars {
            if let Some(token) = crate::env::token(var)? {
                return Ok(token);
            }
        }
        Err(Error::missing_credentials(self.hint))
    }
}

impl TokenProvider for EnvToken {
    fn token(&self) -> BoxFuture<'static, Result<Token>> {
        let result = self.resolve();
        Box::pin(async move { result })
    }
}

/// Adapts an async closure into a [`TokenProvider`].
///
/// ```
/// # use vercel_core::token::{from_fn, Token};
/// let provider = from_fn(|| async { Ok(Token::from("secret")) });
/// ```
pub fn from_fn<F, Fut>(f: F) -> FnProvider<F>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Token>> + Send + 'static,
{
    FnProvider(f)
}

/// See [`from_fn`].
#[derive(Clone)]
pub struct FnProvider<F>(F);

impl<F> fmt::Debug for FnProvider<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FnProvider")
    }
}

impl<F, Fut> TokenProvider for FnProvider<F>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Token>> + Send + 'static,
{
    fn token(&self) -> BoxFuture<'static, Result<Token>> {
        Box::pin((self.0)())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // @lat: [[tests#vercel-core#Token Debug is redacted]]
    #[test]
    fn debug_is_redacted() {
        let token = Token::from("super-secret");
        assert_eq!(format!("{token:?}"), "Token(\"***\")");
        assert_eq!(token.expose(), "super-secret");
    }

    // @lat: [[tests#vercel-core#Token memory is zeroized on drop]]
    #[test]
    fn storage_zeroizes_on_drop() {
        // Compile-time proof that the storage wipes itself on drop: removing
        // zeroization from `Token`'s inner type fails to build this test.
        fn assert_zeroize_on_drop<T: secrecy::zeroize::ZeroizeOnDrop + ?Sized>(_: &T) {}
        let token = Token::from(String::from("super-secret"));
        assert_zeroize_on_drop(&*token.0);

        // Clones share one allocation, so exactly one copy gets wiped.
        let clone = token.clone();
        assert!(Arc::ptr_eq(&token.0, &clone.0));
        assert_eq!(Arc::strong_count(&token.0), 2);
    }

    #[tokio::test]
    async fn provider_futures_are_static() {
        // Spawned after the provider is dropped: the future must own its data.
        let future = {
            let provider = from_fn(|| async { Ok(Token::from("from-fn")) });
            provider.token()
        };
        let token = tokio::spawn(future).await.unwrap().unwrap();
        assert_eq!(token.expose(), "from-fn");

        let future = {
            let provider: Arc<dyn TokenProvider> = Arc::new(Token::from("static"));
            provider.token()
        };
        assert_eq!(
            tokio::spawn(future).await.unwrap().unwrap().expose(),
            "static"
        );
    }

    #[test]
    fn take_secret_preserves_value_with_spare_capacity() {
        let mut source = String::with_capacity(64);
        source.push_str("super-secret");
        let secret = take_secret(source);
        assert_eq!(secret.expose_secret(), "super-secret");
    }
}
