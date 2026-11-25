//! Synchronous Drives API (feature `blocking`).
//!
//! The same client, builders and names as the async API, but `.send()`
//! returns the result directly:
//!
//! ```no_run
//! # fn run() -> vercel_drives::Result<()> {
//! use vercel_drives::blocking::DriveClient;
//! use vercel_drives::vercel_core::blocking::Context;
//!
//! let drives = DriveClient::new(&Context::from_env()?)?;
//! let cache = drives.get_or_create("cache").send()?;
//! for drive in drives.list().drives() {
//!     println!("{}", drive?.name);
//! }
//! # drop(cache); Ok(()) }
//! ```
//!
//! Clients run on a [`vercel_core::blocking::Context`]: one background
//! thread with the connection pool it drives, shared by every blocking SDK
//! client built from it. Each call runs the async implementation there and
//! parks the calling thread until the result arrives; there is one
//! implementation, not two.

use std::fmt;
use std::time::Duration;

use vercel_core::RetryPolicy;
use vercel_core::blocking::Runtime;

use crate::credentials::DriveCredentialsProvider;
use crate::{Drive, GetOrCreateDrive, ListPage, Region, Result, SortBy, SortOrder};

/// A synchronous Vercel Drives client; see the [module docs](self).
///
/// Cheap to clone and `Send + Sync`; clones share one runtime and pool.
#[derive(Clone)]
pub struct DriveClient {
    inner: crate::DriveClient,
    rt: Runtime,
}

impl fmt::Debug for DriveClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("blocking::DriveClient")
            .field(&self.inner)
            .finish()
    }
}

impl DriveClient {
    /// Starts configuring a client built from `context`; see
    /// [`crate::DriveClient::builder`].
    pub fn builder(context: &vercel_core::blocking::Context) -> DriveClientBuilder {
        DriveClientBuilder {
            inner: crate::DriveClient::builder(context.context()),
            rt: context.runtime().clone(),
        }
    }

    /// A client built from `context`, like [`crate::DriveClient::new`].
    pub fn new(context: &vercel_core::blocking::Context) -> Result<Self> {
        Self::builder(context).build()
    }

    /// This client with `context` instead, typically a request's; see
    /// [`crate::DriveClient::with_context`].
    pub fn with_context(&self, context: &vercel_core::blocking::Context) -> Self {
        Self {
            inner: self.inner.with_context(context.context()),
            rt: context.runtime().clone(),
        }
    }

    /// Looks a Drive up; see [`crate::DriveClient::get`].
    pub fn get(&self, name_or_id: impl Into<String>) -> ops::GetRequest {
        ops::GetRequest::wrap(self.inner.get(name_or_id), &self.rt)
    }

    /// Gets or creates a Drive; see [`crate::DriveClient::get_or_create`].
    pub fn get_or_create(&self, name: impl Into<String>) -> ops::GetOrCreateRequest {
        ops::GetOrCreateRequest::wrap(self.inner.get_or_create(name), &self.rt)
    }

    /// Forks a Drive; see [`crate::DriveClient::fork`].
    pub fn fork(&self, source: impl Into<String>, name: impl Into<String>) -> ops::ForkRequest {
        ops::ForkRequest::wrap(self.inner.fork(source, name), &self.rt)
    }

    /// Deletes a Drive; see [`crate::DriveClient::delete`].
    pub fn delete(&self, name: impl Into<String>) -> ops::DeleteRequest {
        ops::DeleteRequest::wrap(self.inner.delete(name), &self.rt)
    }

    /// Lists Drives; see [`crate::DriveClient::list`].
    pub fn list(&self) -> ops::ListRequest {
        ops::ListRequest::wrap(self.inner.list(), &self.rt)
    }
}

/// Configures a blocking [`DriveClient`]; the setters of
/// [`crate::DriveClientBuilder`].
#[must_use]
#[derive(Debug)]
pub struct DriveClientBuilder {
    inner: crate::DriveClientBuilder,
    rt: Runtime,
}

impl DriveClientBuilder {
    /// See [`crate::DriveClientBuilder::credentials`].
    pub fn credentials(mut self, provider: impl DriveCredentialsProvider) -> Self {
        self.inner = self.inner.credentials(provider);
        self
    }

    /// See [`crate::DriveClientBuilder::api_url`].
    pub fn api_url(mut self, url: impl Into<String>) -> Self {
        self.inner = self.inner.api_url(url);
        self
    }

    /// See [`crate::DriveClientBuilder::timeout`].
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.timeout(timeout);
        self
    }

    /// See [`crate::DriveClientBuilder::retry`].
    pub fn retry(mut self, retry: RetryPolicy) -> Self {
        self.inner = self.inner.retry(retry);
        self
    }

    /// See [`crate::DriveClientBuilder::region`].
    pub fn region(mut self, region: impl Into<Region>) -> Self {
        self.inner = self.inner.region(region);
        self
    }

    /// Builds the client.
    pub fn build(self) -> Result<DriveClient> {
        Ok(DriveClient {
            inner: self.inner.build()?,
            rt: self.rt,
        })
    }
}

