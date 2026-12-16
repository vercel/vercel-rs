//! Snapshots: saved copies of a session's filesystem.
//!
//! [`Sandbox::snapshot`](crate::Sandbox::snapshot) takes one, which stops
//! the session, and returns a [`SnapshotInfo`]. A sandbox's next session
//! starts from its latest snapshot, and
//! [`Source::snapshot`](crate::Source::snapshot) starts a new sandbox from
//! one. [`SnapshotRetention`] keeps only a sandbox's latest snapshots.
//! Listings come as a [`SnapshotPage`], or as the streams [`SnapshotPages`]
//! and [`ListSnapshots`].

use std::fmt;
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use serde_json::{Map, Value};
use vercel_core::pages::{ItemPageRequest, Items, PageRequest, Pages};
use vercel_core::token::BoxFuture;

use crate::ops::ListSnapshotsRequest;
use crate::types::{Pagination, SessionResponse, WireSession, from_millis, to_millis};
use crate::{Error, Result, SessionInfo, Status, StopReason};

/// How many of a sandbox's latest snapshots are kept, and for how long.
///
/// Once a sandbox has `count` snapshots, a new one evicts the oldest, which
/// is deleted unless [`with_delete_evicted(false)`](Self::with_delete_evicted)
/// is set. The API accepts a `count` of 1 to 10.
///
/// ```
/// use std::time::Duration;
///
/// use vercel_sandbox::snapshots::SnapshotRetention;
///
/// let retention = SnapshotRetention::new(3).with_expiration(Duration::from_secs(30 * 86_400));
/// assert!(retention.delete_evicted());
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub struct SnapshotRetention {
    count: u32,
    expiration: Option<Duration>,
    delete_evicted: bool,
}

impl SnapshotRetention {
    /// Keeps the latest `count` snapshots, for the sandbox's
    /// [snapshot expiration](crate::SandboxInfo::snapshot_expiration), and
    /// deletes the evicted ones.
    pub fn new(count: u32) -> Self {
        Self {
            count,
            expiration: None,
            delete_evicted: true,
        }
    }

    /// Kept snapshots last this long instead: [`Duration::ZERO`] for ever,
    /// otherwise 1 to 3650 days.
    pub fn with_expiration(mut self, expiration: Duration) -> Self {
        self.expiration = Some(expiration);
        self
    }

    /// Whether an evicted snapshot is deleted at once (the default) or left
    /// to expire.
    pub fn with_delete_evicted(mut self, delete: bool) -> Self {
        self.delete_evicted = delete;
        self
    }

    /// How many snapshots are kept.
    pub fn count(&self) -> u32 {
        self.count
    }

    /// How long kept snapshots last, if not the sandbox's snapshot
    /// expiration.
    pub fn expiration(&self) -> Option<Duration> {
        self.expiration
    }

    /// Whether evicted snapshots are deleted at once.
    pub fn delete_evicted(&self) -> bool {
        self.delete_evicted
    }

    pub(crate) fn to_json(&self) -> Result<Value> {
        let mut retention = Map::new();
        retention.insert("count".into(), self.count.into());
        if let Some(expiration) = self.expiration {
            check_snapshot_expiration(expiration, "a snapshot retention expiration")?;
            retention.insert("expiration".into(), to_millis(expiration).into());
        }
        retention.insert("deleteEvicted".into(), self.delete_evicted.into());
        Ok(Value::Object(retention))
    }
}

/// A snapshot expiration is zero (never) or 1 to 3650 days, as vercel-py
/// and the API require.
pub(crate) fn check_snapshot_expiration(expiration: Duration, what: &str) -> Result<()> {
    const DAY: Duration = Duration::from_secs(86_400);
    if expiration.is_zero() || (DAY..=DAY * 3650).contains(&expiration) {
        return Ok(());
    }
    Err(Error::invalid_input(format!(
        "{what} must be zero (never expire) or between 1 and 3650 days"
    )))
}

/// The state of a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum SnapshotStatus {
    /// Taken and usable.
    Created,
    /// Deleted, or expired.
    Deleted,
    /// It could not be taken.
    Failed,
    /// A status this version of the SDK does not know.
    #[serde(other)]
    Unknown,
}

