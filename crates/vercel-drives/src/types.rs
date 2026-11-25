//! Drive results and option values.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

/// A Drive: a named persistent filesystem in one project and region.
///
/// A snapshot of the Drive's metadata when it was fetched. Pass it (or its
/// name) to the next operation, or mount it with [`Drive::mount`] /
/// [`Drive::snapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Drive {
    /// The unique Drive id.
    pub id: String,
    /// The Drive name, unique within its project.
    pub name: String,
    /// The project that owns the Drive.
    pub project_id: String,
    /// The region where the Drive's data is stored.
    pub region: String,
    /// The maximum Drive size in bytes.
    pub max_size_bytes: u64,
    /// The Drive this one was forked from, if any.
    pub parent_drive_id: Option<String>,
    /// The original Drive at the root of this Drive's forks, if any.
    pub root_drive_id: Option<String>,
    /// The sandbox session the Drive is attached to, if any.
    pub current_session_id: Option<String>,
    /// The sandbox the Drive is attached to, if any.
    pub current_sandbox_name: Option<String>,
    /// When the Drive was created.
    pub created_at: SystemTime,
    /// When the Drive was last updated.
    pub updated_at: SystemTime,
}

impl Drive {
    /// A Drive with these properties, not forked and not attached; set the
    /// optional fields directly. For test doubles: the client builds Drives
    /// from API responses.
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        project_id: impl Into<String>,
        region: impl Into<String>,
        max_size_bytes: u64,
        created_at: SystemTime,
        updated_at: SystemTime,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            project_id: project_id.into(),
            region: region.into(),
            max_size_bytes,
            parent_drive_id: None,
            root_drive_id: None,
            current_session_id: None,
            current_sandbox_name: None,
            created_at,
            updated_at,
        }
    }

    /// A read-write mount of this Drive.
    pub fn mount(&self) -> DriveMount {
        DriveMount::from(self)
    }

    /// A read-only, point-in-time mount of this Drive.
    pub fn snapshot(&self) -> DriveMount {
        DriveMount::from(self).with_mode(MountMode::Snapshot)
    }
}

/// The result of [`DriveClient::get_or_create`](crate::DriveClient::get_or_create).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct GetOrCreateDrive {
    /// The Drive, existing or new.
    pub drive: Drive,
    /// `true` if this call created it.
    pub created: bool,
}

impl GetOrCreateDrive {
    /// A result for `drive`, `created` by the call or not.
    pub fn new(drive: Drive, created: bool) -> Self {
        Self { drive, created }
    }
}

/// One page of [`DriveClient::list`](crate::DriveClient::list).
///
/// The default is an empty final page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ListPage {
    /// The Drives on this page.
    pub drives: Vec<Drive>,
    /// Pass to [`ListRequest::cursor`](crate::ops::ListRequest::cursor) to
    /// fetch the next page; `None` on the last page.
    pub cursor: Option<String>,
}

impl ListPage {
    /// A page of `drives`, followed by the page at `cursor` if any.
    pub fn new(drives: Vec<Drive>, cursor: Option<String>) -> Self {
        Self { drives, cursor }
    }
}

/// Where a new Drive stores its data.
///
/// `&str` and `String` convert into [`Region::Id`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Region {
    /// A region id, such as `"sfo1"`.
    Id(String),
    /// The region of the current Vercel Function (`VERCEL_REGION` in the
    /// client's context), when it runs on Vercel; otherwise no region is
    /// sent and the API places the Drive.
    Current,
}

impl Region {
    /// The environment variable [`Region::Current`] reads.
    pub const ENV_VAR: &'static str = "VERCEL_REGION";
}

impl From<&str> for Region {
    fn from(id: &str) -> Self {
        Self::Id(id.to_owned())
    }
}

impl From<String> for Region {
    fn from(id: String) -> Self {
        Self::Id(id)
    }
}

/// How [`DriveClient::list`](crate::DriveClient::list) orders Drives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SortBy {
    /// By creation time.
    CreatedAt,
    /// By last update.
    UpdatedAt,
    /// By name. The only order a [name prefix](crate::ops::ListRequest::name_prefix)
    /// can be used with.
    Name,
}

impl SortBy {
    /// The wire value (`sortBy`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CreatedAt => "createdAt",
            Self::UpdatedAt => "updatedAt",
            Self::Name => "name",
        }
    }
}

/// Ascending or descending order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SortOrder {
    /// Oldest or alphabetically first.
    Asc,
    /// Newest or alphabetically last; the default.
    #[default]
    Desc,
}

impl SortOrder {
    /// The wire value (`sortOrder`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }
}

