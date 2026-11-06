//! Sources: where flags come from, as types and as values.

use std::fmt;
use std::marker::PhantomData;
use std::time::Duration;

use vercel_flags_core::vercel_core::env::Env;
use vercel_flags_core::{
    Datafile, FlagsClient, FlagsClientBuilder, MetricEnvironment, OidcClient, RetryPolicy, Token,
};

use crate::evaluator::EvaluatorRequest;
use crate::{Result, sealed};

/// Marks a type as a flag source, so flags can name it: `Flag<bool, Marketing>`.
/// The type holds no data; the [`Source`] value built for it does.
///
/// ```
/// use vercel_flags::{Flag, SourceMarker};
///
/// pub struct Marketing;
/// impl SourceMarker for Marketing {}
///
/// pub const HERO_BANNER: Flag<bool, Marketing> = Flag::new("hero-banner", false);
/// ```
pub trait SourceMarker: Send + Sync + 'static {}

/// The default source: Vercel Flags of the current project.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DefaultSource;

impl SourceMarker for DefaultSource {}

/// A local source: no provider; flags are decided in code by `decide` over a
/// context of type `C`, read from the evaluator's entities.
///
/// ```
/// use vercel_flags::{Flag, Local};
///
/// #[derive(serde::Deserialize)]
/// pub struct User { pub email: String }
///
/// pub const NEW_NAV: Flag<bool, Local<User>> = Flag::builder("new-nav")
///     .decide(|user: &User| user.email.ends_with("@example.com"))
///     .default_value(false);
/// ```
pub struct Local<C>(PhantomData<fn() -> C>);

impl<C> fmt::Debug for Local<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Local")
    }
}

/// What a flag's source parameter can be: any [`SourceMarker`], or
/// [`Local<C>`]. Gives `decide` its context type. Implemented by the crate.
pub trait FlagSource: sealed::Source + 'static {
    /// The context `decide` functions receive: `C` for `Local<C>`, `()`
    /// otherwise.
    type Context: 'static;
}

impl<P: SourceMarker> sealed::Source for P {}
impl<P: SourceMarker> FlagSource for P {
    type Context = ();
}
impl<C: 'static> sealed::Source for Local<C> {}
impl<C: 'static> FlagSource for Local<C> {
    type Context = C;
}

/// Where flags come from: built once (no I/O), kept in application state,
/// and asked for an [`Evaluator`](crate::Evaluator) per request.
///
/// Cheap to clone and `Send + Sync`, so it fits axum `State`. The marker `S`
/// ties it to its flags at compile time.
///
/// ```no_run
/// # async fn run(headers: http::HeaderMap) -> vercel_flags::Result<()> {
/// use vercel_flags::{Flag, Source, SourceMarker};
///
/// pub struct Marketing;
/// impl SourceMarker for Marketing {}
///
/// let shop_source = Source::from_env()?;                               // this project
/// let marketing_source: Source<Marketing> = Source::vercel()
///     .project("prj_marketing")
///     .build()?;
/// # let _ = (shop_source, marketing_source); Ok(()) }
/// ```
// @lat: [[flags#Crates#Flags SDK#Provider Seam]]
pub struct Source<S: SourceMarker = DefaultSource> {
    client: FlagsClient,
    _marker: PhantomData<fn() -> S>,
}

impl<S: SourceMarker> Clone for Source<S> {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            _marker: PhantomData,
        }
    }
}

impl<S: SourceMarker> fmt::Debug for Source<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Source")
            .field("source", &std::any::type_name::<S>())
            .field("client", &self.client)
            .finish()
    }
}

impl Source<DefaultSource> {
    /// Vercel Flags of the current project: the SDK key in `FLAGS`, else the
    /// deployment's Vercel OIDC token. Does no I/O.
    pub fn from_env() -> Result<Self> {
        Ok(Self::from_client(FlagsClient::from_env()?))
    }
}

impl<S: SourceMarker> Source<S> {
    /// Configures a Vercel Flags source.
    pub fn vercel() -> VercelSourceBuilder<S> {
        VercelSourceBuilder {
            builder: FlagsClient::builder(),
            _marker: PhantomData,
        }
    }

