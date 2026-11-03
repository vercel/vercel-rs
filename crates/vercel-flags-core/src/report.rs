//! Usage reporting to `POST /v1/ingest`: config reads (billing) and
//! evaluation counts (dashboard charts), batched on one shared schedule.
//!
//! Events go into a lock-free queue; a flush drains it, deduplicates reads per
//! request, aggregates evaluations per minute and posts chunks of at most
//! 2000 events through the retry policy. A batch that keeps failing is
//! dropped with a warning: reporting never blocks or fails evaluations.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossbeam_queue::SegQueue;
use http::{HeaderName, HeaderValue, header};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::Reason;
use crate::client::Inner;

/// Events kept while no flush runs; beyond it, new events are dropped.
const MAX_QUEUED: usize = 100_000;
/// Events per ingest request (the server's limit is above this).
const MAX_EVENTS_PER_REQUEST: usize = 2000;
/// A batch is flushed this long after its last event…
pub(crate) const IDLE_FLUSH: Duration = Duration::from_secs(5);
/// …or this long after its first, whichever comes first.
pub(crate) const MAX_FLUSH: Duration = Duration::from_secs(60);
const MINUTE_MS: u64 = 60_000;

const FLUSH_REASON: HeaderName = HeaderName::from_static("x-vercel-flags-flush-reason");
const EVALUATING_OIDC_TOKEN: HeaderName = HeaderName::from_static("x-vercel-flags-oidc-token");

#[derive(Clone, Copy, Debug)]
pub(crate) enum FlushReason {
    IdleTimeout,
    MaxTimeout,
    Shutdown,
}

impl FlushReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::IdleTimeout => "idle_timeout",
            Self::MaxTimeout => "max_timeout",
            Self::Shutdown => "shutdown",
        }
    }
}

pub(crate) enum Event {
    Read(ReadEvent),
    Evaluation(EvaluationEvent),
}

pub(crate) struct ReadEvent {
    pub(crate) ts: u64,
    pub(crate) request_id: Option<String>,
    pub(crate) host: Option<String>,
    pub(crate) cache_status: &'static str,
    pub(crate) cache_action: &'static str,
    pub(crate) blocking: bool,
    pub(crate) first_read: bool,
    pub(crate) duration_ms: u64,
    pub(crate) config_updated_at: Option<f64>,
    pub(crate) origin: &'static str,
    pub(crate) mode: &'static str,
    pub(crate) revision: Option<u64>,
}

pub(crate) struct EvaluationEvent {
    pub(crate) ts: u64,
    pub(crate) flag_key: String,
    pub(crate) variant_id: Option<String>,
    pub(crate) reason: Reason,
    pub(crate) revision: Option<u64>,
}

/// Evaluations are counted per flag, variant, reason, revision and minute.
type CountKey = (String, Option<String>, Reason, Option<u64>, u64);

/// Process details attached to config reads, read once from the environment.
struct Process {
    deployment_id: Option<String>,
    region: Option<String>,
    environment: Option<String>,
}

