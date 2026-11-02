//! The request scope: headers of the request being handled, available to code
//! that cannot receive them as an argument.

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use http::HeaderMap;

tokio::task_local! {
    static CURRENT: RequestContext;
}

/// Names of the headers Vercel sets on incoming requests.
pub mod header {
    use http::HeaderName;

    /// The OIDC token of the deployment. A credential: never log it.
    pub const OIDC_TOKEN: HeaderName = HeaderName::from_static("x-vercel-oidc-token");
}

/// The headers of the request being handled.
///
/// Prefer passing headers explicitly. A request scope exists for code that has
/// no way to receive them: an SDK client's token provider, for example, runs
/// inside a library call that knows nothing about the request, yet the OIDC
/// token it needs arrives in the request's `x-vercel-oidc-token` header.
///
/// Wrap each request handler in [`RequestContext::scope`]; code running inside
/// it reads [`RequestContext::current`]. Scopes nest (the innermost wins), end
/// when the future completes, and are not inherited by spawned tasks: scope
/// the spawned future too if it needs the context.
///
/// ```
/// use vercel_headers::{RequestContext, header};
///
/// # async fn run() {
/// let mut headers = http::HeaderMap::new();
/// headers.insert(header::OIDC_TOKEN, "eyJ...".parse().unwrap());
///
/// RequestContext::new(headers)
///     .scope(async {
///         let ctx = RequestContext::current().expect("inside the scope");
///         assert!(ctx.headers().contains_key(header::OIDC_TOKEN));
///     })
///     .await;
///
/// assert!(RequestContext::current().is_none());
/// # }
/// ```
///
/// Cheap to clone. `Debug` prints header names only: values can be
/// credentials.
#[derive(Clone)]
pub struct RequestContext {
    headers: Arc<HeaderMap>,
}

impl RequestContext {
    /// Captures the headers of a request.
    pub fn new(headers: HeaderMap) -> Self {
        Self {
            headers: Arc::new(headers),
        }
    }

    /// The request headers.
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// The context of the innermost enclosing scope, if any.
    pub fn current() -> Option<Self> {
        CURRENT.try_with(Clone::clone).ok()
    }

    /// Runs `future` with this context as [`RequestContext::current`].
    ///
    /// The returned future is `Send` when `future` is.
    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        CURRENT.scope(self, future)
    }
}

impl fmt::Debug for RequestContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestContext")
            .field("headers", &HeaderNames(&self.headers))
            .finish()
    }
}

/// Lists header names, never values.
struct HeaderNames<'a>(&'a HeaderMap);

impl fmt::Debug for HeaderNames<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(token: &'static str) -> RequestContext {
        let mut headers = HeaderMap::new();
        headers.insert(header::OIDC_TOKEN, token.parse().unwrap());
        RequestContext::new(headers)
    }

    fn current_token() -> Option<String> {
        let ctx = RequestContext::current()?;
        let value = ctx.headers().get(header::OIDC_TOKEN)?;
        Some(value.to_str().unwrap().to_owned())
    }

    // @lat: [[tests#vercel-headers#Request scopes nest and do not leak]]
    #[tokio::test]
    async fn scopes_nest_and_do_not_leak() {
        assert_eq!(current_token(), None);

        context("outer")
            .scope(async {
                assert_eq!(current_token().as_deref(), Some("outer"));
                context("inner")
                    .scope(async {
                        assert_eq!(current_token().as_deref(), Some("inner"));
                    })
                    .await;
                assert_eq!(current_token().as_deref(), Some("outer"));

                // Spawned tasks do not inherit the scope.
                let spawned = tokio::spawn(async { current_token() }).await.unwrap();
                assert_eq!(spawned, None);
            })
            .await;

        assert_eq!(current_token(), None);
    }

    #[tokio::test]
    async fn scoped_futures_are_send() {
        fn assert_send<T: Send>(value: T) -> T {
            value
        }
        let future = assert_send(context("sent").scope(async { current_token() }));
        let token = tokio::spawn(future).await.unwrap();
        assert_eq!(token.as_deref(), Some("sent"));
    }

    #[test]
    fn debug_lists_names_only() {
        let printed = format!("{:?}", context("secret-token"));
        assert!(printed.contains("x-vercel-oidc-token"), "{printed}");
        assert!(!printed.contains("secret-token"), "{printed}");
    }
}