    /// A source backed by an existing `vercel-flags-core` client.
    pub fn from_client(client: FlagsClient) -> Self {
        Self {
            client,
            _marker: PhantomData,
        }
    }

    /// Starts evaluating flags for one request.
    pub fn evaluator(&self) -> EvaluatorRequest<S> {
        EvaluatorRequest::new(self.client.clone())
    }

    /// Loads definitions now, returning the error evaluations would turn
    /// into defaults. Optional.
    pub async fn initialize(&self) -> Result<()> {
        Ok(self.client.initialize().await?)
    }

    /// Keeps definitions current on long-running servers; spawn it:
    /// `tokio::spawn(source.sync())`. See `vercel_flags_core::FlagsClient::sync`.
    pub fn sync(&self) -> impl Future<Output = ()> + Send + 'static + use<S> {
        self.client.sync()
    }

    /// Finishes background work and sends pending usage reports; hand it to
    /// `wait_until` on Vercel. See `vercel_flags_core::FlagsClient::flush`.
    pub fn flush(&self) -> impl Future<Output = ()> + Send + 'static + use<S> {
        self.client.flush()
    }

    /// Stops `sync` and sends pending reports now; call before a CLI exits.
    pub async fn shutdown(&self) {
        self.client.shutdown().await;
    }
}

/// Configures a Vercel Flags [`Source`]. Created by [`Source::vercel`]; the
/// options are those of `vercel_flags_core::FlagsClientBuilder`.
#[must_use]
pub struct VercelSourceBuilder<S: SourceMarker> {
    builder: FlagsClientBuilder,
    _marker: PhantomData<fn() -> S>,
}

impl<S: SourceMarker> fmt::Debug for VercelSourceBuilder<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VercelSourceBuilder")
            .field("builder", &self.builder)
            .finish_non_exhaustive()
    }
}

macro_rules! forward {
    ($($(#[$doc:meta])* $name:ident($($arg:ident: $ty:ty),*);)*) => {
        $(
            $(#[$doc])*
            pub fn $name(mut self, $($arg: $ty),*) -> Self {
                self.builder = self.builder.$name($($arg),*);
                self
            }
        )*
    };
}

impl<S: SourceMarker> VercelSourceBuilder<S> {
    forward! {
        /// Reads configuration from this environment snapshot instead of the
        /// process environment.
        env(env: Env);
        /// Looks up the deployment's OIDC token with this shared client.
        oidc(client: OidcClient);
        /// Authenticates with this SDK key instead of `FLAGS` or OIDC.
        sdk_key(key: impl Into<Token>);
        /// Reads another project's flags with this deployment's OIDC token.
        project(project_id: impl Into<String>);
        /// Starts from a datafile embedded at build time.
        datafile(datafile: Datafile);
        /// Uses an existing connection pool.
        http_client(client: reqwest_client::Client);
        /// Timeout for each HTTP request attempt.
        timeout(timeout: Duration);
        /// Retry policy.
        retry(retry: RetryPolicy);
        /// Overrides the API endpoint.
        api_url(url: impl Into<String>);
        /// Stale-while-revalidate window.
        stale_while_revalidate(window: Duration);
        /// Stale-if-error window.
        stale_if_error(window: Duration);
        /// Use per-request config-version headers (default when `VERCEL=1`).
        version_headers(enabled: bool);
        /// Names this client in usage reports.
        client_name(name: impl Into<String>);
        /// Attributes reports to this environment.
        metric_environment(environment: MetricEnvironment);
        /// Reports evaluation counts (config reads are always reported).
        evaluation_metrics(enabled: bool);
    }

    /// Never uses the network; serves only the datafile.
    pub fn offline(mut self) -> Self {
        self.builder = self.builder.offline();
        self
    }

    /// Builds the source. Does no I/O.
    pub fn build(self) -> Result<Source<S>> {
        Ok(Source::from_client(self.builder.build()?))
    }
}

/// `reqwest` as `vercel-flags-core` re-exports it, for `http_client`.
mod reqwest_client {
    pub(super) use vercel_flags_core::vercel_core::reqwest::Client;
}
