//! Synchronous API (feature `blocking`).
//!
//! The same client, builders and names as the async API, but `.send()`
//! returns the result directly. For scripts, CLIs and other code without an
//! async runtime:
//!
//! ```no_run
//! # fn run() -> vercel_flags_core::Result<()> {
//! use serde_json::json;
//! use vercel_flags_core::blocking::FlagsClient;
//!
//! let client = FlagsClient::from_env()?;
//! let sale = client
//!     .evaluate("summer-sale", false)
//!     .entities(&json!({ "user": { "id": "u1" } }))
//!     .send();
//! println!("{}", sale.value());
//! client.shutdown(); // sends pending usage reports
//! # Ok(()) }
//! ```
//!
//! Each client runs the async implementation on one background thread with a
//! `current_thread` runtime, shared by its clones; it exits when the last
//! clone is dropped.

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use http::HeaderMap;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use vercel_core::{RetryPolicy, TlsConfig, Token, TokenProvider};

use crate::{Datafile, Error, Evaluation, MetricEnvironment, Result, Snapshot};

/// A synchronous Vercel Flags client; see the [module docs](self).
///
/// Cheap to clone and `Send + Sync`; clones share one runtime and pool.
#[derive(Clone)]
pub struct FlagsClient {
    inner: crate::FlagsClient,
    rt: Rt,
}

impl fmt::Debug for FlagsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("blocking::FlagsClient")
            .field(&self.inner)
            .finish()
    }
}

impl FlagsClient {
    /// Starts configuring a client.
    pub fn builder() -> FlagsClientBuilder {
        FlagsClientBuilder::default()
    }

    /// A client configured like [`crate::FlagsClient::from_env`].
    pub fn from_env() -> Result<Self> {
        Self::builder().build()
    }

    /// Evaluates `key`; see [`crate::FlagsClient::evaluate`]. `T: Clone`
    /// lets the default be served even if the runtime thread cannot run the
    /// call (for example when called from that thread).
    pub fn evaluate<T>(&self, key: impl Into<String>, default: T) -> EvaluateRequest<T>
    where
        T: DeserializeOwned + Clone + Send + 'static,
    {
        EvaluateRequest {
            fallback: default.clone(),
            inner: self.inner.evaluate(key, default),
            rt: self.rt.clone(),
        }
    }

    /// Evaluates several flags; see [`crate::FlagsClient::bulk_evaluate`].
    pub fn bulk_evaluate<I, K>(&self, flags: I) -> BulkEvaluateRequest
    where
        I: IntoIterator<Item = (K, Value)>,
        K: Into<String>,
    {
        BulkEvaluateRequest {
            inner: self.inner.bulk_evaluate(flags),
            rt: self.rt.clone(),
        }
    }

    /// Takes a [`Snapshot`], which evaluates synchronously; see
    /// [`crate::FlagsClient::snapshot`].
    pub fn snapshot(&self) -> SnapshotRequest {
        SnapshotRequest {
            inner: self.inner.snapshot(),
            rt: self.rt.clone(),
        }
    }

    /// The current datafile; see [`crate::FlagsClient::datafile`].
    pub fn datafile(&self) -> Result<Datafile> {
        let client = self.inner.clone();
        self.rt.block_on(async move { client.datafile().await })
    }

    /// Loads the datafile now; see [`crate::FlagsClient::initialize`].
    pub fn initialize(&self) -> Result<()> {
        let client = self.inner.clone();
        self.rt.block_on(async move { client.initialize().await })
    }

    /// Keeps definitions current on the client's runtime until the returned
    /// guard is dropped; see [`crate::FlagsClient::sync`].
    pub fn sync(&self) -> SyncGuard {
        SyncGuard {
            task: self.rt.0.handle.spawn(self.inner.sync()),
        }
    }

    /// Finishes background work and pending usage reports; blocks until then.
    pub fn flush(&self) {
        let _ = self.rt.run(self.inner.flush());
    }

    /// Stops `sync` and sends every pending report now.
    pub fn shutdown(&self) {
        let client = self.inner.clone();
        let _ = self.rt.run(async move { client.shutdown().await });
    }
}

/// Runs `sync` on a blocking client's runtime; dropping it stops syncing.
#[must_use = "syncing stops when the guard is dropped"]
pub struct SyncGuard {
    task: tokio::task::JoinHandle<()>,
}