/// How a sandbox mounts a Drive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MountMode {
    /// Read-write; a Drive is mounted read-write by one sandbox at a time.
    #[default]
    ReadWrite,
    /// A read-only, point-in-time view of the Drive.
    Snapshot,
}

impl MountMode {
    /// The wire value: `"read-write"` or `"snapshot"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadWrite => "read-write",
            Self::Snapshot => "snapshot",
        }
    }
}

/// A Drive to mount in a sandbox, and how.
///
/// Made from a [`Drive`] (which also records its project and region, so a
/// sandbox can check they match its own) or from a Drive name.
///
/// ```
/// use vercel_drives::{DriveMount, MountMode};
///
/// let cache = DriveMount::new("cache");
/// assert_eq!(cache.mode(), MountMode::ReadWrite);
/// let source = DriveMount::new("shared-source").with_mode(MountMode::Snapshot);
/// assert_eq!(source.name(), "shared-source");
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriveMount {
    name: String,
    mode: MountMode,
    project_id: Option<String>,
    region: Option<String>,
}

impl DriveMount {
    /// A read-write mount of the Drive named `name`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            mode: MountMode::ReadWrite,
            project_id: None,
            region: None,
        }
    }

    /// This mount with `mode`.
    #[must_use]
    pub fn with_mode(mut self, mode: MountMode) -> Self {
        self.mode = mode;
        self
    }

    /// The Drive's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// How the Drive is mounted.
    pub fn mode(&self) -> MountMode {
        self.mode
    }

    /// The Drive's project, when made from a [`Drive`].
    pub fn project_id(&self) -> Option<&str> {
        self.project_id.as_deref()
    }

    /// The Drive's region, when made from a [`Drive`].
    pub fn region(&self) -> Option<&str> {
        self.region.as_deref()
    }
}

impl From<&Drive> for DriveMount {
    fn from(drive: &Drive) -> Self {
        Self {
            name: drive.name.clone(),
            mode: MountMode::ReadWrite,
            project_id: Some(drive.project_id.clone()),
            region: Some(drive.region.clone()),
        }
    }
}

impl From<Drive> for DriveMount {
    fn from(drive: Drive) -> Self {
        Self {
            name: drive.name,
            mode: MountMode::ReadWrite,
            project_id: Some(drive.project_id),
            region: Some(drive.region),
        }
    }
}

impl From<&str> for DriveMount {
    fn from(name: &str) -> Self {
        Self::new(name)
    }
}

impl From<String> for DriveMount {
    fn from(name: String) -> Self {
        Self::new(name)
    }
}

// --- wire format -------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireDrive {
    id: String,
    name: String,
    project_id: String,
    region: String,
    max_size_bytes: u64,
    #[serde(default)]
    parent_drive_id: Option<String>,
    #[serde(default)]
    root_drive_id: Option<String>,
    #[serde(default)]
    current_session_id: Option<String>,
    #[serde(default)]
    current_sandbox_name: Option<String>,
    created_at: u64,
    updated_at: u64,
}

impl From<WireDrive> for Drive {
    fn from(wire: WireDrive) -> Self {
        Self {
            id: wire.id,
            name: wire.name,
            project_id: wire.project_id,
            region: wire.region,
            max_size_bytes: wire.max_size_bytes,
            parent_drive_id: wire.parent_drive_id,
            root_drive_id: wire.root_drive_id,
            current_session_id: wire.current_session_id,
            current_sandbox_name: wire.current_sandbox_name,
            created_at: from_millis(wire.created_at),
            updated_at: from_millis(wire.updated_at),
        }
    }
}

fn from_millis(ms: u64) -> SystemTime {
    UNIX_EPOCH
        .checked_add(Duration::from_millis(ms))
        .unwrap_or(UNIX_EPOCH)
}

/// `{"drive": {...}}`.
#[derive(Deserialize)]
pub(crate) struct DriveResponse {
    pub(crate) drive: WireDrive,
}

/// `{"drives": [...], "pagination": {"next": ...}}`.
#[derive(Deserialize)]
pub(crate) struct DrivesResponse {
    drives: Vec<WireDrive>,
    #[serde(default)]
    pagination: Option<Pagination>,
}

#[derive(Deserialize)]
struct Pagination {
    #[serde(default)]
    next: Option<String>,
}

impl From<DrivesResponse> for ListPage {
    fn from(page: DrivesResponse) -> Self {
        Self {
            drives: page.drives.into_iter().map(Drive::from).collect(),
            cursor: page.pagination.and_then(|p| p.next),
        }
    }
}
