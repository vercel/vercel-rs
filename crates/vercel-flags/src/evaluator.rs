//! Per-request evaluation.

use std::collections::HashMap;
use std::fmt;
use std::future::IntoFuture;
use std::marker::PhantomData;
use std::sync::Arc;

use http::HeaderMap;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use vercel_flags_core::ops::SnapshotRequest;
use vercel_flags_core::vercel_core::token::BoxFuture;
use vercel_flags_core::{Evaluation, EvaluationError, FlagsClient, Reason, Snapshot};

use crate::flag::{Flag, FlagDefinition};
use crate::sealed;
use crate::source::{DefaultSource, Local, SourceMarker};

/// Starts an [`Evaluator`] for one request. Created by
/// [`Source::evaluator`](crate::Source::evaluator); set the request's headers
/// and entities, then `.await` it.
#[must_use = "requests do nothing until awaited"]
pub struct EvaluatorRequest<S: SourceMarker> {
    client: FlagsClient,
    snapshot: SnapshotRequest,
    entities: Option<Result<Value, String>>,
    _marker: PhantomData<fn() -> S>,
}

impl<S: SourceMarker> fmt::Debug for EvaluatorRequest<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvaluatorRequest")
            .field("source", &std::any::type_name::<S>())
            .finish_non_exhaustive()
    }
}

impl<S: SourceMarker> EvaluatorRequest<S> {
    pub(crate) fn new(client: FlagsClient) -> Self {
        Self {
            snapshot: client.snapshot(),
            client,
            entities: None,
            _marker: PhantomData,
        }
    }

    /// The incoming request's headers. On Vercel they carry the
    /// config-version header, the OIDC token and the request id; only those
    /// are kept. Jobs and CLIs skip this.
    pub fn headers(mut self, headers: &HeaderMap) -> Self {
        self.snapshot = self.snapshot.headers(headers);
        self
    }

    /// The evaluation context: any `Serialize` value, typically an object of
    /// entities such as `{"user": {"id": "u1"}}`. Serialized once here.
    pub fn entities(mut self, entities: &impl Serialize) -> Self {
        self.entities = Some(serde_json::to_value(entities).map_err(|err| err.to_string()));
        self
    }

    /// Loads the request's decisions. Never fails: without definitions every
    /// flag serves its default and [`Evaluator::error`] says why.
    pub async fn send(self) -> Evaluator<S> {
        let snapshot = self.snapshot.await;
        let entities = self.entities.unwrap_or(Ok(Value::Null));
        Evaluator::new(Session::Snapshot(snapshot), entities, Some(self.client))
    }
}

impl<S: SourceMarker> IntoFuture for EvaluatorRequest<S> {
    type Output = Evaluator<S>;
    type IntoFuture = BoxFuture<'static, Evaluator<S>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

/// One request's flag decisions from one source: every flag read through it
/// sees the same definitions and entities.
///
/// Cheap to clone. Reads never fail: errors serve the flag's default.
///
/// ```no_run
/// # async fn run(source: vercel_flags::Source, headers: http::HeaderMap) {
/// use vercel_flags::Flag;
///
/// const SUMMER_SALE: Flag<bool> = Flag::new("summer-sale", false);
///
/// let flags = source.evaluator().headers(&headers).entities(&serde_json::json!({})).await;
/// if flags.get(&SUMMER_SALE).await {
///     // show the banner
/// }
/// # }
/// ```
pub struct Evaluator<S: SourceMarker = DefaultSource> {
    inner: Arc<Inner>,
    _marker: PhantomData<fn() -> S>,
}

/// Where an evaluator's decisions come from.
pub(crate) enum Session {
    /// Vercel Flags definitions for one request.
    Snapshot(Snapshot),
    /// Fixed values for tests.
    Fixed(HashMap<&'static str, Value>),
}

struct Inner {
    session: Session,
    /// The serialized entities, or why they did not serialize.
    entities: Result<Value, String>,
    /// For `flush`; `None` for test evaluators.
    client: Option<FlagsClient>,
}

impl<S: SourceMarker> Clone for Evaluator<S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            _marker: PhantomData,
        }
    }
}

