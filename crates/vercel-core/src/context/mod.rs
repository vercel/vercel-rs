//! [`Context`]: what every SDK client is configured from. It holds the
//! environment snapshot and the connection pool the clients share.
//!
//! Build one at start-up and give it to every client:
//!
//! ```no_run
//! # fn run() -> vercel_core::Result<()> {
//! use vercel_core::Context;
//!
//! let ctx = Context::from_env()?;       // once, at start-up
//! let pool = ctx.http_client()?;        // shared by every client built from it
//! # drop(pool); Ok(()) }
//! ```

use std::fmt;
use std::sync::{Arc, OnceLock};

use crate::env::Env;
use crate::{Result, TlsConfig};

// @lat: [[architecture#Crates#vercel-core#Context]]
/// Where SDK clients run: the environment, read once, and the connection
/// pool they share.
///
/// Cheap to clone (an `Arc` inside); clones share everything, such as the
/// pool.
#[derive(Clone)]
pub struct Context {
    shared: Arc<Shared>,
}

struct Shared {
    env: Env,
    http: Http,
}

/// The configured pool, or one built with the SDK defaults when first needed.
struct Http {
    configured: Option<reqwest::Client>,
    tls: TlsConfig,
    built: OnceLock<reqwest::Client>,
}

impl Http {
    fn client(&self) -> Result<reqwest::Client> {
        if let Some(client) = self.configured.as_ref().or_else(|| self.built.get()) {
            return Ok(client.clone());
        }
        let client = crate::http::build_client_with_tls(&self.tls)?;
        Ok(self.built.get_or_init(|| client).clone())
    }
}

impl fmt::Debug for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Context")
            .field("env", &self.shared.env)
            .finish_non_exhaustive()
    }
}

impl Context {
    /// A context configured from the process environment, read once now.
    /// Does no I/O beyond reading the environment.
    pub fn from_env() -> Result<Self> {
        Self::builder().build()
    }

    /// Configures a context.
    pub fn builder() -> ContextBuilder {
        ContextBuilder::default()
    }

    /// The environment snapshot.
    pub fn env(&self) -> &Env {
        &self.shared.env
    }

    /// The connection pool every client built from this context shares: the
    /// one given to the builder, else one built with the SDK defaults (and
    /// the builder's [`tls`](ContextBuilder::tls)) when first needed. Cheap
    /// to clone.
    ///
    /// Pools are bound to the runtime that drives their connections: blocking
    /// clients use a `vercel_core::blocking::Context` (feature `blocking`),
    /// whose pool is driven by its own runtime.
    pub fn http_client(&self) -> Result<reqwest::Client> {
        self.shared.http.client()
    }
}

/// Configures a [`Context`]. Created by [`Context::builder`].
#[derive(Default)]
#[must_use]
pub struct ContextBuilder {
    env: Option<Env>,
    http_client: Option<reqwest::Client>,
    tls: Option<TlsConfig>,
}

impl fmt::Debug for ContextBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContextBuilder")
            .field("env", &self.env)
            .field("http_client", &self.http_client.is_some())
            .field("tls", &self.tls)
            .finish_non_exhaustive()
    }
}

impl ContextBuilder {
    /// Reads configuration from this snapshot instead of the process
    /// environment, e.g. one built from pairs in tests.
    pub fn env(mut self, env: Env) -> Self {
        self.env = Some(env);
        self
    }

    /// Uses an existing connection pool instead of building one. TLS
    /// settings from [`tls`](Self::tls) are then ignored; the pool's own
    /// apply.
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// TLS settings (e.g. extra corporate roots) for the pool the context
    /// builds.
    pub fn tls(mut self, tls: TlsConfig) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Builds the context, taking a snapshot of the process environment now
    /// unless [`env`](Self::env) was given. Does no other I/O; the pool is
    /// built when first needed.
    pub fn build(self) -> Result<Context> {
        Ok(Context {
            shared: Arc::new(Shared {
                env: self.env.unwrap_or_else(Env::from_process),
                http: Http {
                    configured: self.http_client,
                    tls: self.tls.unwrap_or_default(),
                    built: OnceLock::new(),
                },
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> Context {
        Context::builder().env(Env::default()).build().unwrap()
    }

    // @lat: [[tests#vercel-core#Context#Contexts share one pool]]
    #[test]
    fn contexts_share_one_pool() {
        let ctx = context();
        let clone = ctx.clone();
        // Built once, when first asked for: clones share it.
        assert!(ctx.shared.http.built.get().is_none());
        ctx.http_client().unwrap();
        assert!(ctx.shared.http.built.get().is_some());
        clone.http_client().unwrap();
        assert!(Arc::ptr_eq(&ctx.shared, &clone.shared));
        // A given pool is used as is, and none is built.
        let given = Context::builder()
            .env(Env::default())
            .http_client(crate::http::build_client().unwrap())
            .build()
            .unwrap();
        given.http_client().unwrap();
        assert!(given.shared.http.built.get().is_none());
    }

    #[test]
    fn reads_only_the_given_environment() {
        let ctx = Context::builder()
            .env(Env::from_iter([("VERCEL_ENV", "preview")]))
            .build()
            .unwrap();
        assert_eq!(ctx.env().get("VERCEL_ENV"), Some("preview"));
        assert_eq!(ctx.env().get("PATH"), None);
    }
}
