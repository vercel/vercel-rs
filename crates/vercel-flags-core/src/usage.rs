//! Usage counted between flushes: config reads (billing) and evaluation
//! counts (dashboard charts), and the `/v1/ingest` events they become.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::time::Instant;

use crate::Reason;

/// Distinct pending events kept while nothing flushes; beyond it, new ones
/// are dropped.
const MAX_PENDING: usize = 100_000;
/// A batch is flushed this long after its last event…
const IDLE_FLUSH: Duration = Duration::from_secs(5);
/// …or this long after its first, whichever comes first.
const MAX_FLUSH: Duration = Duration::from_secs(60);
const MINUTE_MS: u64 = 60_000;

/// Why a batch is sent, as the `X-Vercel-Flags-Flush-Reason` header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FlushReason {
    IdleTimeout,
    MaxTimeout,
    Shutdown,
}

impl FlushReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::IdleTimeout => "idle_timeout",
            Self::MaxTimeout => "max_timeout",
            Self::Shutdown => "shutdown",
        }
    }
}

/// What became of an event handed to [`Usage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recorded {
    /// Added to the pending batch.
    Counted,
    /// Added, and the first of a new batch: the driver needs waking to
    /// schedule its flush.
    Started,
    /// Dropped: too much is pending.
    Dropped,
}

/// One request's read of the flag definitions.
#[derive(Debug)]
pub(crate) struct ConfigRead {
    /// `x-vercel-id`: a request is billed for one read.
    pub(crate) request_id: String,
    pub(crate) host: Option<String>,
    /// Definitions were in memory before the read.
    pub(crate) cached: bool,
    /// The read waited for the driver.
    pub(crate) blocking: bool,
    pub(crate) first_read: bool,
    pub(crate) duration: Duration,
    /// The definitions came from the network, not the builder.
    pub(crate) fetched: bool,
    pub(crate) version_headers: bool,
    pub(crate) driver_running: bool,
    pub(crate) config_updated_at: Option<f64>,
    pub(crate) revision: Option<u64>,
}

/// Evaluations are counted per flag, variant, reason, revision and minute.
type CountKey = (String, Option<String>, Reason, Option<u64>, u64);

