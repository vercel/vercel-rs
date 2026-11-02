//! [`Datafile`]: one project's flag definitions for one environment.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::engine::eval::{self, Params, Resolved};
use crate::engine::model::{self, FlagEntry, SegmentEntry};
use crate::{Error, Evaluation, EvaluationError, Result};

/// The definitions of every flag in one project and environment, as served by
/// `GET /v1/datafile` and printed by `vercel flags datafile --json`.
///
/// Cheap to clone (an `Arc` inside). Evaluation is local and synchronous; a
/// datafile never changes, the client swaps in newer ones.
///
/// ```
/// use serde_json::json;
/// use vercel_flags_core::{Datafile, Reason};
///
/// let datafile = Datafile::from_json(br#"{
///     "projectId": "prj_1",
///     "environment": "production",
///     "definitions": {
///         "summer-sale": { "variants": [false, true], "environments": { "production": 1 } }
///     }
/// }"#)?;
/// let sale = datafile.evaluate("summer-sale", false, &json!({}));
/// assert!(*sale.value());
/// assert_eq!(sale.reason(), Reason::Paused);
/// # Ok::<(), vercel_flags_core::Error>(())
/// ```
#[derive(Clone)]
pub struct Datafile {
    inner: Arc<Inner>,
}

struct Inner {
    project_id: String,
    environment: String,
    revision: Option<u64>,
    config_updated_at: Option<f64>,
    /// When a client fetched it (ms since the epoch), if it says so.
    fetched_at: Option<f64>,
    flags: HashMap<String, FlagEntry>,
    segments: HashMap<String, SegmentEntry>,
}

impl fmt::Debug for Datafile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Datafile")
            .field("project_id", &self.inner.project_id)
            .field("environment", &self.inner.environment)
            .field("revision", &self.inner.revision)
            .field("flags", &self.inner.flags.len())
            .finish_non_exhaustive()
    }
}

impl Datafile {
    /// Parses a datafile. Accepts the API's JSON and the CLI's
    /// `{ "datafile": … }` wrapper. Flags that cannot be decoded evaluate to
    /// their default with [`EvaluationError::InvalidDefinition`]; only a
    /// malformed envelope (no project, environment or definitions) fails here.
    pub fn from_json(json: &[u8]) -> Result<Self> {
        let value: Value = serde_json::from_slice(json)
            .map_err(|err| Error::InvalidDatafile(format!("not JSON: {err}").into()))?;
        Self::from_value(value)
    }

