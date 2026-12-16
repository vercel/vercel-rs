//! Sandbox and session metadata, option values, and their wire format.

use std::collections::BTreeMap;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{Map, Value};
use vercel_drives::MountMode;

use crate::network_policy::{self, NetworkPolicyInfo};
use crate::snapshots::{SnapshotRetention, WireRetention};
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
    /// Its network policy.
    pub network_policy: Option<NetworkPolicyInfo>,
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
            network_policy: None,
            requested_at: None,
            started_at: None,
            stopped_at: None,
            stop_reason: None,
        }
    }
}

/// A sandbox's configuration and state, as of when it was fetched.
///
/// Fields the API did not report are `None` or empty. `status` is the
/// session's when a response carries both, and `cwd`, `region`, `memory`,
/// `vcpus`, `execution_time_limit`, `network_id` and `network_policy` are
/// the session's where the sandbox does not report its own. Such a field is
/// not updated when the session later changes: read
/// [`session`](Self::session) for the session's current values.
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
    /// The network policy of its sessions. The API reports only domains and
    /// subnets here; a session's [`network_policy`](SessionInfo::network_policy)
    /// also lists its rules.
    pub network_policy: Option<NetworkPolicyInfo>,
    /// How long its snapshots last unless one is given its own expiration;
    /// [`Duration::ZERO`] if they never expire.
    pub snapshot_expiration: Option<Duration>,
    /// How many of its latest snapshots are kept, and for how long.
    pub snapshot_retention: Option<SnapshotRetention>,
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
            network_policy: None,
            snapshot_expiration: None,
            snapshot_retention: None,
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

    /// Records `session`, fresh from a response, as the current session.
    /// The sandbox's status is then the session's, and what the sandbox
    /// does not say for itself (cwd, region, resources, time limit,
    /// network) is taken from it.
    pub(crate) fn attach(&mut self, session: SessionInfo) {
        self.status = session.status.or(self.status);
        self.keep(session);
    }

    /// Keeps `session`, known from an earlier response, as the current
    /// session: it only supplies what the sandbox does not say, its status
    /// included, since the sandbox's is the newer.
    pub(crate) fn keep(&mut self, session: SessionInfo) {
        self.status = self.status.or(session.status);
        self.execution_time_limit = self.execution_time_limit.or(session.execution_time_limit);
        self.memory = self.memory.or(session.memory);
        self.vcpus = self.vcpus.or(session.vcpus);
        if self.cwd.is_none() {
            self.cwd.clone_from(&session.cwd);
        }
        if self.region.is_none() {
            self.region.clone_from(&session.region);
        }
        if self.network_id.is_none() {
            self.network_id.clone_from(&session.network_id);
        }
        if self.network_policy.is_none() {
            self.network_policy.clone_from(&session.network_policy);
        }
        self.session = Some(session);
    }

    /// The session's status when one is attached, else the sandbox's.
    pub(crate) fn effective_status(&self) -> Option<Status> {
        self.session
            .as_ref()
            .and_then(|session| session.status)
            .or(self.status)
    }
}

/// What a new sandbox's filesystem is initialized from.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Source {
    /// A Git repository.
    Git(GitSource),
    /// A tarball at a URL.
    Tarball {
        /// The tarball's URL.
        url: String,
    },
    /// A snapshot of another session ([`SnapshotInfo`](crate::snapshots::SnapshotInfo)).
    Snapshot {
        /// The snapshot's id.
        snapshot_id: String,
    },
}

impl Source {
    /// A tarball at `url`.
    pub fn tarball(url: impl Into<String>) -> Self {
        Self::Tarball { url: url.into() }
    }

    /// The snapshot with this id.
    pub fn snapshot(snapshot_id: impl Into<String>) -> Self {
        Self::Snapshot {
            snapshot_id: snapshot_id.into(),
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        let mut source = Map::new();
        match self {
            Self::Git(git) => {
                source.insert("type".into(), "git".into());
                source.insert("url".into(), git.url.as_str().into());
                if let Some(depth) = git.depth {
                    source.insert("depth".into(), depth.into());
                }
                if let Some(revision) = &git.revision {
                    source.insert("revision".into(), revision.as_str().into());
                }
                if let Some((username, password)) = &git.credentials {
                    source.insert("username".into(), username.as_str().into());
                    source.insert("password".into(), password.as_str().into());
                }
            }
            Self::Tarball { url } => {
                source.insert("type".into(), "tarball".into());
                source.insert("url".into(), url.as_str().into());
            }
            Self::Snapshot { snapshot_id } => {
                source.insert("type".into(), "snapshot".into());
                source.insert("snapshotId".into(), snapshot_id.as_str().into());
            }
        }
        Value::Object(source)
    }
}

impl From<GitSource> for Source {
    fn from(git: GitSource) -> Self {
        Self::Git(git)
    }
}

/// A Git repository to clone into a new sandbox.
///
/// `Debug` never prints the password.
///
/// ```
/// use vercel_sandbox::GitSource;
///
/// let source = GitSource::new("https://github.com/vercel/next.js")
///     .revision("canary")
///     .depth(1);
/// # drop(source);
/// ```
#[derive(Clone, PartialEq, Eq)]
#[must_use]
pub struct GitSource {
    url: String,
    depth: Option<u32>,
    revision: Option<String>,
    credentials: Option<(String, String)>,
}

impl GitSource {
    /// The repository at `url`.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            depth: None,
            revision: None,
            credentials: None,
        }
    }

    /// Clones only the last `depth` commits.
    pub fn depth(mut self, depth: u32) -> Self {
        self.depth = Some(depth);
        self
    }

    /// Checks out this branch, tag or commit.
    pub fn revision(mut self, revision: impl Into<String>) -> Self {
        self.revision = Some(revision.into());
        self
    }

    /// Authenticates the clone, for a private repository.
    pub fn credentials(mut self, username: impl Into<String>, password: impl Into<String>) -> Self {
        self.credentials = Some((username.into(), password.into()));
        self
    }
}