impl<S: SourceMarker> fmt::Debug for Evaluator<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Evaluator")
            .field("source", &std::any::type_name::<S>())
            .field("error", &self.error())
            .finish_non_exhaustive()
    }
}

impl<S: SourceMarker> Evaluator<S> {
    pub(crate) fn new(
        session: Session,
        entities: Result<Value, String>,
        client: Option<FlagsClient>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                session,
                entities,
                client,
            }),
            _marker: PhantomData,
        }
    }

    /// An evaluator with fixed values and no source, for tests of code that
    /// takes an `&Evaluator`.
    pub fn builder() -> EvaluatorBuilder<S> {
        EvaluatorBuilder {
            values: HashMap::new(),
            entities: Value::Null,
            _marker: PhantomData,
        }
    }

    /// The flag's value; its default if it cannot be evaluated.
    pub fn get<F: Readable<S>>(
        &self,
        flag: &F,
    ) -> impl Future<Output = F::Value> + Send + 'static + use<F, S> {
        let value = flag.read(self).into_value();
        std::future::ready(value)
    }

    /// The flag's value with the reason, variant id and any error.
    pub fn evaluate<F: Readable<S>>(
        &self,
        flag: &F,
    ) -> impl Future<Output = Evaluation<F::Value>> + Send + 'static + use<F, S> {
        std::future::ready(flag.read(self))
    }

    /// Several flags at once, as a tuple of values: `get_all((&A, &B))`.
    pub fn get_all<A: ReadAll<S>>(
        &self,
        flags: A,
    ) -> impl Future<Output = A::Output> + Send + 'static + use<A, S> {
        std::future::ready(flags.read_all(&self.decisions()))
    }

    pub(crate) fn decisions(&self) -> Decisions<'_, S> {
        Decisions { evaluator: self }
    }

    /// Every flag of a `#[derive(FlagSet)]` struct (or a hand-written
    /// [`FlagSet`]) at once.
    pub fn load<Set: FlagSet<S>>(
        &self,
    ) -> impl Future<Output = Set> + Send + 'static + use<Set, S> {
        std::future::ready(Set::from_decisions(&self.decisions()))
    }

    /// Finishes the source's background work and pending usage reports; hand
    /// it to `wait_until` on Vercel. A no-op for test evaluators.
    pub fn flush(&self) -> impl Future<Output = ()> + Send + 'static + use<S> {
        let flush = self.inner.client.as_ref().map(FlagsClient::flush);
        async move {
            if let Some(flush) = flush {
                flush.await;
            }
        }
    }

    /// Why no definitions could be loaded, if so; reads then serve defaults.
    pub fn error(&self) -> Option<&vercel_flags_core::Error> {
        match &self.inner.session {
            Session::Snapshot(snapshot) => snapshot.error(),
            Session::Fixed(_) => None,
        }
    }

    fn entities(&self) -> Result<&Value, EvaluationError> {
        self.inner.entities.as_ref().map_err(|message| {
            EvaluationError::InvalidDefinition(
                format!("entities do not serialize: {message}").into(),
            )
        })
    }

    /// Decides one flag from the session, typed.
    fn decide_typed<T: DeserializeOwned + Clone>(&self, key: &str, default: &T) -> Evaluation<T> {
        let entities = match self.entities() {
            Ok(entities) => entities,
            Err(error) => return Evaluation::from_error(default.clone(), error),
        };
        match &self.inner.session {
            Session::Snapshot(snapshot) => snapshot.evaluate_value(key, default.clone(), entities),
            Session::Fixed(values) => match values.get(key).map(T::deserialize) {
                Some(Ok(value)) => Evaluation::new(value, Reason::Decided),
                Some(Err(err)) => Evaluation::from_error(
                    default.clone(),
                    EvaluationError::TypeMismatch(err.to_string().into()),
                ),
                None => Evaluation::from_error(default.clone(), EvaluationError::FlagNotFound),
            },
        }
    }

    // @lat: [[flags#Crates#Flags SDK#Local Flags]]
    /// Decides a local flag with its `decide` function.
    fn decide_local<T: DeserializeOwned + Clone, C: DeserializeOwned>(
        &self,
        key: &str,
        default: &T,
        decide: Option<fn(&C) -> T>,
    ) -> Evaluation<T> {
        // Test values override `decide`. Local flags are not reported.
        if let Session::Fixed(values) = &self.inner.session
            && let Some(Ok(value)) = values.get(key).map(T::deserialize)
        {
            return Evaluation::new(value, Reason::Decided);
        }
        let entities = match self.entities() {
            Ok(entities) => entities,
            Err(error) => return Evaluation::from_error(default.clone(), error),
        };
        let Some(decide) = decide else {
            return Evaluation::new(default.clone(), Reason::Fallthrough);
        };
        match C::deserialize(entities) {
            Ok(context) => Evaluation::new(decide(&context), Reason::Decided),
            Err(err) => Evaluation::from_error(
                default.clone(),
                EvaluationError::InvalidDefinition(
                    format!("the entities are not this local flag's context: {err}").into(),
                ),
            ),
        }
    }
}

