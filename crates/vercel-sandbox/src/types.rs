//! Sandbox and session metadata, option values, and their wire format.

use std::collections::BTreeMap;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use vercel_drives::MountMode;

use crate::{Error, Result};

/// The lifecycle status of a sandbox or one of its sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Status {
    /// Requested and booting.
    Pending,
    /// Running: commands and files can be used.
    Running,
    /// Shutting down.
    Stopping,
    /// Stopped; a sandbox can be resumed into a new session.
    Stopped,
    /// Failed to boot or crashed.
    Failed,
    /// Aborted before it ran.
    Aborted,
    /// Stopping to take a snapshot.
    Snapshotting,
    /// A status this version of the SDK does not know.
    #[serde(other)]
    Unknown,
}

impl Status {
    /// The wire value, such as `"running"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
            Self::Snapshotting => "snapshotting",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a session stopped.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(from = "String")]
#[non_exhaustive]
pub enum StopReason {
    /// It was stopped through the API.
    Requested,
    /// It was stopped to take a snapshot.
    Snapshot,
    /// It reached its execution time limit.
    Timeout,
    /// It exited on its own.
    Exited,
    /// It failed, failed to boot, or was stopped by the platform.
    Error,
    /// A reason this version of the SDK does not know.
    Other(String),
}

impl From<String> for StopReason {
    fn from(reason: String) -> Self {
        match reason.as_str() {
            "requested" => Self::Requested,
            "snapshot" => Self::Snapshot,
            "timeout" => Self::Timeout,
            "exited" => Self::Exited,
            "error" => Self::Error,
            _ => Self::Other(reason),
        }
    }
}

/// A public URL for one of a session's ports.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Route {
    /// The port inside the sandbox.
    pub port: u16,
    /// The public URL that reaches it.
    pub url: String,
    /// The URL's subdomain.
    pub subdomain: String,
    /// `true` for a route the platform manages.
    pub system: bool,
}

impl Route {
    /// A route to `port` at `url`, not platform-managed.
    pub fn new(port: u16, url: impl Into<String>, subdomain: impl Into<String>) -> Self {
        Self {
            port,
            url: url.into(),
            subdomain: subdomain.into(),
            system: false,
        }
    }
}

/// A Drive mounted in a sandbox, as the API reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Mount {
    /// The Drive's name.
    pub drive: String,
    /// How it is mounted.
    pub mode: MountMode,
}

impl Mount {
    /// A mount of the Drive named `drive`.
    pub fn new(drive: impl Into<String>, mode: MountMode) -> Self {
        Self {
            drive: drive.into(),
            mode,
        }
    }
}

/// One boot of a sandbox, as of when it was fetched.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SessionInfo {
    /// The session id.
    pub id: String,
    /// The sandbox it belongs to.
    pub sandbox_name: Option<String>,
    /// The project that owns it.
    pub project_id: Option<String>,
    /// Its lifecycle status.
    pub status: Option<Status>,
    /// The directory relative paths and commands start from.
    pub cwd: Option<String>,
    /// The region it runs in.
    pub region: Option<String>,
    /// Memory in MB.
    pub memory: Option<u64>,
    /// Virtual CPUs.
    pub vcpus: Option<u32>,
    /// How long it may run before it is stopped.
    pub execution_time_limit: Option<Duration>,
    /// The Secure Compute network it is attached to.
    pub network_id: Option<String>,
    /// When it was requested.
    pub requested_at: Option<SystemTime>,
    /// When it started running.
    pub started_at: Option<SystemTime>,
    /// When it stopped.
    pub stopped_at: Option<SystemTime>,
    /// Why it stopped.
    pub stop_reason: Option<StopReason>,
}

impl SessionInfo {
    /// A session with this id and nothing else known; set the other fields
    /// directly. For test doubles: the client builds these from responses.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            sandbox_name: None,
            project_id: None,
            status: None,
            cwd: None,
            region: None,
            memory: None,
            vcpus: None,
            execution_time_limit: None,
            network_id: None,
            requested_at: None,
            started_at: None,
            stopped_at: None,
            stop_reason: None,
        }
    }
}

