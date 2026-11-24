//! What the SDKs' synchronous APIs run on (feature `blocking`): a
//! [`Context`] whose connection pool is driven by its own [`Runtime`].
//!
//! Build one at start-up and give it to every blocking client, as with the
//! async [`crate::Context`]:
//!
//! ```no_run
//! # fn run() -> vercel_core::Result<()> {
//! let ctx = vercel_core::blocking::Context::from_env()?; // starts the runtime thread
//! let answer = ctx.runtime().run(async { 6 * 7 })?;      // what blocking clients do per call
//! # drop(answer); Ok(()) }
//! ```

use std::cell::Cell;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, mpsc};

use crate::env::Env;
use crate::{Error, Result, TlsConfig};

// @lat: [[architecture#Crates#vercel-core#Blocking Context]]
/// A [`crate::Context`] for blocking clients, with the [`Runtime`] that
/// drives its connection pool.
///
/// Cheap to clone (an `Arc` inside); clones and every client built from it
/// share one runtime thread and one pool. The thread exits when the last
/// clone, and anything a client returned that still needs it, is dropped.
#[derive(Clone)]
pub struct Context {
    context: crate::Context,
    runtime: Runtime,
}

impl fmt::Debug for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("blocking::Context")
            .field("context", &self.context)
            .finish_non_exhaustive()
    }
}

impl Context {
    /// A context configured from the process environment, read once now,
    /// with its runtime thread started.
    pub fn from_env() -> Result<Self> {
        Self::builder().build()
    }

    /// Configures a context.
    pub fn builder() -> ContextBuilder {
        ContextBuilder::default()
    }

    /// The async context the blocking clients run: its pool is driven by
    /// [`runtime`](Self::runtime), so use it only on that runtime.
    pub fn context(&self) -> &crate::Context {
        &self.context
    }

    /// The environment snapshot.
    pub fn env(&self) -> &Env {
        self.context.env()
    }

    /// The runtime blocking calls run on.
    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }
}

/// Configures a blocking [`Context`]. Created by [`Context::builder`].
///
/// There is no way to pass an existing `reqwest::Client`: its connections
/// would be driven by the runtime that opened them, not this context's.
#[derive(Default)]
#[must_use]
pub struct ContextBuilder {
    env: Option<Env>,
    tls: Option<TlsConfig>,
    http_client_builder: Option<reqwest::ClientBuilder>,
}

impl fmt::Debug for ContextBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("blocking::ContextBuilder")
            .field("env", &self.env)
            .field("tls", &self.tls)
            .field("http_client_builder", &self.http_client_builder.is_some())
            .finish()
    }
}

impl ContextBuilder {
    /// Reads configuration from this snapshot instead of the process
    /// environment, e.g. one built from pairs in tests.
    pub fn env(mut self, env: Env) -> Self {
        self.env = Some(env);
        self
    }

    /// TLS settings (e.g. extra corporate roots) for the pool.
    pub fn tls(mut self, tls: TlsConfig) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Builds the pool from this builder instead of the SDK defaults (start
    /// from [`crate::http::builder`] to keep them). TLS settings from
    /// [`tls`](Self::tls) are then ignored.
    pub fn http_client_builder(mut self, builder: reqwest::ClientBuilder) -> Self {
        self.http_client_builder = Some(builder);
        self
    }

    /// Starts the runtime thread and builds the pool on it, taking a
    /// snapshot of the process environment now unless [`env`](Self::env)
    /// was given.
    pub fn build(self) -> Result<Context> {
        let runtime = Runtime::start()?;
        let pool = {
            let _entered = runtime.0.handle.enter();
            match self.http_client_builder {
                Some(builder) => builder.build()?,
                None => crate::http::build_client_with_tls(&self.tls.unwrap_or_default())?,
            }
        };
        let context = crate::Context::builder()
            .env(self.env.unwrap_or_else(Env::from_process))
            .http_client(pool)
            .build()?;
        Ok(Context { context, runtime })
    }
}

/// One background thread running a `current_thread` tokio runtime, which
/// blocking calls are spawned onto while the caller waits, as
/// `reqwest::blocking` does.
///
/// Cheap to clone. Works from any thread, including
/// `tokio::task::spawn_blocking` and async code (the caller waits; the work
/// runs on the runtime's thread), and never panics.
#[derive(Clone)]
pub struct Runtime(Arc<RuntimeInner>);

struct RuntimeInner {
    handle: tokio::runtime::Handle,
    /// Dropping it stops the runtime thread.
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl fmt::Debug for Runtime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Runtime(background current_thread runtime)")
    }
}