/// A flag an [`Evaluator<S>`] can read: a flag of source `S`, or a local
/// flag. Implemented by the crate.
///
/// Reading a flag from another source's evaluator does not compile:
///
/// ```compile_fail,E0277
/// use vercel_flags::{Evaluator, Flag, SourceMarker};
///
/// struct Marketing;
/// impl SourceMarker for Marketing {}
/// const HERO_BANNER: Flag<bool, Marketing> = Flag::new("hero-banner", false);
///
/// let shop: Evaluator = Evaluator::builder().build();
/// let _ = shop.get(&HERO_BANNER); // error: not a flag of this source
/// ```
///
/// The same read from its own source compiles:
///
/// ```
/// # use vercel_flags::{Evaluator, Flag, SourceMarker};
/// # struct Marketing;
/// # impl SourceMarker for Marketing {}
/// # const HERO_BANNER: Flag<bool, Marketing> = Flag::new("hero-banner", false);
/// let marketing: Evaluator<Marketing> = Evaluator::builder().build();
/// let _ = marketing.get(&HERO_BANNER);
/// ```
// @lat: [[flags#Crates#Flags SDK#Sources]]
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a flag of this source",
    label = "read it from the evaluator of the source it belongs to",
    note = "a `Flag<T, S>` can be read from an `Evaluator<S>`; local flags from any evaluator"
)]
pub trait Readable<S: SourceMarker>: sealed::Readable {
    /// The flag's value type.
    type Value: Send + 'static;

    #[doc(hidden)]
    fn read(&self, evaluator: &Evaluator<S>) -> Evaluation<Self::Value>;
}

impl<T, S> sealed::Readable for Flag<T, S>
where
    T: 'static,
    S: SourceMarker,
{
}

impl<T, S> Readable<S> for Flag<T, S>
where
    T: DeserializeOwned + Clone + Send + 'static,
    S: SourceMarker,
{
    type Value = T;

    fn read(&self, evaluator: &Evaluator<S>) -> Evaluation<T> {
        evaluator.decide_typed(self.key(), self.default_value())
    }
}

impl<T: 'static, C: 'static> sealed::Readable for Flag<T, Local<C>> {}

impl<T, C, S> Readable<S> for Flag<T, Local<C>>
where
    T: DeserializeOwned + Clone + Send + 'static,
    C: DeserializeOwned + 'static,
    S: SourceMarker,
{
    type Value = T;

    fn read(&self, evaluator: &Evaluator<S>) -> Evaluation<T> {
        evaluator.decide_local(self.key(), self.default_value(), self.decide)
    }
}

/// Read access for a [`FlagSet`] or tuple being loaded: every flag read
/// through it sees the evaluator's decisions.
pub struct Decisions<'a, S: SourceMarker> {
    evaluator: &'a Evaluator<S>,
}

impl<S: SourceMarker> fmt::Debug for Decisions<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decisions").finish_non_exhaustive()
    }
}

