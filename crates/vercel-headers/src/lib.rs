//! The current request's headers, shared by the Vercel Rust SDKs.
//!
//! <div class="warning">
//!
//! **Experimental alpha.** This SDK is in early development and is published
//! only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
//! alpha, may change the API or behaviour incompatibly, and it is not yet
//! recommended for production use. Cargo can update between alpha releases, so
//! pin an exact version (`=0.1.0-alpha.N`) and read the
//! [release notes](https://github.com/vercel/vercel-rs/releases) before
//! upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).
//!
//! </div>
//!
//! On Vercel, each function request carries headers the SDKs need: the
//! deployment's OIDC token (`x-vercel-oidc-token`), the request id
//! (`x-vercel-id`), Flags' config versions and so on. Passing the headers to
//! each call stays the default; [`RequestContext::scope`] is for code that
//! cannot see them, such as an SDK client resolving credentials through
//! `vercel_core::TokenProvider`. Scope once per request, and every SDK crate
//! sees the same headers:
//!
//! ```
//! # async fn handle(headers: http::HeaderMap) {
//! use vercel_headers::RequestContext;
//!
//! RequestContext::new(headers)
//!     .scope(async {
//!         // Any SDK call in here sees this request's headers.
//!         let id = RequestContext::current().and_then(|ctx| ctx.header("x-vercel-id").map(str::to_owned));
//!         # drop(id);
//!     })
//!     .await;
//! # }
//! ```
//!
//! The scope is a tokio task-local: it follows the future, not the thread.
//! **`tokio::spawn` inside a scope does not inherit it.** Wrap the spawned
//! future in the scope again, or it runs without a request:
//!
//! ```
//! # async fn handle() {
//! use vercel_headers::RequestContext;
//!
//! # let work = async {};
//! let task = match RequestContext::current() {
//!     Some(ctx) => tokio::spawn(ctx.scope(work)),
//!     None => tokio::spawn(work),
//! };
//! # drop(task);
//! # }
//! ```
//!
//! Only Vercel sets these headers. Where clients can reach the application
//! directly, scope only requests that came through Vercel: any client could
//! send them.
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::fmt;
use std::sync::Arc;

use http::HeaderMap;

tokio::task_local! {
    static CURRENT: RequestContext;
}

// @lat: [[architecture#Crates#vercel-headers]]
/// The headers of the request being handled.
///
/// Cheap to clone (an `Arc` inside). `Debug` prints header names, never
/// values: some, like `x-vercel-oidc-token`, are credentials.
#[derive(Clone, Default)]
pub struct RequestContext {
    headers: Arc<HeaderMap>,
}

impl RequestContext {
    /// The context of a request with these headers.
    pub fn new(headers: HeaderMap) -> Self {
        Self {
            headers: Arc::new(headers),
        }
    }

    /// The context of a request with these headers, copied.
    pub fn from_headers(headers: &HeaderMap) -> Self {
        Self::new(headers.clone())
    }

    /// The request's headers.
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// The value of the header `name`, if present, non-empty and visible
    /// ASCII.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
    }

    /// Runs `future` with this context as [`current`](Self::current), also
    /// across its `.await`s. Futures it spawns do not inherit it.
    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        CURRENT.scope(self, future)
    }

    /// Runs the synchronous `f` with this context as
    /// [`current`](Self::current): for code inside a request that is not a
    /// future, such as a callback or `spawn_blocking` work.
    ///
    /// ```
    /// use vercel_headers::RequestContext;
    ///
    /// let ctx = RequestContext::new(http::HeaderMap::new());
    /// assert!(ctx.sync_scope(|| RequestContext::current().is_some()));
    /// assert!(RequestContext::current().is_none());
    /// ```
    pub fn sync_scope<R>(self, f: impl FnOnce() -> R) -> R {
        CURRENT.sync_scope(self, f)
    }

    /// The context of the enclosing [`scope`](Self::scope) or
    /// [`sync_scope`](Self::sync_scope), if any.
    pub fn current() -> Option<Self> {
        CURRENT.try_with(Clone::clone).ok()
    }
}

impl From<HeaderMap> for RequestContext {
    fn from(headers: HeaderMap) -> Self {
        Self::new(headers)
    }
}

impl fmt::Debug for RequestContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut names: Vec<&str> = self.headers.keys().map(|name| name.as_str()).collect();
        names.sort_unstable();
        f.debug_struct("RequestContext")
            .field("headers", &names)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn context(id: &str) -> RequestContext {
        let mut headers = HeaderMap::new();
        headers.insert("x-vercel-id", id.parse().unwrap());
        headers.insert("x-vercel-oidc-token", "secret".parse().unwrap());
        RequestContext::new(headers)
    }

    fn current_id() -> Option<String> {
        RequestContext::current().and_then(|ctx| ctx.header("x-vercel-id").map(str::to_owned))
    }

    // @lat: [[tests#vercel-headers#Contexts stay with their scope]]
    #[tokio::test]
    async fn contexts_stay_with_their_scope() {
        assert_eq!(current_id(), None);
        let seen = context("a")
            .scope(async {
                tokio::task::yield_now().await;
                let inner = context("b").scope(async { current_id() }).await;
                (current_id(), inner)
            })
            .await;
        assert_eq!(seen, (Some("a".into()), Some("b".into())));
        assert_eq!(current_id(), None);
        // Spawned tasks do not inherit the scope unless wrapped again.
        let (plain, wrapped) = context("c")
            .scope(async {
                let plain = tokio::spawn(async { current_id() });
                let ctx = RequestContext::current().unwrap();
                let wrapped = tokio::spawn(ctx.scope(async { current_id() }));
                (plain.await.unwrap(), wrapped.await.unwrap())
            })
            .await;
        assert_eq!(plain, None);
        assert_eq!(wrapped.as_deref(), Some("c"));
        // Synchronous code enters it with `sync_scope`, also on the
        // blocking pool.
        assert_eq!(context("d").sync_scope(current_id).as_deref(), Some("d"));
        let ctx = context("e");
        let blocking = tokio::task::spawn_blocking(move || ctx.sync_scope(current_id));
        assert_eq!(blocking.await.unwrap().as_deref(), Some("e"));
        assert_eq!(current_id(), None);
    }

    #[test]
    fn debug_never_prints_values() {
        let debug = format!("{:?}", context("a"));
        assert_eq!(
            debug,
            r#"RequestContext { headers: ["x-vercel-id", "x-vercel-oidc-token"] }"#
        );
    }

    #[test]
    fn scoped_futures_are_send_and_static() {
        fn assert_send_static<T: Send + 'static>(_: &T) {}
        assert_send_static(&RequestContext::default().scope(async {}));
    }
}

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