impl SnapshotStatus {
    /// The wire value, such as `"created"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Deleted => "deleted",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for SnapshotStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a snapshot came to be taken.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(from = "String")]
#[non_exhaustive]
pub enum SnapshotCreationMethod {
    /// Asked for through the API ([`Sandbox::snapshot`](crate::Sandbox::snapshot)).
    Manual,
    /// Taken when a persistent sandbox's session stopped.
    Automatic,
    /// A method this version of the SDK does not know.
    Other(String),
}

impl From<String> for SnapshotCreationMethod {
    fn from(method: String) -> Self {
        match method.as_str() {
            "manual" => Self::Manual,
            "automatic" => Self::Automatic,
            _ => Self::Other(method),
        }
    }
}

/// A snapshot of a session's filesystem, as of when it was fetched.
///
/// A sandbox created with [`Source::snapshot`](crate::Source::snapshot)
/// starts from it, and a sandbox whose
/// [`current_snapshot_id`](crate::SandboxInfo::current_snapshot_id)
/// names it resumes from it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SnapshotInfo {
    /// The snapshot id.
    pub id: String,
    /// The session it was taken from.
    pub source_session_id: String,
    /// Its state.
    pub status: SnapshotStatus,
    /// Its size in bytes.
    pub size_bytes: u64,
    /// When it was taken.
    pub created_at: SystemTime,
    /// When it was last updated.
    pub updated_at: Option<SystemTime>,
    /// When it was last used to start a session.
    pub last_used_at: Option<SystemTime>,
    /// When it expires; `None` if it never does. The API moves this later
    /// each time a session starts from the snapshot, so expiration counts
    /// from its last use.
    pub expires_at: Option<SystemTime>,
    /// The region it is stored in.
    pub region: Option<String>,
    /// Every region it is available in.
    pub regions: Vec<String>,
    /// How it was taken.
    pub creation_method: Option<SnapshotCreationMethod>,
    /// The snapshot that the session it was taken from started from.
    pub parent_id: Option<String>,
}

impl SnapshotInfo {
    /// A snapshot with this identity, state, size and creation time, and
    /// nothing else known; set the other fields directly. For test doubles:
    /// the client builds these from responses.
    pub fn new(
        id: impl Into<String>,
        source_session_id: impl Into<String>,
        status: SnapshotStatus,
        size_bytes: u64,
        created_at: SystemTime,
    ) -> Self {
        Self {
            id: id.into(),
            source_session_id: source_session_id.into(),
            status,
            size_bytes,
            created_at,
            updated_at: None,
            last_used_at: None,
            expires_at: None,
            region: None,
            regions: Vec::new(),
            creation_method: None,
            parent_id: None,
        }
    }
}

/// One page of [`SandboxClient::snapshots`](crate::SandboxClient::snapshots).
///
/// The default is an empty final page.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct SnapshotPage {
    /// The snapshots on this page.
    pub snapshots: Vec<SnapshotInfo>,
    /// Pass to [`ListSnapshotsRequest::cursor`] to fetch the next page;
    /// `None` on the last page.
    pub cursor: Option<String>,
}

impl SnapshotPage {
    /// A page of `snapshots`, followed by the page at `cursor` if any.
    pub fn new(snapshots: Vec<SnapshotInfo>, cursor: Option<String>) -> Self {
        Self { snapshots, cursor }
    }
}

/// A [`Stream`](futures_core::Stream) of [`SnapshotPage`]s. Created by
/// [`ListSnapshotsRequest::pages`].
pub type SnapshotPages = Pages<ListSnapshotsRequest>;

/// A [`Stream`](futures_core::Stream) of every [`SnapshotInfo`] across
/// pages. Created by [`ListSnapshotsRequest::snapshots`].
pub type ListSnapshots = Items<ListSnapshotsRequest>;

impl PageRequest for ListSnapshotsRequest {
    type Page = SnapshotPage;
    type Error = Error;

    fn fetch(self) -> BoxFuture<'static, Result<SnapshotPage>> {
        Box::pin(self.send())
    }

    /// An empty page ends the listing even with a cursor, so a cursor that
    /// never advances cannot loop forever.
    fn next_cursor(page: &SnapshotPage) -> Option<String> {
        page.cursor.clone().filter(|_| !page.snapshots.is_empty())
    }

    fn with_cursor(self, cursor: String) -> Self {
        self.cursor(cursor)
    }
}