impl fmt::Debug for SyncGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SyncGuard")
    }
}

impl Drop for SyncGuard {
    fn drop(&mut self) {
        self.task.abort();
    }
}

macro_rules! context_setters {
    () => {
        /// The evaluation context; see [`crate::ops::EvaluateRequest::entities`].
        pub fn entities(mut self, entities: &impl Serialize) -> Self {
            self.inner = self.inner.entities(entities);
            self
        }

        /// The incoming request's headers; see
        /// [`crate::ops::EvaluateRequest::headers`].
        pub fn headers(mut self, headers: &HeaderMap) -> Self {
            self.inner = self.inner.headers(headers);
            self
        }
    };
}

/// Evaluates one flag. Created by [`FlagsClient::evaluate`].
#[must_use = "requests do nothing until sent"]
pub struct EvaluateRequest<T> {
    inner: crate::ops::EvaluateRequest<T>,
    fallback: T,
    rt: Rt,
}

impl<T: DeserializeOwned + Clone + Send + 'static> EvaluateRequest<T> {
    context_setters!();

    /// Evaluates the flag. Never fails: errors serve the default.
    pub fn send(self) -> Evaluation<T> {
        let Self {
            inner,
            fallback,
            rt,
        } = self;
        rt.run(inner.send()).unwrap_or_else(|err| {
            Evaluation::from_error(
                fallback,
                crate::EvaluationError::Unavailable(err.to_string().into()),
            )
        })
    }
}

impl<T> fmt::Debug for EvaluateRequest<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("blocking::EvaluateRequest")
            .field(&self.inner)
            .finish()
    }
}

/// Evaluates several flags. Created by [`FlagsClient::bulk_evaluate`].
#[derive(Debug)]
#[must_use = "requests do nothing until sent"]
pub struct BulkEvaluateRequest {
    inner: crate::ops::BulkEvaluateRequest,
    rt: Rt,
}

impl BulkEvaluateRequest {
    context_setters!();

    /// Evaluates every flag, keyed by flag key.
    pub fn send(self) -> HashMap<String, Evaluation<Value>> {
        let Self { inner, rt } = self;
        rt.run(inner.send()).unwrap_or_default()
    }
}

/// Takes a snapshot. Created by [`FlagsClient::snapshot`].
#[derive(Debug)]
#[must_use = "requests do nothing until sent"]
pub struct SnapshotRequest {
    inner: crate::ops::SnapshotRequest,
    rt: Rt,
}

impl SnapshotRequest {
    /// The incoming request's headers.
    pub fn headers(mut self, headers: &HeaderMap) -> Self {
        self.inner = self.inner.headers(headers);
        self
    }

    /// Takes the snapshot. Never fails: without definitions it serves
    /// defaults and reports why in [`Snapshot::error`].
    pub fn send(self) -> Snapshot {
        let Self { inner, rt } = self;
        rt.run(inner.send())
            .unwrap_or_else(|err| Snapshot::unavailable(Arc::new(err)))
    }
}

/// Configures a blocking [`FlagsClient`]; the same options as
/// [`crate::FlagsClientBuilder`], except that the pool is always built for the
/// client's own runtime.
#[derive(Debug, Default)]
#[must_use]
pub struct FlagsClientBuilder {
    inner: crate::FlagsClientBuilder,
    tls: Option<TlsConfig>,
    http_client_builder: Option<reqwest::ClientBuilder>,
}