/// A sandbox's configuration and state, as of when it was fetched.
///
/// Fields the API did not report are `None` or empty. While a session is
/// attached, `status`, `cwd`, `region`, `memory`, `vcpus`,
/// `execution_time_limit` and `network_id` fall back to the session's.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SandboxInfo {
    /// The sandbox name, unique within its project.
    pub name: String,
    /// The project that owns it.
    pub project_id: String,
    /// The id of its latest session, running or not.
    pub current_session_id: String,
    /// The image it boots from.
    pub image: Option<String>,
    /// Its lifecycle status.
    pub status: Option<Status>,
    /// Whether it persists beyond its current session.
    pub persistent: Option<bool>,
    /// The snapshot its next session restores from.
    pub current_snapshot_id: Option<String>,
    /// The directory relative paths and commands start from.
    pub cwd: Option<String>,
    /// Its region.
    pub region: Option<String>,
    /// Regions it may be created in if `region` fails.
    pub failover_regions: Vec<String>,
    /// Memory in MB.
    pub memory: Option<u64>,
    /// Virtual CPUs.
    pub vcpus: Option<u32>,
    /// How long a session may run before it is stopped.
    pub execution_time_limit: Option<Duration>,
    /// The Secure Compute network it is attached to.
    pub network_id: Option<String>,
    /// How long before a session's time limit the
    /// `sandbox.session.expiring` webhook fires.
    pub expiry_notification_lead_time: Option<Duration>,
    /// When its status last changed.
    pub status_updated_at: Option<SystemTime>,
    /// When it was created.
    pub created_at: Option<SystemTime>,
    /// When it was last updated.
    pub updated_at: Option<SystemTime>,
    /// Its metadata tags.
    pub tags: BTreeMap<String, String>,
    /// Its Drive mounts, by mount path.
    pub mounts: BTreeMap<String, Mount>,
    /// Public URLs for its ports.
    pub routes: Vec<Route>,
    /// Its current session, when the response carried one.
    pub session: Option<SessionInfo>,
}

impl SandboxInfo {
    /// A sandbox with this identity and nothing else known; set the other
    /// fields directly. For test doubles: the client builds these from
    /// responses.
    pub fn new(
        name: impl Into<String>,
        project_id: impl Into<String>,
        current_session_id: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            project_id: project_id.into(),
            current_session_id: current_session_id.into(),
            image: None,
            status: None,
            persistent: None,
            current_snapshot_id: None,
            cwd: None,
            region: None,
            failover_regions: Vec::new(),
            memory: None,
            vcpus: None,
            execution_time_limit: None,
            network_id: None,
            expiry_notification_lead_time: None,
            status_updated_at: None,
            created_at: None,
            updated_at: None,
            tags: BTreeMap::new(),
            mounts: BTreeMap::new(),
            routes: Vec::new(),
            session: None,
        }
    }

    /// The public URL for `port`, if the sandbox exposes it.
    pub fn url(&self, port: u16) -> Option<&str> {
        self.routes
            .iter()
            .find(|route| route.port == port)
            .map(|route| route.url.as_str())
    }
}

/// How [`SandboxClient::list`](crate::SandboxClient::list) orders sandboxes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SortBy {
    /// By creation time.
    CreatedAt,
    /// By name; the only order a name prefix can be listed in.
    Name,
    /// By when the status last changed.
    StatusUpdatedAt,
    /// By current snapshot id.
    CurrentSnapshotId,
}

impl SortBy {
    /// The wire value, such as `"createdAt"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CreatedAt => "createdAt",
            Self::Name => "name",
            Self::StatusUpdatedAt => "statusUpdatedAt",
            Self::CurrentSnapshotId => "currentSnapshotId",
        }
    }
}

/// The direction of a listing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SortOrder {
    /// Ascending.
    Asc,
    /// Descending.
    Desc,
}