impl ItemPageRequest for ListSnapshotsRequest {
    type Item = SnapshotInfo;

    fn into_items(page: SnapshotPage) -> Vec<SnapshotInfo> {
        page.snapshots
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireRetention {
    count: u32,
    #[serde(default)]
    expiration: Option<u64>,
    #[serde(default)]
    delete_evicted: Option<bool>,
}

impl From<WireRetention> for SnapshotRetention {
    fn from(wire: WireRetention) -> Self {
        Self {
            count: wire.count,
            expiration: wire.expiration.map(Duration::from_millis),
            delete_evicted: wire.delete_evicted.unwrap_or(true),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireSnapshot {
    id: String,
    source_session_id: String,
    status: SnapshotStatus,
    size_bytes: u64,
    created_at: u64,
    #[serde(default)]
    updated_at: Option<u64>,
    #[serde(default)]
    last_used_at: Option<u64>,
    #[serde(default)]
    expires_at: Option<u64>,
    #[serde(default)]
    region: Option<String>,
    #[serde(default)]
    regions: Option<Vec<String>>,
    #[serde(default)]
    creation_method: Option<SnapshotCreationMethod>,
    #[serde(default)]
    parent_id: Option<String>,
}

impl From<WireSnapshot> for SnapshotInfo {
    fn from(wire: WireSnapshot) -> Self {
        let regions = match (wire.regions, &wire.region) {
            (Some(regions), _) => regions,
            (None, region) => region.iter().cloned().collect(),
        };
        Self {
            id: wire.id,
            source_session_id: wire.source_session_id,
            status: wire.status,
            size_bytes: wire.size_bytes,
            created_at: from_millis(wire.created_at),
            updated_at: wire.updated_at.map(from_millis),
            last_used_at: wire.last_used_at.map(from_millis),
            expires_at: wire.expires_at.map(from_millis),
            region: wire.region,
            regions,
            creation_method: wire.creation_method,
            parent_id: wire.parent_id,
        }
    }
}

/// `{"snapshot": {...}, "session"?: {...}}`.
#[derive(Deserialize)]
pub(crate) struct SnapshotResponse {
    #[serde(default)]
    snapshot: Option<WireSnapshot>,
    #[serde(default)]
    session: Option<WireSession>,
}

impl SnapshotResponse {
    /// The snapshot, which must be the one the request was for.
    pub(crate) fn into_snapshot(self, id: &str) -> Result<SnapshotInfo> {
        let snapshot = self.snapshot()?;
        if snapshot.id != id {
            return Err(Error::unexpected(format!(
                "asked for snapshot {id:?}, got {:?}",
                snapshot.id
            )));
        }
        Ok(snapshot)
    }

    /// A new snapshot of the session `id`, and that session, which must be
    /// in the response. The API reports the session as still
    /// `snapshotting`; it is recorded as stopped by the snapshot, as a fetch
    /// moments later reports it.
    pub(crate) fn into_taken(mut self, id: &str) -> Result<(SnapshotInfo, SessionInfo)> {
        let session = SessionResponse {
            session: self.session.take(),
            sandbox: None,
        };
        let (mut session, _) = session.into_session(id)?;
        if matches!(session.status, None | Some(Status::Snapshotting)) {
            session.status = Some(Status::Stopped);
            session.stop_reason.get_or_insert(StopReason::Snapshot);
        }
        Ok((self.snapshot()?, session))
    }

    fn snapshot(self) -> Result<SnapshotInfo> {
        let wire = self
            .snapshot
            .ok_or_else(|| Error::unexpected("the response has no `snapshot`"))?;
        Ok(wire.into())
    }
}

/// `{"snapshots": [...], "pagination": {"next": ...}}`.
#[derive(Deserialize)]
pub(crate) struct SnapshotsResponse {
    pub(crate) snapshots: Vec<WireSnapshot>,
    #[serde(default)]
    pagination: Option<Pagination>,
}

impl SnapshotsResponse {
    pub(crate) fn cursor(&mut self) -> Option<String> {
        self.pagination.take().and_then(|p| p.next)
    }
}