    /// Parses a datafile from a JSON value; see [`from_json`](Self::from_json).
    pub fn from_value(mut value: Value) -> Result<Self> {
        if let Some(inner) = value.get_mut("datafile")
            && inner.is_object()
        {
            value = inner.take();
        }
        let invalid = |what: &str| Error::InvalidDatafile(what.to_owned().into());
        let map = value
            .as_object()
            .ok_or_else(|| invalid("expected an object"))?;
        let text = |key: &str| {
            map.get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| invalid(&format!("missing `{key}`")))
        };
        let flags = map
            .get("definitions")
            .and_then(Value::as_object)
            .ok_or_else(|| invalid("missing `definitions`"))?
            .iter()
            .map(|(key, def)| (key.clone(), model::flag(def)))
            .collect();
        let segments = map
            .get("segments")
            .and_then(Value::as_object)
            .map(|segments| {
                segments
                    .iter()
                    .map(|(id, segment)| (id.clone(), model::segment(segment)))
                    .collect()
            })
            .unwrap_or_default();
        // `configUpdatedAt` is a number or a numeric string.
        let config_updated_at = match map.get("configUpdatedAt") {
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => Some(crate::engine::js::string_to_number(s)),
            _ => None,
        }
        .filter(|ts| ts.is_finite() && *ts > 0.0);
        Ok(Self {
            inner: Arc::new(Inner {
                project_id: text("projectId")?,
                environment: text("environment")?,
                revision: map.get("revision").and_then(Value::as_u64),
                config_updated_at,
                fetched_at: map
                    .get("fetchedAt")
                    .and_then(Value::as_f64)
                    .filter(|ts| ts.is_finite() && *ts >= 0.0),
                flags,
                segments,
            }),
        })
    }

    /// The project these flags belong to.
    pub fn project_id(&self) -> &str {
        &self.inner.project_id
    }

    /// The environment the flags are evaluated in, chosen by the server from
    /// the credential.
    pub fn environment(&self) -> &str {
        &self.inner.environment
    }

    /// The datafile's revision number, when present.
    pub fn revision(&self) -> Option<u64> {
        self.inner.revision
    }

    /// When the configuration last changed, in milliseconds since the epoch;
    /// newer datafiles replace older ones by this value.
    pub fn config_updated_at(&self) -> Option<f64> {
        self.inner.config_updated_at
    }

    /// When a client fetched this datafile (`fetchedAt`, ms since the
    /// epoch), if recorded.
    pub(crate) fn fetched_at(&self) -> Option<f64> {
        self.inner.fetched_at
    }

    /// The keys of every flag in the datafile.
    pub fn keys(&self) -> impl Iterator<Item = &str> + '_ {
        self.inner.flags.keys().map(String::as_str)
    }

    /// Evaluates `key` for `entities` (a JSON object such as
    /// `{"user": {"id": "u1"}}`), serving `default` when the flag is missing,
    /// invalid, or its value is not a `T`.
    pub fn evaluate<T: DeserializeOwned>(
        &self,
        key: &str,
        default: T,
        entities: &Value,
    ) -> Evaluation<T> {
        self.evaluate_at(key, default, entities, SystemTime::now())
    }

    /// Like [`evaluate`](Self::evaluate) at a given time, which only
    /// matters for rollouts.
    pub fn evaluate_at<T: DeserializeOwned>(
        &self,
        key: &str,
        default: T,
        entities: &Value,
        now: SystemTime,
    ) -> Evaluation<T> {
        self.evaluate_with_at(key, default, entities, now, deserialize)
    }

    /// Like [`evaluate_at`](Self::evaluate_at), converting the variant's
    /// value with `convert`; an `Err` serves the default with
    /// [`EvaluationError::TypeMismatch`].
    pub fn evaluate_with_at<T>(
        &self,
        key: &str,
        default: T,
        entities: &Value,
        now: SystemTime,
        convert: impl FnOnce(&Value) -> std::result::Result<T, String>,
    ) -> Evaluation<T> {
        let resolved = match self.resolve(key, entities, now) {
            Ok(resolved) => resolved,
            Err(err) => return Evaluation::from_error(default, err),
        };
        match convert(resolved.value) {
            Ok(value) => {
                let evaluation = Evaluation::new(value, resolved.reason);
                match resolved.variant_id {
                    Some(id) => evaluation.with_variant_id(id),
                    None => evaluation,
                }
            }
            Err(message) => {
                Evaluation::from_error(default, EvaluationError::TypeMismatch(message.into()))
            }
        }
    }

    /// Evaluates to the raw variant, without a type.
    pub(crate) fn resolve<'a>(
        &'a self,
        key: &str,
        entities: &Value,
        now: SystemTime,
    ) -> std::result::Result<ResolvedValue<'a>, EvaluationError> {
        let def = match self.inner.flags.get(key) {
            None => return Err(EvaluationError::FlagNotFound),
            Some(Err(message)) => {
                return Err(EvaluationError::InvalidDefinition(message.as_str().into()));
            }
            Some(Ok(def)) => def,
        };
        // Missing entities evaluate like an empty object.
        let empty = Value::Object(serde_json::Map::new());
        let entities = if entities.is_null() { &empty } else { entities };
        let now_ms = now
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_millis() as f64);
        let params = Params {
            def,
            entities,
            segments: &self.inner.segments,
            now_ms,
        };
        match eval::evaluate(&params, &self.inner.environment) {
            Ok(Resolved::Variant { index, reason }) => Ok(ResolvedValue {
                value: def.variants.get(index).unwrap_or(&Value::Null),
                variant_id: def.variant_ids.get(index).cloned().flatten(),
                reason,
            }),
            Ok(Resolved::Error(message)) => Err(EvaluationError::InvalidDefinition(message.into())),
            Err(eval::Invalid(message)) => Err(EvaluationError::InvalidDefinition(message.into())),
        }
    }
}

/// Deserializes a variant's value into `T`.
pub(crate) fn deserialize<T: DeserializeOwned>(value: &Value) -> std::result::Result<T, String> {
    T::deserialize(value).map_err(|err| err.to_string())
}

/// An evaluated variant before conversion to the caller's type.
pub(crate) struct ResolvedValue<'a> {
    pub(crate) value: &'a Value,
    pub(crate) variant_id: Option<String>,
    pub(crate) reason: crate::Reason,
}