/// An [`Iterator`] of [`ListPage`]s. Created by [`ops::ListRequest::pages`].
#[must_use = "iterators do nothing unless consumed"]
pub struct ListPages {
    inner: Option<crate::ListPages>,
    rt: Runtime,
}

impl Iterator for ListPages {
    type Item = Result<ListPage>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut pages = self.inner.take()?;
        match self.rt.run(async move {
            let page = pages.next_page().await;
            (page, pages)
        }) {
            Ok((page, pages)) => {
                self.inner = page.is_some().then_some(pages);
                page
            }
            Err(err) => Some(Err(err.into())),
        }
    }
}

impl fmt::Debug for ListPages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("blocking::ListPages")
            .field("done", &self.inner.is_none())
            .finish()
    }
}

/// An [`Iterator`] of every [`Drive`] across pages. Created by
/// [`ops::ListRequest::drives`].
///
/// Each page is fetched with one blocking call; a failed page is an `Err`
/// item and ends the iterator.
#[must_use = "iterators do nothing unless consumed"]
pub struct ListDrives {
    pages: ListPages,
    page: std::vec::IntoIter<Drive>,
}

impl Iterator for ListDrives {
    type Item = Result<Drive>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(drive) = self.page.next() {
                return Some(Ok(drive));
            }
            match self.pages.next()? {
                Ok(page) => self.page = page.drives.into_iter(),
                Err(err) => return Some(Err(err)),
            }
        }
    }
}

impl fmt::Debug for ListDrives {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("blocking::ListDrives")
            .field("pages", &self.pages)
            .field("buffered", &self.page.len())
            .finish()
    }
}

pub mod ops {
    //! Blocking request builders: the same setters as [`crate::ops`], with a
    //! synchronous `send()`.

    use super::*;

    /// Defines a blocking builder wrapping an async one, forwarding the
    /// listed setters and running `send()` on the client's runtime.
    macro_rules! blocking_request {
        (
            $(#[$doc:meta])*
            $name:ident -> $output:ty;
            $( $(#[$setter_doc:meta])* fn $setter:ident($($arg:ident: $ty:ty),*); )*
        ) => {
            $(#[$doc])*
            #[derive(Clone, Debug)]
            #[must_use = "requests do nothing until you call `send`"]
            pub struct $name {
                inner: crate::ops::$name,
                rt: Runtime,
            }

            impl $name {
                pub(crate) fn wrap(inner: crate::ops::$name, rt: &Runtime) -> Self {
                    Self { inner, rt: rt.clone() }
                }

                $(
                    $(#[$setter_doc])*
                    pub fn $setter(self, $($arg: $ty),*) -> Self {
                        Self { inner: self.inner.$setter($($arg),*), rt: self.rt }
                    }
                )*

                /// Sends the request and waits for the result.
                pub fn send(self) -> Result<$output> {
                    self.rt.block_on(self.inner.send())
                }
            }
        };
    }

    blocking_request! {
        /// Looks a Drive up; see [`crate::ops::GetRequest`].
        GetRequest -> Drive;
        /// Overrides the client's per-attempt timeout.
        fn timeout(timeout: Duration);
    }

    blocking_request! {
        /// Gets or creates a Drive; see [`crate::ops::GetOrCreateRequest`].
        GetOrCreateRequest -> GetOrCreateDrive;
        /// The maximum size of a new Drive.
        fn max_size_bytes(max_size_bytes: u64);
        /// The region of a new Drive.
        fn region(region: impl Into<Region>);
        /// Overrides the client's per-attempt timeout.
        fn timeout(timeout: Duration);
    }

    blocking_request! {
        /// Forks a Drive; see [`crate::ops::ForkRequest`].
        ForkRequest -> Drive;
        /// Overrides the client's per-attempt timeout.
        fn timeout(timeout: Duration);
    }

    blocking_request! {
        /// Deletes a Drive; see [`crate::ops::DeleteRequest`].
        DeleteRequest -> Drive;
        /// Overrides the client's per-attempt timeout.
        fn timeout(timeout: Duration);
    }

    blocking_request! {
        /// Lists one page of Drives; see [`crate::ops::ListRequest`].
        ListRequest -> ListPage;
        /// Orders Drives by `by`, in `order`.
        fn sort(by: SortBy, order: SortOrder);
        /// Only lists Drives whose name starts with `prefix`.
        fn name_prefix(prefix: impl Into<String>);
        /// Maximum Drives per page.
        fn limit(limit: u32);
        /// Continues from a previous page's cursor.
        fn cursor(cursor: impl Into<String>);
        /// Overrides the client's per-attempt timeout.
        fn timeout(timeout: Duration);
    }

    impl ListRequest {
        /// Every page, fetched lazily; see [`crate::ops::ListRequest::pages`].
        pub fn pages(self) -> super::ListPages {
            super::ListPages {
                inner: Some(self.inner.pages()),
                rt: self.rt,
            }
        }

        /// Every Drive across pages; see [`crate::ops::ListRequest::drives`].
        pub fn drives(self) -> super::ListDrives {
            super::ListDrives {
                pages: self.pages(),
                page: Vec::new().into_iter(),
            }
        }
    }
}