impl<S: SourceMarker> Decisions<'_, S> {
    /// The flag's value.
    pub fn get<F: Readable<S>>(&self, flag: &F) -> F::Value {
        flag.read(self.evaluator).into_value()
    }

    /// The flag's value with its reason.
    pub fn evaluate<F: Readable<S>>(&self, flag: &F) -> Evaluation<F::Value> {
        flag.read(self.evaluator)
    }
}

/// A group of flags loaded together, usually from `#[derive(FlagSet)]`.
///
/// Hand-written implementations are fine: the derive generates nothing more.
pub trait FlagSet<S: SourceMarker>: Sized + Send + 'static {
    /// The keys of the flags in the set.
    fn keys() -> Vec<&'static str> {
        Self::definitions()
            .iter()
            .map(|definition| definition.key)
            .collect()
    }

    /// Builds the set from one request's decisions.
    fn from_decisions(decisions: &Decisions<'_, S>) -> Self;

    /// The flags' metadata.
    fn definitions() -> Vec<FlagDefinition>;

    /// The set's values by key, for [`EvaluatorBuilder::set`].
    fn values(&self) -> Vec<(&'static str, Value)>;
}

/// Tuples of flags read by [`Evaluator::get_all`].
pub trait ReadAll<S: SourceMarker>: sealed::ReadAll {
    /// A tuple of the flags' values.
    type Output: Send + 'static;

    #[doc(hidden)]
    fn read_all(self, decisions: &Decisions<'_, S>) -> Self::Output;
}

macro_rules! tuples {
    ($(($($f:ident),+)),+ $(,)?) => {
        $(
            impl<$($f),+> sealed::ReadAll for ($(&$f,)+) {}

            impl<S: SourceMarker, $($f: Readable<S>),+> ReadAll<S> for ($(&$f,)+) {
                type Output = ($($f::Value,)+);

                #[allow(non_snake_case)]
                fn read_all(self, decisions: &Decisions<'_, S>) -> Self::Output {
                    let ($($f,)+) = self;
                    ($(decisions.get($f),)+)
                }
            }
        )+
    };
}

tuples! {
    (A),
    (A, B),
    (A, B, C),
    (A, B, C, D),
    (A, B, C, D, E),
    (A, B, C, D, E, F),
    (A, B, C, D, E, F, G),
    (A, B, C, D, E, F, G, H),
    (A, B, C, D, E, F, G, H, I),
    (A, B, C, D, E, F, G, H, I, J),
    (A, B, C, D, E, F, G, H, I, J, K),
    (A, B, C, D, E, F, G, H, I, J, K, L),
}

/// Builds an [`Evaluator`] with fixed values, for tests. Created by
/// [`Evaluator::builder`]; flags without a value serve their defaults.
#[must_use]
pub struct EvaluatorBuilder<S: SourceMarker> {
    values: HashMap<&'static str, Value>,
    entities: Value,
    _marker: PhantomData<fn() -> S>,
}

impl<S: SourceMarker> fmt::Debug for EvaluatorBuilder<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvaluatorBuilder")
            .field("values", &self.values)
            .finish_non_exhaustive()
    }
}

impl<S: SourceMarker> EvaluatorBuilder<S> {
    /// Fixes a flag's value (local flags included).
    pub fn value<T: Serialize, FS: crate::FlagSource>(
        mut self,
        flag: &Flag<T, FS>,
        value: T,
    ) -> Self
    where
        Flag<T, FS>: Readable<S>,
    {
        if let Ok(value) = serde_json::to_value(value) {
            self.values.insert(flag.key(), value);
        }
        self
    }

    /// Fixes every flag of a set.
    pub fn set<Set: FlagSet<S>>(mut self, set: Set) -> Self {
        self.values.extend(set.values());
        self
    }

    /// Entities, for local flags' `decide` functions.
    pub fn entities(mut self, entities: &impl Serialize) -> Self {
        self.entities = serde_json::to_value(entities).unwrap_or(Value::Null);
        self
    }

    /// Builds the evaluator.
    pub fn build(self) -> Evaluator<S> {
        Evaluator::new(Session::Fixed(self.values), Ok(self.entities), None)
    }
}