impl SortOrder {
    /// The wire value: `"asc"` or `"desc"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }
}

// --- wire format -------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireSession {
    id: String,
    #[serde(default)]
    source_sandbox_name: Option<String>,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    status: Option<Status>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    region: Option<String>,
    #[serde(default)]
    memory: Option<u64>,
    #[serde(default)]
    vcpus: Option<u32>,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    network_id: Option<String>,
    #[serde(default)]
    requested_at: Option<u64>,
    #[serde(default)]
    started_at: Option<u64>,
    #[serde(default)]
    stopped_at: Option<u64>,
    #[serde(default)]
    stop_reason: Option<StopReason>,
}

impl From<WireSession> for SessionInfo {
    fn from(wire: WireSession) -> Self {
        Self {
            id: wire.id,
            sandbox_name: wire.source_sandbox_name,
            project_id: wire.project_id,
            status: wire.status,
            cwd: wire.cwd,
            region: wire.region,
            memory: wire.memory,
            vcpus: wire.vcpus,
            execution_time_limit: wire.timeout.map(Duration::from_millis),
            network_id: wire.network_id,
            requested_at: wire.requested_at.map(from_millis),
            started_at: wire.started_at.map(from_millis),
            stopped_at: wire.stopped_at.map(from_millis),
            stop_reason: wire.stop_reason,
        }
    }
}

#[derive(Deserialize)]
struct WireRoute {
    url: String,
    port: u16,
    subdomain: String,
    #[serde(default)]
    system: bool,
}

impl From<WireRoute> for Route {
    fn from(wire: WireRoute) -> Self {
        Self {
            port: wire.port,
            url: wire.url,
            subdomain: wire.subdomain,
            system: wire.system,
        }
    }
}

