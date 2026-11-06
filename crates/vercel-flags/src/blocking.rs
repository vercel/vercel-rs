//! Synchronous API (feature `blocking`): the same names as the async API,
//! with `.send()` and plain return values.
//!
//! ```no_run
//! # fn run() -> vercel_flags::Result<()> {
//! use vercel_flags::Flag;
//! use vercel_flags::blocking::Source;
//!
//! const SUMMER_SALE: Flag<bool> = Flag::new("summer-sale", false);
//!
//! let source = Source::from_env()?;
//! let flags = source.evaluator().entities(&serde_json::json!({})).send();
//! if flags.get(&SUMMER_SALE) {
//!     // ...
//! }
//! source.shutdown(); // sends pending usage reports
//! # Ok(()) }
//! ```
//!
//! Each source runs `vercel-flags-core`'s blocking client: one background
//! thread with a `current_thread` runtime. Reading flags never needs it; only
//! loading definitions does.

use std::fmt;
use std::marker::PhantomData;

use http::HeaderMap;
use serde::Serialize;
use serde_json::Value;
use vercel_flags_core::Evaluation;
use vercel_flags_core::blocking as core;

use crate::evaluator::{FlagSet, ReadAll, Readable, Session};
use crate::source::{DefaultSource, SourceMarker};
use crate::{Error, Result};

/// A synchronous [`crate::Source`].
pub struct Source<S: SourceMarker = DefaultSource> {
    client: core::FlagsClient,
    _marker: PhantomData<fn() -> S>,
}

impl<S: SourceMarker> Clone for Source<S> {
    fn clone(&self) -> Self {
        Self::from_client(self.client.clone())
    }
}

impl<S: SourceMarker> fmt::Debug for Source<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("blocking::Source")
            .field("source", &std::any::type_name::<S>())
            .finish_non_exhaustive()
    }
}

impl Source<DefaultSource> {
    /// Vercel Flags of the current project; see [`crate::Source::from_env`].
    pub fn from_env() -> Result<Self> {
        Ok(Self::from_client(core::FlagsClient::from_env()?))
    }
}

impl<S: SourceMarker> Source<S> {
    /// A source backed by a blocking `vercel-flags-core` client, configured
    /// with `vercel_flags_core::blocking::FlagsClient::builder()`.
    pub fn from_client(client: core::FlagsClient) -> Self {
        Self {
            client,
            _marker: PhantomData,
        }
    }

    /// Starts evaluating flags for one request.
    pub fn evaluator(&self) -> EvaluatorRequest<S> {
        EvaluatorRequest {
            snapshot: self.client.snapshot(),
            client: self.client.clone(),
            entities: Ok(Value::Null),
            _marker: PhantomData,
        }
    }

    /// Loads definitions now; see [`crate::Source::initialize`].
    pub fn initialize(&self) -> Result<()> {
        self.client.initialize().map_err(Error::from)
    }

    /// Keeps definitions current until the guard is dropped.
    pub fn sync(&self) -> core::SyncGuard {
        self.client.sync()
    }

    /// Finishes background work and pending reports; blocks until then.
    pub fn flush(&self) {
        self.client.flush();
    }

    /// Stops `sync` and sends pending reports now.
    pub fn shutdown(&self) {
        self.client.shutdown();
    }
}

/// Starts a blocking [`Evaluator`]. Created by [`Source::evaluator`].
#[must_use = "requests do nothing until sent"]
pub struct EvaluatorRequest<S: SourceMarker> {
    snapshot: core::SnapshotRequest,
    client: core::FlagsClient,
    entities: Result<Value, String>,
    _marker: PhantomData<fn() -> S>,
}

impl<S: SourceMarker> fmt::Debug for EvaluatorRequest<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("blocking::EvaluatorRequest")
            .finish_non_exhaustive()
    }
}

impl<S: SourceMarker> EvaluatorRequest<S> {
    /// The incoming request's headers; see [`crate::EvaluatorRequest::headers`].
    pub fn headers(mut self, headers: &HeaderMap) -> Self {
        self.snapshot = self.snapshot.headers(headers);
        self
    }

    /// The evaluation context; see [`crate::EvaluatorRequest::entities`].
    pub fn entities(mut self, entities: &impl Serialize) -> Self {
        self.entities = serde_json::to_value(entities).map_err(|err| err.to_string());
        self
    }

    /// Loads the request's decisions. Never fails.
    pub fn send(self) -> Evaluator<S> {
        let session = Session::Snapshot(self.snapshot.send());
        Evaluator {
            inner: crate::Evaluator::new(session, self.entities, None),
            client: self.client,
        }
    }
}

/// A synchronous [`crate::Evaluator`]: reads return values directly.
pub struct Evaluator<S: SourceMarker = DefaultSource> {
    inner: crate::Evaluator<S>,
    client: core::FlagsClient,
}

impl<S: SourceMarker> fmt::Debug for Evaluator<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("blocking::Evaluator")
            .field(&self.inner)
            .finish()
    }
}

impl<S: SourceMarker> Evaluator<S> {
    /// The flag's value; its default if it cannot be evaluated.
    pub fn get<F: Readable<S>>(&self, flag: &F) -> F::Value {
        flag.read(&self.inner).into_value()
    }

    /// The flag's value with its reason.
    pub fn evaluate<F: Readable<S>>(&self, flag: &F) -> Evaluation<F::Value> {
        flag.read(&self.inner)
    }

    /// Several flags at once, as a tuple.
    pub fn get_all<A: ReadAll<S>>(&self, flags: A) -> A::Output {
        flags.read_all(&self.inner.decisions())
    }

    /// Every flag of a set.
    pub fn load<Set: FlagSet<S>>(&self) -> Set {
        Set::from_decisions(&self.inner.decisions())
    }

    /// Finishes background work and pending reports; blocks until then.
    pub fn flush(&self) {
        self.client.flush();
    }

    /// Why no definitions could be loaded, if so.
    pub fn error(&self) -> Option<&vercel_flags_core::Error> {
        self.inner.error()
    }
}