/// Process details attached to config reads, read once from the environment.
#[derive(Clone, Debug, Default)]
pub(crate) struct Process {
    pub(crate) deployment_id: Option<String>,
    pub(crate) region: Option<String>,
    pub(crate) environment: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct Usage {
    /// (count, timestamp of the first) per key.
    counts: HashMap<CountKey, (u64, u64)>,
    reads: Vec<(u64, ConfigRead)>,
    seen_requests: HashSet<String>,
    first_at: Option<Instant>,
    last_at: Option<Instant>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

impl Usage {
    fn len(&self) -> usize {
        self.counts.len() + self.reads.len()
    }

    fn touch(&mut self) -> Recorded {
        let now = Instant::now();
        self.last_at = Some(now);
        match self.first_at.replace(self.first_at.unwrap_or(now)) {
            Some(_) => Recorded::Counted,
            None => Recorded::Started,
        }
    }

    /// Counts one evaluation.
    pub(crate) fn record_evaluation(
        &mut self,
        flag_key: &str,
        variant_id: Option<&str>,
        reason: Reason,
        revision: Option<u64>,
    ) -> Recorded {
        let ts = now_ms();
        let key = (
            flag_key.to_owned(),
            variant_id.map(str::to_owned),
            reason,
            revision,
            ts / MINUTE_MS * MINUTE_MS,
        );
        if !self.counts.contains_key(&key) && self.len() >= MAX_PENDING {
            return Recorded::Dropped;
        }
        self.counts.entry(key).or_insert((0, ts)).0 += 1;
        self.touch()
    }

    /// Records a config read, once per request.
    pub(crate) fn record_read(&mut self, read: ConfigRead) -> Recorded {
        if self.seen_requests.contains(&read.request_id) {
            return Recorded::Counted;
        }
        if self.len() >= MAX_PENDING {
            return Recorded::Dropped;
        }
        self.seen_requests.insert(read.request_id.clone());
        self.reads.push((now_ms(), read));
        self.touch()
    }

    /// When the pending batch should be sent and why: five seconds after its
    /// last event, or a minute after its first, whichever comes first.
    pub(crate) fn due_at(&self) -> Option<(Instant, FlushReason)> {
        let idle = (self.last_at? + IDLE_FLUSH, FlushReason::IdleTimeout);
        let max = (self.first_at? + MAX_FLUSH, FlushReason::MaxTimeout);
        Some(if max.0 <= idle.0 { max } else { idle })
    }

    /// Takes everything pending as `/v1/ingest` events.
    pub(crate) fn take(&mut self, process: &Process, client_name: Option<&str>) -> Vec<Value> {
        let usage = std::mem::take(self);
        let reads = usage
            .reads
            .into_iter()
            .map(|(ts, read)| read_event(ts, read, process));
        let evaluations = usage.counts.into_iter().map(
            |((flag_key, variant, reason, revision, bucket), (count, ts))| {
                let mut payload = json!({
                    "flagKey": flag_key,
                    "reason": reason.as_str(),
                    "evaluationCount": count,
                    "periodStartedAt": bucket,
                });
                set(&mut payload, "variant", variant);
                set(&mut payload, "clientName", client_name);
                set(&mut payload, "revision", revision.map(|r| r.to_string()));
                json!({ "type": "FLAG_EVALUATION", "ts": ts, "payload": payload })
            },
        );
        reads.chain(evaluations).collect()
    }
}

fn set(payload: &mut Value, key: &str, value: Option<impl Into<Value>>) {
    if let Some(value) = value {
        payload[key] = value.into();
    }
}

fn read_event(ts: u64, read: ConfigRead, process: &Process) -> Value {
    let mut payload = json!({
        "vercelRequestId": read.request_id,
        "configOrigin": if read.fetched { "in-memory" } else { "embedded" },
        "cacheStatus": if read.cached { "HIT" } else { "MISS" },
        "cacheAction": if read.driver_running { "REFRESHING" } else { "NONE" },
        "cacheIsBlocking": read.blocking,
        "duration": read.duration.as_millis() as u64,
        "mode": if read.version_headers { "vercel" } else { "poll" },
    });
    set(&mut payload, "deploymentId", process.deployment_id.clone());
    set(&mut payload, "region", process.region.clone());
    set(&mut payload, "environment", process.environment.clone());
    set(&mut payload, "invocationHost", read.host);
    set(&mut payload, "configUpdatedAt", read.config_updated_at);
    set(
        &mut payload,
        "revision",
        read.revision.map(|r| r.to_string()),
    );
    set(
        &mut payload,
        "cacheIsFirstRead",
        read.first_read.then_some(true),
    );
    json!({ "type": "FLAGS_CONFIG_READ", "ts": ts, "payload": payload })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(request_id: &str) -> ConfigRead {
        ConfigRead {
            request_id: request_id.to_owned(),
            host: Some("shop.test".to_owned()),
            cached: true,
            blocking: false,
            first_read: false,
            duration: Duration::from_millis(3),
            fetched: true,
            version_headers: true,
            driver_running: true,
            config_updated_at: Some(1_700_000_000_000.0),
            revision: Some(4),
        }
    }

    // @lat: [[tests#vercel-flags-core#Usage is aggregated into ingest events]]
    #[test]
    fn usage_is_aggregated_into_ingest_events() {
        let mut usage = Usage::default();
        assert!(usage.due_at().is_none());
        // Only a batch's first event asks for the driver to be woken.
        let first = usage.record_evaluation("sale", Some("on"), Reason::RuleMatch, Some(4));
        assert_eq!(first, Recorded::Started);
        for _ in 0..2 {
            let next = usage.record_evaluation("sale", Some("on"), Reason::RuleMatch, Some(4));
            assert_eq!(next, Recorded::Counted);
        }
        usage.record_evaluation("sale", None, Reason::Error, None);
        usage.record_read(read("req-1"));
        usage.record_read(read("req-1"));
        usage.record_read(read("req-2"));
        let (_, reason) = usage.due_at().unwrap();
        assert_eq!(reason, FlushReason::IdleTimeout);

        let process = Process {
            deployment_id: Some("dpl_1".to_owned()),
            region: Some("iad1".to_owned()),
            environment: Some("production".to_owned()),
        };
        let events = usage.take(&process, Some("my-app"));
        let reads: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "FLAGS_CONFIG_READ")
            .collect();
        // One read per request.
        assert_eq!(reads.len(), 2);
        let payload = &reads[0]["payload"];
        assert_eq!(payload["vercelRequestId"], "req-1");
        assert_eq!(payload["invocationHost"], "shop.test");
        assert_eq!(payload["configOrigin"], "in-memory");
        assert_eq!(payload["cacheStatus"], "HIT");
        assert_eq!(payload["mode"], "vercel");
        assert_eq!(payload["revision"], "4");
        assert_eq!(payload["deploymentId"], "dpl_1");
        assert_eq!(payload["environment"], "production");
        assert!(payload.get("cacheIsFirstRead").is_none());

        let count = |reason: &str| {
            events
                .iter()
                .find(|e| e["type"] == "FLAG_EVALUATION" && e["payload"]["reason"] == reason)
                .map(|e| e["payload"].clone())
                .unwrap()
        };
        let matched = count("rule_match");
        assert_eq!(matched["evaluationCount"], 3);
        assert_eq!(matched["flagKey"], "sale");
        assert_eq!(matched["variant"], "on");
        assert_eq!(matched["clientName"], "my-app");
        assert_eq!(matched["periodStartedAt"].as_u64().unwrap() % MINUTE_MS, 0);
        let failed = count("error");
        assert_eq!(failed["evaluationCount"], 1);
        assert!(failed.get("variant").is_none() && failed.get("revision").is_none());

        // Taking empties the batch, so a request can be billed again later.
        assert!(usage.take(&process, None).is_empty());
        assert!(usage.due_at().is_none());
        assert_eq!(
            usage.record_read(read("req-1")),
            Recorded::Started,
            "a new batch"
        );
    }
}
