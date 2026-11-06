//! [`Snapshot`]: one datafile revision for one request.

use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::client::Inner;
use crate::report::{EvaluationEvent, Event, now_ms};
use crate::{Datafile, Evaluation, EvaluationError};

/// One datafile revision taken for one request, evaluated synchronously.
///
/// Every flag evaluated through a snapshot sees the same definitions, and each
/// evaluation is counted for usage reporting. Higher layers (`vercel-flags`,
/// an OpenFeature adapter) take one snapshot per request and evaluate
/// through it. Cheap to clone.
#[derive(Clone)]
pub struct Snapshot {
    datafile: Option<Datafile>,
    error: Option<Arc<crate::Error>>,
    client: Option<Arc<Inner>>,
}

impl fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Snapshot")
            .field("datafile", &self.datafile)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl Snapshot {
    pub(crate) fn new(datafile: Datafile, client: Arc<Inner>) -> Self {
        Self {
            datafile: Some(datafile),
            error: None,
            // Offline clients report nothing.
            client: (!client.offline).then_some(client),
        }
    }

    /// No definitions: every evaluation serves its default, and is still
    /// counted (as an error), as in `@vercel/flags-core`.
    pub(crate) fn failed(error: Arc<crate::Error>, client: Arc<Inner>) -> Self {
        Self {
            datafile: None,
            error: Some(error),
            client: (!client.offline).then_some(client),
        }
    }

    /// A failed snapshot that reports nothing (the blocking runtime is gone).
    #[cfg(feature = "blocking")]
    pub(crate) fn unavailable(error: Arc<crate::Error>) -> Self {
        Self {
            datafile: None,
            error: Some(error),
            client: None,
        }
    }

    /// A snapshot of `datafile` that reports nothing, e.g. for tests.
    pub fn from_datafile(datafile: Datafile) -> Self {
        Self {
            datafile: Some(datafile),
            error: None,
            client: None,
        }
    }

    /// The datafile, unless none could be loaded.
    pub fn datafile(&self) -> Option<&Datafile> {
        self.datafile.as_ref()
    }

    /// Why no datafile could be loaded; every evaluation then serves its
    /// default with [`EvaluationError::Unavailable`].
    pub fn error(&self) -> Option<&crate::Error> {
        self.error.as_deref()
    }

    /// Evaluates `key` for `entities` (any `Serialize` value, typically an
    /// object like `{"user": {"id": "u1"}}`).
    pub fn evaluate<T: DeserializeOwned>(
        &self,
        key: &str,
        default: T,
        entities: &impl Serialize,
    ) -> Evaluation<T> {
        match to_entities(entities) {
            Ok(entities) => self.evaluate_value(key, default, &entities),
            Err(err) => Evaluation::from_error(default, err),
        }
    }

    /// Like [`evaluate`](Self::evaluate) with already serialized entities.
    pub fn evaluate_value<T: DeserializeOwned>(
        &self,
        key: &str,
        default: T,
        entities: &Value,
    ) -> Evaluation<T> {
        self.evaluate_with(key, default, entities, crate::datafile::deserialize)
    }

    /// Like [`evaluate_value`](Self::evaluate_value), converting the
    /// variant's value with `convert` (an `Err` serves the default with
    /// [`EvaluationError::TypeMismatch`]). For adapters with their own value
    /// types: the evaluation is counted with the outcome actually served.
    pub fn evaluate_with<T>(
        &self,
        key: &str,
        default: T,
        entities: &Value,
        convert: impl FnOnce(&Value) -> Result<T, String>,
    ) -> Evaluation<T> {
        let evaluation = match &self.datafile {
            Some(datafile) => {
                datafile.evaluate_with_at(key, default, entities, SystemTime::now(), convert)
            }
            None => {
                let message = self
                    .error
                    .as_ref()
                    .map_or_else(|| "no datafile".to_owned(), ToString::to_string);
                Evaluation::from_error(default, EvaluationError::Unavailable(message.into()))
            }
        };
        if let Some(client) = &self.client {
            client.record(Event::Evaluation(EvaluationEvent {
                ts: now_ms(),
                flag_key: key.to_owned(),
                variant_id: evaluation.variant_id().map(str::to_owned),
                reason: evaluation.reason(),
                revision: self.datafile.as_ref().and_then(Datafile::revision),
            }));
        }
        evaluation
    }
}

/// Serializes an evaluation context.
pub(crate) fn to_entities(entities: &impl Serialize) -> Result<Value, EvaluationError> {
    serde_json::to_value(entities).map_err(|err| {
        EvaluationError::InvalidDefinition(format!("entities do not serialize: {err}").into())
    })
}