macro_rules! forward {
    ($($(#[$doc:meta])* $name:ident($($arg:ident: $ty:ty),*);)*) => {
        $(
            $(#[$doc])*
            pub fn $name(mut self, $($arg: $ty),*) -> Self {
                self.inner = self.inner.$name($($arg),*);
                self
            }
        )*
    };
}

impl FlagsClientBuilder {
    forward! {
        /// See [`crate::FlagsClientBuilder::env`].
        env(env: vercel_core::env::Env);
        /// See [`crate::FlagsClientBuilder::sdk_key`].
        sdk_key(key: impl Into<Token>);
        /// See [`crate::FlagsClientBuilder::token_provider`].
        token_provider(provider: impl TokenProvider);
        /// See [`crate::FlagsClientBuilder::project`].
        project(project_id: impl Into<String>);
        /// See [`crate::FlagsClientBuilder::datafile`].
        datafile(datafile: Datafile);
        /// See [`crate::FlagsClientBuilder::timeout`].
        timeout(timeout: Duration);
        /// See [`crate::FlagsClientBuilder::retry`].
        retry(retry: RetryPolicy);
        /// See [`crate::FlagsClientBuilder::api_url`].
        api_url(url: impl Into<String>);
        /// See [`crate::FlagsClientBuilder::stale_while_revalidate`].
        stale_while_revalidate(window: Duration);
        /// See [`crate::FlagsClientBuilder::stale_if_error`].
        stale_if_error(window: Duration);
        /// See [`crate::FlagsClientBuilder::version_headers`].
        version_headers(enabled: bool);
        /// See [`crate::FlagsClientBuilder::client_name`].
        client_name(name: impl Into<String>);
        /// See [`crate::FlagsClientBuilder::metric_environment`].
        metric_environment(environment: MetricEnvironment);
        /// See [`crate::FlagsClientBuilder::evaluation_metrics`].
        evaluation_metrics(enabled: bool);
    }

    /// See [`crate::FlagsClientBuilder::offline`].
    pub fn offline(mut self) -> Self {
        self.inner = self.inner.offline();
        self
    }

    /// TLS settings for the client's pool.
    pub fn tls(mut self, tls: TlsConfig) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Builds the pool from this builder instead of the SDK defaults; the pool
    /// is driven by this client's runtime, so an existing `Client` cannot be
    /// shared.
    pub fn http_client_builder(mut self, builder: reqwest::ClientBuilder) -> Self {
        self.http_client_builder = Some(builder);
        self
    }

    /// Builds the client and starts its runtime thread.
    pub fn build(self) -> Result<FlagsClient> {
        let rt = Rt::start()?;
        let pool = {
            let _context = rt.0.handle.enter();
            match self.http_client_builder {
                Some(builder) => builder.build()?,
                None => vercel_core::http::build_client_with_tls(&self.tls.unwrap_or_default())?,
            }
        };
        let inner = {
            let _context = rt.0.handle.enter();
            self.inner.http_client(pool).build()?
        };
        Ok(FlagsClient { inner, rt })
    }
}

/// The runtime thread shared by a blocking client and its clones.
#[derive(Clone)]
struct Rt(Arc<RtInner>);

struct RtInner {
    handle: tokio::runtime::Handle,
    /// Dropping it stops the runtime thread.
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl fmt::Debug for Rt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Rt(background current_thread runtime)")
    }
}

thread_local! {
    /// Set on every blocking client runtime thread.
    static ON_BLOCKING_RUNTIME: Cell<bool> = const { Cell::new(false) };
}

fn runtime_error(message: impl fmt::Display) -> Error {
    Error::Core(vercel_core::Error::config(format!(
        "blocking client runtime: {message}"
    )))
}

impl Rt {
    fn start() -> Result<Self> {
        let (shutdown, stop) = tokio::sync::oneshot::channel::<()>();
        let (ready, started) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("vercel-flags-blocking".into())
            .spawn(move || {
                ON_BLOCKING_RUNTIME.with(|flag| flag.set(true));
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(err) => {
                        let _ = ready.send(Err(err.to_string()));
                        return;
                    }
                };
                let _ = ready.send(Ok(runtime.handle().clone()));
                // Runs spawned calls until every handle to the client is gone.
                let _ = runtime.block_on(stop);
            })
            .map_err(runtime_error)?;
        let handle = started
            .recv()
            .map_err(runtime_error)?
            .map_err(runtime_error)?;
        Ok(Self(Arc::new(RtInner {
            handle,
            _shutdown: shutdown,
        })))
    }

    /// Runs `future` on the runtime thread and waits for its output.
    fn run<T: Send + 'static>(
        &self,
        future: impl Future<Output = T> + Send + 'static,
    ) -> Result<T> {
        // Waiting on the runtime thread from itself would deadlock.
        if ON_BLOCKING_RUNTIME.with(Cell::get) {
            return Err(runtime_error(
                "cannot make a blocking SDK call from a blocking client's runtime thread",
            ));
        }
        let (tx, rx) = mpsc::sync_channel(1);
        drop(self.0.handle.spawn(async move {
            let _ = tx.send(future.await);
        }));
        rx.recv()
            .map_err(|_| runtime_error("the call was cancelled or panicked"))
    }

    fn block_on<T: Send + 'static>(
        &self,
        future: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        self.run(future)?
    }
}