// @lat: [[flags#Crates#Core Crate#Usage And Evaluation Reporting]]
pub(crate) struct Reports {
    pub(crate) evaluations: bool,
    pub(crate) client_name: Option<String>,
    queue: SegQueue<Event>,
    queued: AtomicUsize,
    /// Milliseconds since `epoch` of the batch's first and last events.
    batch_start: AtomicU64,
    last_event: AtomicU64,
    epoch: Instant,
    /// A flush is scheduled or running; later callers join it.
    flushing: AtomicBool,
    /// Ingest requests in flight, which `shutdown()` waits for.
    sending: AtomicUsize,
    sent: Notify,
    first_read: AtomicBool,
    process: Process,
    metric_environment: Option<HeaderValue>,
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Reports {
    pub(crate) fn new(
        env: &vercel_core::env::Env,
        evaluations: bool,
        client_name: Option<String>,
        metric_environment: Option<HeaderValue>,
    ) -> Self {
        let env = |name: &str| env.get(name).map(str::to_owned);
        Self {
            evaluations,
            client_name,
            queue: SegQueue::new(),
            queued: AtomicUsize::new(0),
            batch_start: AtomicU64::new(0),
            last_event: AtomicU64::new(0),
            epoch: Instant::now(),
            flushing: AtomicBool::new(false),
            sending: AtomicUsize::new(0),
            sent: Notify::new(),
            first_read: AtomicBool::new(true),
            process: Process {
                deployment_id: env("VERCEL_DEPLOYMENT_ID"),
                region: env("VERCEL_REGION"),
                environment: env("VERCEL_ENV"),
            },
            metric_environment,
        }
    }

    /// `true` exactly once, for the client's first read.
    pub(crate) fn take_first_read(&self) -> bool {
        self.first_read.swap(false, Ordering::Relaxed)
    }

    pub(crate) fn push(&self, event: Event) {
        if let Event::Evaluation(_) = event
            && !self.evaluations
        {
            return;
        }
        if self.queued.fetch_add(1, Ordering::Relaxed) >= MAX_QUEUED {
            self.queued.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        let now = self.elapsed_ms();
        let _ = self
            .batch_start
            .compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed);
        self.last_event.store(now, Ordering::Relaxed);
        self.queue.push(event);
    }

    fn elapsed_ms(&self) -> u64 {
        (Instant::now() - self.epoch).as_millis().max(1) as u64
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// How long until the current batch is due (zero if it is); `None` if
    /// nothing is queued.
    fn until_due(&self, idle: Duration) -> Option<Duration> {
        if self.is_empty() {
            return None;
        }
        let now = self.elapsed_ms();
        let start = self.batch_start.load(Ordering::Relaxed);
        let last = self.last_event.load(Ordering::Relaxed);
        let idle_at = last + idle.as_millis() as u64;
        let max_at = start + MAX_FLUSH.as_millis() as u64;
        let due_at = if start == 0 {
            idle_at
        } else {
            idle_at.min(max_at)
        };
        Some(Duration::from_millis(due_at.saturating_sub(now)))
    }

    /// When the current batch is due, if it is.
    pub(crate) fn due(&self, idle: Duration) -> Option<FlushReason> {
        if self.is_empty() {
            return None;
        }
        let now = self.elapsed_ms();
        let start = self.batch_start.load(Ordering::Relaxed);
        let last = self.last_event.load(Ordering::Relaxed);
        if start != 0 && now.saturating_sub(start) >= MAX_FLUSH.as_millis() as u64 {
            Some(FlushReason::MaxTimeout)
        } else if now.saturating_sub(last) >= idle.as_millis() as u64 {
            Some(FlushReason::IdleTimeout)
        } else {
            None
        }
    }

    /// Takes the events queued so far and builds the ingest payloads. Events
    /// queued meanwhile wait for the next batch, so a busy queue cannot keep
    /// one drain going.
    fn drain(&self) -> Vec<Value> {
        self.batch_start.store(0, Ordering::Relaxed);
        let mut remaining = self.queue.len();
        let mut reads = Vec::new();
        let mut seen_requests = std::collections::HashSet::new();
        // (count, first timestamp) per flag, variant, reason, revision, minute.
        let mut counts: HashMap<CountKey, (u64, u64)> = HashMap::new();
        while remaining > 0
            && let Some(event) = self.queue.pop()
        {
            remaining -= 1;
            self.queued.fetch_sub(1, Ordering::Relaxed);
            match event {
                Event::Read(read) => {
                    // One config read per request.
                    if let Some(id) = &read.request_id
                        && !seen_requests.insert(id.clone())
                    {
                        continue;
                    }
                    reads.push(self.read_payload(&read));
                }
                Event::Evaluation(e) => {
                    let bucket = e.ts / MINUTE_MS * MINUTE_MS;
                    let entry = counts
                        .entry((e.flag_key, e.variant_id, e.reason, e.revision, bucket))
                        .or_insert((0, e.ts));
                    entry.0 += 1;
                }
            }
        }
        // An event queued during the drain set a batch start; if this drain
        // took it, none is pending any more.
        if self.queue.is_empty() {
            self.batch_start.store(0, Ordering::Relaxed);
        }
        let evaluations = counts.into_iter().map(
            |((flag_key, variant, reason, revision, bucket), (count, ts))| {
                let mut payload = json!({
                    "flagKey": flag_key,
                    "reason": reason.as_str(),
                    "evaluationCount": count,
                    "periodStartedAt": bucket,
                });
                if let Some(variant) = variant {
                    payload["variant"] = json!(variant);
                }
                if let Some(name) = &self.client_name {
                    payload["clientName"] = json!(name);
                }
                if let Some(revision) = revision {
                    payload["revision"] = json!(revision.to_string());
                }
                json!({ "type": "FLAG_EVALUATION", "ts": ts, "payload": payload })
            },
        );
        reads.into_iter().chain(evaluations).collect()
    }

    fn read_payload(&self, read: &ReadEvent) -> Value {
        let mut payload = json!({
            "configOrigin": read.origin,
            "cacheStatus": read.cache_status,
            "cacheAction": read.cache_action,
            "cacheIsBlocking": read.blocking,
            "duration": read.duration_ms,
            "mode": read.mode,
        });
        let mut set = |key: &str, value: Option<Value>| {
            if let Some(value) = value {
                payload[key] = value;
            }
        };
        set(
            "deploymentId",
            self.process.deployment_id.clone().map(Value::from),
        );
        set("region", self.process.region.clone().map(Value::from));
        set(
            "environment",
            self.process.environment.clone().map(Value::from),
        );
        set("vercelRequestId", read.request_id.clone().map(Value::from));
        set("invocationHost", read.host.clone().map(Value::from));
        set("configUpdatedAt", read.config_updated_at.map(Value::from));
        set(
            "revision",
            read.revision.map(|r| Value::from(r.to_string())),
        );
        set(
            "cacheIsFirstRead",
            read.first_read.then_some(Value::Bool(true)),
        );
        json!({ "type": "FLAGS_CONFIG_READ", "ts": read.ts, "payload": payload })
    }
}

/// Drained events on their way to ingest.
struct Batch<'a> {
    events: Vec<Value>,
    _sending: Sending<'a>,
}

/// Counts an ingest send in flight until dropped.
struct Sending<'a>(&'a Reports);