#[derive(Deserialize)]
struct WireMount {
    drive: String,
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireSandbox {
    name: String,
    current_session_id: String,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    status: Option<Status>,
    #[serde(default)]
    persistent: Option<bool>,
    #[serde(default)]
    current_snapshot_id: Option<String>,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    region: Option<String>,
    #[serde(default)]
    failover_regions: Option<Vec<String>>,
    #[serde(default)]
    memory: Option<u64>,
    #[serde(default)]
    vcpus: Option<u32>,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    network_id: Option<String>,
    #[serde(default)]
    expiry_notification_lead_time: Option<u64>,
    #[serde(default)]
    status_updated_at: Option<u64>,
    #[serde(default)]
    created_at: Option<u64>,
    #[serde(default)]
    updated_at: Option<u64>,
    #[serde(default)]
    tags: Option<BTreeMap<String, String>>,
    #[serde(default)]
    mounts: Option<BTreeMap<String, WireMount>>,
}

/// `{"sandbox": {...}, "session"?: {...}, "routes"?: [...]}`.
#[derive(Deserialize)]
pub(crate) struct SandboxResponse {
    #[serde(default)]
    sandbox: Option<WireSandbox>,
    #[serde(default)]
    session: Option<WireSession>,
    #[serde(default)]
    routes: Option<Vec<WireRoute>>,
}

impl SandboxResponse {
    /// The sandbox in the response. `project_id` is the project the request
    /// was scoped to.
    pub(crate) fn into_info(self, project_id: &str) -> Result<SandboxInfo> {
        let wire = self
            .sandbox
            .ok_or_else(|| Error::unexpected("the response has no `sandbox`"))?;
        let mut info = sandbox_info(wire, project_id)?;
        if let Some(routes) = self.routes {
            info.routes = routes.into_iter().map(Route::from).collect();
        }
        if let Some(session) = self.session {
            let session = SessionInfo::from(session);
            inherit_from_session(&mut info, &session);
            info.session = Some(session);
        }
        Ok(info)
    }
}

/// A sandbox takes what it does not say from its session.
fn inherit_from_session(info: &mut SandboxInfo, session: &SessionInfo) {
    info.status = info.status.or(session.status);
    info.execution_time_limit = info.execution_time_limit.or(session.execution_time_limit);
    info.memory = info.memory.or(session.memory);
    info.vcpus = info.vcpus.or(session.vcpus);
    if info.cwd.is_none() {
        info.cwd.clone_from(&session.cwd);
    }
    if info.region.is_none() {
        info.region.clone_from(&session.region);
    }
    if info.network_id.is_none() {
        info.network_id.clone_from(&session.network_id);
    }
}

pub(crate) fn sandbox_info(wire: WireSandbox, project_id: &str) -> Result<SandboxInfo> {
    let mounts = wire
        .mounts
        .unwrap_or_default()
        .into_iter()
        .map(|(path, mount)| {
            let mode = match mount.mode.as_deref() {
                None | Some("read-write") => MountMode::ReadWrite,
                Some("snapshot") => MountMode::Snapshot,
                Some(other) => {
                    return Err(Error::unexpected(format!(
                        "unknown Drive mount mode {other:?}"
                    )));
                }
            };
            Ok((path, Mount::new(mount.drive, mode)))
        })
        .collect::<Result<_>>()?;
    Ok(SandboxInfo {
        name: wire.name,
        project_id: wire.project_id.unwrap_or_else(|| project_id.to_owned()),
        current_session_id: wire.current_session_id,
        image: wire.image,
        status: wire.status,
        persistent: wire.persistent,
        current_snapshot_id: wire.current_snapshot_id,
        cwd: wire.cwd,
        region: wire.region,
        failover_regions: wire.failover_regions.unwrap_or_default(),
        memory: wire.memory,
        vcpus: wire.vcpus,
        execution_time_limit: wire.timeout.map(Duration::from_millis),
        network_id: wire.network_id,
        expiry_notification_lead_time: wire
            .expiry_notification_lead_time
            .map(Duration::from_millis),
        status_updated_at: wire.status_updated_at.map(from_millis),
        created_at: wire.created_at.map(from_millis),
        updated_at: wire.updated_at.map(from_millis),
        tags: wire.tags.unwrap_or_default(),
        mounts,
        routes: Vec::new(),
        session: None,
    })
}

/// `{"session": {...}}`.
#[derive(Deserialize)]
pub(crate) struct SessionResponse {
    #[serde(default)]
    session: Option<WireSession>,
}

impl SessionResponse {
    /// The session, which must be the one the request was for.
    pub(crate) fn into_session(self, id: &str) -> Result<SessionInfo> {
        let session = SessionInfo::from(
            self.session
                .ok_or_else(|| Error::unexpected("the response has no `session`"))?,
        );
        if session.id != id {
            return Err(Error::unexpected(format!(
                "asked for session {id:?}, got {:?}",
                session.id
            )));
        }
        Ok(session)
    }
}

#[derive(Deserialize)]
struct Pagination {
    #[serde(default)]
    next: Option<String>,
}

/// `{"sandboxes": [...], "pagination": {"next": ...}}`.
#[derive(Deserialize)]
pub(crate) struct SandboxesResponse {
    pub(crate) sandboxes: Vec<WireSandbox>,
    #[serde(default)]
    pagination: Option<Pagination>,
}

impl SandboxesResponse {
    pub(crate) fn cursor(&mut self) -> Option<String> {
        self.pagination.take().and_then(|p| p.next)
    }
}

/// `{"sessions": [...], "pagination": {"next": ...}}`.
#[derive(Deserialize)]
pub(crate) struct SessionsResponse {
    pub(crate) sessions: Vec<WireSession>,
    #[serde(default)]
    pagination: Option<Pagination>,
}

impl SessionsResponse {
    pub(crate) fn cursor(&mut self) -> Option<String> {
        self.pagination.take().and_then(|p| p.next)
    }
}

fn from_millis(ms: u64) -> SystemTime {
    UNIX_EPOCH
        .checked_add(Duration::from_millis(ms))
        .unwrap_or(UNIX_EPOCH)
}