thread_local! {
    /// Set on every blocking runtime thread, whichever SDK crate uses it.
    static ON_BLOCKING_RUNTIME: Cell<bool> = const { Cell::new(false) };
}

fn runtime_error(message: impl fmt::Display) -> Error {
    Error::config(format!("blocking client runtime: {message}"))
}

impl Runtime {
    fn start() -> Result<Self> {
        let (shutdown, stop) = tokio::sync::oneshot::channel::<()>();
        let (ready, started) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("vercel-blocking".into())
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
                // Runs spawned calls until every handle to the runtime is gone.
                let _ = runtime.block_on(stop);
            })
            .map_err(runtime_error)?;
        let handle = started
            .recv()
            .map_err(runtime_error)?
            .map_err(runtime_error)?;
        Ok(Self(Arc::new(RuntimeInner {
            handle,
            _shutdown: shutdown,
        })))
    }

    /// Runs `future` on the runtime thread and waits for its output.
    ///
    /// Fails at once, instead of deadlocking, when called from any blocking
    /// runtime's thread (such as a progress callback or token provider of a
    /// blocking client): that thread, or another runtime in a cycle, could be
    /// the one the call needs to make progress.
    pub fn run<T: Send + 'static>(
        &self,
        future: impl Future<Output = T> + Send + 'static,
    ) -> Result<T> {
        if ON_BLOCKING_RUNTIME.with(Cell::get) {
            return Err(runtime_error(
                "cannot make a blocking SDK call from a blocking client callback or token provider; queue the call outside it",
            ));
        }
        let (tx, rx) = mpsc::sync_channel(1);
        drop(self.0.handle.spawn(async move {
            let _ = tx.send(future.await);
        }));
        rx.recv()
            .map_err(|_| runtime_error("the call was cancelled or panicked"))
    }

    /// Like [`run`](Self::run) for futures returning a `Result`.
    pub fn block_on<T, E>(
        &self,
        future: impl Future<Output = std::result::Result<T, E>> + Send + 'static,
    ) -> std::result::Result<T, E>
    where
        T: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        self.run(future)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> Context {
        Context::builder().env(Env::default()).build().unwrap()
    }

    // @lat: [[tests#vercel-core#Blocking Context#Blocking contexts share one runtime and pool]]
    #[test]
    fn blocking_contexts_share_one_runtime_and_pool() {
        let ctx = context();
        let clone = ctx.clone();
        assert!(Arc::ptr_eq(&ctx.runtime().0, &clone.runtime().0));
        // Calls run on the runtime's thread, not the caller's.
        let name = ctx
            .runtime()
            .run(async { std::thread::current().name().map(str::to_owned) })
            .unwrap();
        assert_eq!(name.as_deref(), Some("vercel-blocking"));
        // The pool was built on that runtime and can be used from it.
        let pool = ctx.context().http_client().unwrap();
        drop(clone.runtime().run(async move { pool }).unwrap());
        // Works from `spawn_blocking` inside an async runtime too.
        let outer = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let value = outer.block_on(async move {
            tokio::task::spawn_blocking(move || ctx.runtime().run(async { 42 }).unwrap())
                .await
                .unwrap()
        });
        assert_eq!(value, 42);
    }

    // @lat: [[tests#vercel-core#Blocking Context#Blocking calls from any blocking runtime fail fast]]
    #[test]
    fn blocking_calls_from_any_blocking_runtime_fail_fast() {
        let first = context();
        let second = context();
        // From its own runtime, and from another context's: both would wait
        // on a thread that may be needed to make progress.
        let inner = first.clone();
        let own = first
            .runtime()
            .run(async move { inner.runtime().run(async {}).is_err() })
            .unwrap();
        assert!(own);
        let other = first
            .runtime()
            .run(async move { second.runtime().run(async {}).unwrap_err().to_string() })
            .unwrap();
        assert!(other.contains("blocking client callback"), "{other}");
    }

    #[test]
    fn block_on_flattens_results() {
        let ctx = context();
        let ok: Result<u8> = ctx.runtime().block_on(async { Ok(1) });
        assert_eq!(ok.unwrap(), 1);
        let err: Result<u8> = ctx.runtime().block_on(async { Err(Error::config("nope")) });
        assert!(err.is_err());
    }
}