impl Drop for Sending<'_> {
    fn drop(&mut self) {
        if self.0.sending.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.sent.notify_waiters();
        }
    }
}

impl Inner {
    /// Queues a usage event, unless the client is offline or its credential
    /// was rejected (as in `@vercel/flags-core`, until data arrives again).
    pub(crate) fn record(&self, event: Event) {
        if !self.offline && !self.unauthorized.load(Ordering::Relaxed) {
            self.reports.push(event);
        }
    }

    /// Waits until no ingest request is in flight.
    pub(crate) async fn sends_finished(&self) {
        loop {
            let mut sent = std::pin::pin!(self.reports.sent.notified());
            sent.as_mut().enable();
            if self.reports.sending.load(Ordering::Acquire) == 0 {
                return;
            }
            sent.await;
        }
    }

    /// Sends every queued event now.
    pub(crate) async fn send_reports(&self, reason: FlushReason) {
        if let Some(batch) = self.take_reports() {
            self.post_reports(batch, reason).await;
        }
    }

    /// Takes every queued event, counted as in flight until sent.
    fn take_reports(&self) -> Option<Batch<'_>> {
        if self.offline {
            return None;
        }
        self.reports.sending.fetch_add(1, Ordering::AcqRel);
        let sending = Sending(&self.reports);
        let events = self.reports.drain();
        // Without a usable credential the send would fail: drop the events
        // rather than letting the queue fill.
        if events.is_empty() || self.unauthorized.load(Ordering::Relaxed) {
            return None;
        }
        Some(Batch {
            events,
            _sending: sending,
        })
    }

    async fn post_reports(&self, batch: Batch<'_>, reason: FlushReason) {
        let events = &batch.events;
        let url = self.endpoint("/v1/ingest");
        let mut headers = self.base_headers();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        headers.insert(FLUSH_REASON, HeaderValue::from_static(reason.as_str()));
        if let Some(env) = &self.reports.metric_environment {
            headers.insert(crate::fetch::VERCEL_ENV, env.clone());
        }
        if let Some(oidc) = self.auth.deployment_oidc()
            && let Ok(token) = oidc.token(None).await
            && let Ok(value) = HeaderValue::from_str(token.expose())
        {
            let mut value = value;
            value.set_sensitive(true);
            headers.insert(EVALUATING_OIDC_TOKEN, value);
        }
        for chunk in events.chunks(MAX_EVENTS_PER_REQUEST) {
            let body = Value::Array(chunk.to_vec()).to_string();
            let sent = self
                .send_with_retries(
                    |token| {
                        self.http
                            .post(url.clone())
                            .headers(headers.clone())
                            .bearer_auth(token.expose())
                            .body(body.clone())
                    },
                    None,
                    64 * 1024,
                )
                .await;
            if let Err(err) = sent {
                tracing::warn!(error = %err, events = chunk.len(), "dropped Vercel Flags usage events");
            }
        }
    }

    /// The shared flush schedule: the first caller waits until the batch is
    /// idle (or old enough) and sends it; callers during that wait return at
    /// once, their events ride along. The batch is released before it is
    /// sent, so events queued meanwhile start a new batch with a new owner.
    pub(crate) async fn flush_when_due(self: Arc<Self>) {
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        loop {
            // A background refresh asked for by a stale read starts now, not
            // behind a running flush; concurrent refreshes share one fetch.
            if self.cache.refresh_pending.swap(false, Ordering::Relaxed) {
                let _ = self.refresh(None).await;
            }
            if self.reports.is_empty() {
                return;
            }
            if self
                .reports
                .flushing
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return;
            }
            let reset = Reset(&self.reports.flushing);
            // ±20% jitter on the idle wait spreads flushes from many instances.
            let idle = IDLE_FLUSH.mul_f64(0.8 + fastrand::f64() * 0.4);
            // Later events push the idle deadline back, so re-check after waking.
            let mut due = None;
            while let Some(wait) = self.reports.until_due(idle) {
                if let Some(reason) = self.reports.due(idle) {
                    due = Some(reason);
                    break;
                }
                tokio::time::sleep(wait.max(Duration::from_millis(1))).await;
            }
            let batch = due.and_then(|_| self.take_reports());
            drop(reset);
            if let (Some(batch), Some(reason)) = (batch, due) {
                self.post_reports(batch, reason).await;
            }
            // Look again: an event queued between the drain and the release
            // saw this flush running and relies on it.
        }
    }
}
