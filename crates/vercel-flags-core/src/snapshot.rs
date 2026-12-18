//! [`Snapshot`]: one revision of the definitions, for one request.

use std::fmt;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::client::{Inner, lock};
use crate::{Datafile, Evaluation, EvaluationError};

/// The flag definitions as they were when the snapshot was taken, so every
/// flag a request reads comes from the same revision. Created by
/// [`FlagsClient::snapshot`](crate::FlagsClient::snapshot).
///
/// ```no_run
/// # async fn run(flags: vercel_flags_core::FlagsClient) {
/// use serde_json::json;
///
/// let entities = json!({ "user": { "id": "u1" } });
/// let snapshot = flags.snapshot().await;
/// let sale = snapshot.evaluate("summer-sale", false, &entities);
/// let checkout = snapshot.evaluate("checkout", "classic".to_owned(), &entities);
/// # drop((sale, checkout)); }
/// ```
#[derive(Clone)]
pub struct Snapshot {
    datafile: Option<Datafile>,
    /// Why there are no definitions.
    unavailable: Option<Arc<str>>,
    inner: Arc<Inner>,
}

impl fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Snapshot")
            .field("datafile", &self.datafile)
            .field("unavailable", &self.unavailable)
            .finish_non_exhaustive()
    }
}

impl Snapshot {
    pub(crate) fn new(
        datafile: Option<Datafile>,
        unavailable: Option<String>,
        inner: Arc<Inner>,
    ) -> Self {
        Self {
            datafile,
            unavailable: unavailable.map(Arc::from),
            inner,
        }
    }

    /// The definitions, unless none could be loaded.
    pub fn datafile(&self) -> Option<&Datafile> {
        self.datafile.as_ref()
    }

    /// Evaluates `key` for `entities` (a JSON object such as
    /// `{"user": {"id": "u1"}}`), serving `default` when the flag is missing
    /// or invalid, its value is not a `T`, or there are no definitions.
    /// Synchronous; the evaluation is counted for the usage report.
    pub fn evaluate<T: DeserializeOwned>(
        &self,
        key: &str,
        default: T,
        entities: &Value,
    ) -> Evaluation<T> {
        let Some(datafile) = &self.datafile else {
            let message = self.unavailable.clone().unwrap_or_else(|| "".into());
            return Evaluation::from_error(default, EvaluationError::Unavailable(message));
        };
        let evaluation = datafile.evaluate(key, default, entities);
        if self.inner.evaluation_metrics {
            let recorded = lock(&self.inner.shared).usage.record_evaluation(
                key,
                evaluation.variant_id(),
                evaluation.reason(),
                datafile.revision(),
            );
            self.inner.recorded(recorded);
        }
        evaluation
    }
}
