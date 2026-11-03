//! Request builders returned by [`FlagsClient`] methods.
//! Set options, then `.await` them (or call `.send()`).

use std::collections::HashMap;
use std::fmt;
use std::future::IntoFuture;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use http::HeaderMap;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::time::Instant;
use vercel_core::token::BoxFuture;
use vercel_headers::RequestContext;

use crate::cache::Origin;
use crate::client::Inner;
use crate::report::{Event, ReadEvent, now_ms};
use crate::request::RequestInfo;
use crate::{Evaluation, EvaluationError, FlagsClient, Snapshot};

/// Request data and entities shared by the builders.
#[derive(Default)]
struct Context {
    request: Option<RequestInfo>,
    entities: Option<Result<Value, EvaluationError>>,
}

impl Context {
    fn entities(&self) -> Result<Value, EvaluationError> {
        self.entities.clone().unwrap_or(Ok(Value::Null))
    }
}

/// Loads a snapshot for one request and records the config read.
pub(crate) async fn take_snapshot(inner: Arc<Inner>, request: Option<RequestInfo>) -> Snapshot {
    let started = Instant::now();
    // Without explicit headers, the enclosing request scope's, read when the
    // future first runs.
    let mut request = request
        .or_else(|| RequestContext::current().map(|ctx| RequestInfo::from_headers(ctx.headers())));
    // Only Vercel sets `x-vercel-oidc-token`; elsewhere any client could.
    if !inner.on_vercel
        && let Some(request) = &mut request
    {
        request.oidc_token = None;
    }
    inner.auth.observe(request.as_ref());
    match inner.read(request.as_ref()).await {
        Ok(read) => {
            // Config reads count once per Vercel request (`x-vercel-id`).
            if let Some(request) = &request
                && request.request_id.is_some()
            {
                let live = inner.sync.live.load(Ordering::Relaxed);
                let running = inner.sync.running.load(Ordering::Relaxed);
                inner.record(Event::Read(ReadEvent {
                    ts: now_ms(),
                    request_id: request.request_id.clone(),
                    host: request.host.clone(),
                    cache_status: if read.cached { "HIT" } else { "MISS" },
                    cache_action: if live {
                        "FOLLOWING"
                    } else if running {
                        "REFRESHING"
                    } else {
                        "NONE"
                    },
                    blocking: !read.cached,
                    first_read: inner.reports.take_first_read(),
                    duration_ms: started.elapsed().as_millis() as u64,
                    config_updated_at: read.datafile.config_updated_at(),
                    origin: match read.origin {
                        Origin::Provided => "embedded",
                        Origin::Fetched => "in-memory",
                    },
                    mode: if inner.version_headers {
                        "vercel"
                    } else if live {
                        "stream"
                    } else if running {
                        "poll"
                    } else {
                        "offline"
                    },
                    revision: read.datafile.revision(),
                }));
            }
            Snapshot::new(read.datafile, inner)
        }
        Err(err) => {
            tracing::debug!(error = %err, "no Vercel Flags definitions; serving defaults");
            Snapshot::failed(err, inner)
        }
    }
}

macro_rules! context_setters {
    () => {
        /// The evaluation context: any `Serialize` value, typically an object
        /// of entities such as `{"user": {"id": "u1"}}`.
        pub fn entities(mut self, entities: &impl Serialize) -> Self {
            self.context.entities = Some(crate::snapshot::to_entities(entities));
            self
        }

        /// The incoming request's headers. On Vercel they carry the
        /// config-version header, the OIDC token and the request id; only
        /// those values are kept. Without this, the headers of the
        /// enclosing [`RequestContext::scope`] are used, if any.
        pub fn headers(mut self, headers: &HeaderMap) -> Self {
            self.context.request = Some(RequestInfo::from_headers(headers));
            self
        }
    };
}

/// Evaluates one flag. Created by [`FlagsClient::evaluate`].
#[must_use = "requests do nothing until awaited"]
pub struct EvaluateRequest<T> {
    client: FlagsClient,
    key: String,
    default: T,
    context: Context,
}

impl<T> fmt::Debug for EvaluateRequest<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvaluateRequest")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl<T: DeserializeOwned + Send + 'static> EvaluateRequest<T> {
    pub(crate) fn new(client: FlagsClient, key: String, default: T) -> Self {
        Self {
            client,
            key,
            default,
            context: Context::default(),
        }
    }

    context_setters!();

    /// Evaluates the flag. Never fails: errors serve the default.
    pub async fn send(self) -> Evaluation<T> {
        let entities = match self.context.entities() {
            Ok(entities) => entities,
            Err(err) => return Evaluation::from_error(self.default, err),
        };
        let snapshot = take_snapshot(self.client.inner, self.context.request).await;
        snapshot.evaluate_value(&self.key, self.default, &entities)
    }
}

impl<T: DeserializeOwned + Send + 'static> IntoFuture for EvaluateRequest<T> {
    type Output = Evaluation<T>;
    type IntoFuture = BoxFuture<'static, Evaluation<T>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

/// Evaluates several flags against one datafile revision. Created by
/// [`FlagsClient::bulk_evaluate`].
#[must_use = "requests do nothing until awaited"]
pub struct BulkEvaluateRequest {
    client: FlagsClient,
    flags: Vec<(String, Value)>,
    context: Context,
}

impl fmt::Debug for BulkEvaluateRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BulkEvaluateRequest")
            .field("flags", &self.flags.len())
            .finish_non_exhaustive()
    }
}

impl BulkEvaluateRequest {
    pub(crate) fn new(client: FlagsClient, flags: Vec<(String, Value)>) -> Self {
        Self {
            client,
            flags,
            context: Context::default(),
        }
    }

    context_setters!();

    /// Evaluates every flag, keyed by flag key. Never fails.
    pub async fn send(self) -> HashMap<String, Evaluation<Value>> {
        let entities = self.context.entities();
        let snapshot = take_snapshot(self.client.inner, self.context.request).await;
        self.flags
            .into_iter()
            .map(|(key, default)| {
                let evaluation = match &entities {
                    Ok(entities) => snapshot.evaluate_value(&key, default, entities),
                    Err(err) => Evaluation::from_error(default, err.clone()),
                };
                (key, evaluation)
            })
            .collect()
    }
}

impl IntoFuture for BulkEvaluateRequest {
    type Output = HashMap<String, Evaluation<Value>>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

/// Takes a [`Snapshot`] for one request. Created by [`FlagsClient::snapshot`].
#[must_use = "requests do nothing until awaited"]
pub struct SnapshotRequest {
    client: FlagsClient,
    request: Option<RequestInfo>,
}

impl fmt::Debug for SnapshotRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SnapshotRequest").finish_non_exhaustive()
    }
}

impl SnapshotRequest {
    pub(crate) fn new(client: FlagsClient) -> Self {
        Self {
            client,
            request: None,
        }
    }

    /// The incoming request's headers; see [`EvaluateRequest::headers`].
    pub fn headers(mut self, headers: &HeaderMap) -> Self {
        self.request = Some(RequestInfo::from_headers(headers));
        self
    }

    /// Takes the snapshot. Never fails: without definitions, the snapshot
    /// serves defaults and reports why in [`Snapshot::error`].
    pub async fn send(self) -> Snapshot {
        take_snapshot(self.client.inner, self.request).await
    }
}

impl IntoFuture for SnapshotRequest {
    type Output = Snapshot;
    type IntoFuture = BoxFuture<'static, Snapshot>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}