impl fmt::Debug for GitSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitSource")
            .field("url", &self.url)
            .field("depth", &self.depth)
            .field("revision", &self.revision)
            .field("credentials", &self.credentials.as_ref().map(|_| "***"))
            .finish()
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
    #[serde(default, deserialize_with = "network_policy::deserialize_info")]
    network_policy: Option<NetworkPolicyInfo>,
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
            network_policy: wire.network_policy,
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
    #[serde(default, deserialize_with = "network_policy::deserialize_info")]
    network_policy: Option<NetworkPolicyInfo>,
    #[serde(default)]
    snapshot_expiration: Option<u64>,
    #[serde(default)]
    keep_last_snapshots: Option<WireRetention>,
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
    /// The sandbox in a full response: what it leaves out is unknown.
    /// `project_id` is the project the request was scoped to.
    pub(crate) fn into_info(self, project_id: &str) -> Result<SandboxInfo> {
        self.into_info_over(project_id, None)
    }

    /// The sandbox in a response that may leave out its session, routes and
    /// mounts, which then stay as they are in `previous`.
    pub(crate) fn into_update_of(self, previous: &SandboxInfo) -> Result<SandboxInfo> {
        self.into_info_over(&previous.project_id, Some(previous))
    }

    fn into_info_over(
        self,
        project_id: &str,
        previous: Option<&SandboxInfo>,
    ) -> Result<SandboxInfo> {
        let wire = self
            .sandbox
            .ok_or_else(|| Error::unexpected("the response has no `sandbox`"))?;
        let mut info = match previous {
            Some(previous) => wire.into_update_of(previous)?,
            None => sandbox_info(wire, project_id)?,
        };
        if let Some(routes) = self.routes {
            info.routes = routes.into_iter().map(Route::from).collect();
        }
        // A session other than the sandbox's current one says nothing
        // about the sandbox.
        if let Some(session) = self.session
            && session.id == info.current_session_id
        {
            info.attach(session.into());
        }
        Ok(info)
    }
}

impl WireSandbox {
    /// This sandbox over `previous`: a response with only the sandbox keeps
    /// the routes, the session (while it is still the current one) and, when
    /// it lists none, the mounts already known.
    pub(crate) fn into_update_of(self, previous: &SandboxInfo) -> Result<SandboxInfo> {
        let has_mounts = self.mounts.is_some();
        let mut info = sandbox_info(self, &previous.project_id)?;
        info.routes.clone_from(&previous.routes);
        let current = previous
            .session
            .clone()
            .filter(|session| session.id == info.current_session_id);
        if let Some(session) = current {
            info.keep(session);
        }
        if !has_mounts {
            info.mounts.clone_from(&previous.mounts);
        }
        Ok(info)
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
        network_policy: wire.network_policy,
        snapshot_expiration: wire.snapshot_expiration.map(Duration::from_millis),
        snapshot_retention: wire.keep_last_snapshots.map(SnapshotRetention::from),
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

/// `{"session": {...}, "sandbox"?: {...}}`.
#[derive(Deserialize)]
pub(crate) struct SessionResponse {
    #[serde(default)]
    pub(crate) session: Option<WireSession>,
    #[serde(default)]
    pub(crate) sandbox: Option<WireSandbox>,
}

impl SessionResponse {
    /// The session, which must be the one the request was for.
    pub(crate) fn into_session(self, id: &str) -> Result<(SessionInfo, Option<WireSandbox>)> {
        let session = SessionInfo::from(
            self.session
                .ok_or_else(|| Error::unexpected("the response has no `session`"))?,
        );
        let sandbox = self.sandbox;
        if session.id != id {
            return Err(Error::unexpected(format!(
                "asked for session {id:?}, got {:?}",
                session.id
            )));
        }
        Ok((session, sandbox))
    }
}

#[derive(Deserialize)]
pub(crate) struct Pagination {
    #[serde(default)]
    pub(crate) next: Option<String>,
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

pub(crate) fn from_millis(ms: u64) -> SystemTime {
    UNIX_EPOCH
        .checked_add(Duration::from_millis(ms))
        .unwrap_or(UNIX_EPOCH)
}

pub(crate) fn to_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
