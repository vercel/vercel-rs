//! Request builders, one per operation.
//!
//! Each is created by a [`SandboxClient`] or [`Sandbox`] method, configured
//! with chained setters and finished with `.send().await`. Every builder
//! also implements [`IntoFuture`], so `.send()` may be left out:
//! `sandboxes.get("preview").await?`.
//!
//! Only builders live here; everything they return is at the crate root.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use http::{Method, StatusCode};
use serde::{Serialize, Serializer};
use serde_json::{Map, Value};
use vercel_core::credentials::ProjectCredentials;
use vercel_core::into_future;
use vercel_drives::DriveMount;

use crate::handle::{extend_session, fetch_session, take_snapshot, update_session_policy};
use crate::request::{ApiCall, Retries, check_name};
use crate::snapshots::{
    ListSnapshots, SnapshotInfo, SnapshotPage, SnapshotPages, SnapshotResponse, SnapshotRetention,
    SnapshotsResponse, check_snapshot_expiration,
};
use crate::types::{SandboxResponse, SandboxesResponse, SessionsResponse, sandbox_info, to_millis};
use crate::{
    Error, GetOrCreateSandbox, ListPage, ListPages, ListSandboxes, ListSessions, NetworkPolicy,
    Region, Result, Sandbox, SandboxClient, SandboxInfo, Session, SessionPage, SessionPages,
    SortBy, SortOrder, Source, Status, mounts, network_policy,
};

/// The configuration a sandbox can be created, forked or updated with.
///
/// Serializes to the body fields it maps to directly; `mounts` and `region`
/// need the project and client, and `network_policy` is checked as it is
/// encoded, so [`Config::body`] adds them.
#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    #[serde(skip_serializing_if = "Option::is_none")]
    ports: Option<Vec<u16>>,
    #[serde(
        rename = "timeout",
        serialize_with = "millis",
        skip_serializing_if = "Option::is_none"
    )]
    execution_time_limit: Option<Duration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resources: Option<Resources>,
    #[serde(skip_serializing_if = "Option::is_none")]
    persistent: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    network_id: Option<String>,
    #[serde(skip)]
    network_policy: Option<NetworkPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    env: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tags: Option<BTreeMap<String, String>>,
    #[serde(skip)]
    mounts: Option<Vec<(String, DriveMount)>>,
    #[serde(skip)]
    region: Option<Region>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failover_regions: Option<Vec<String>>,
    #[serde(serialize_with = "millis", skip_serializing_if = "Option::is_none")]
    expiry_notification_lead_time: Option<Duration>,
    #[serde(serialize_with = "millis", skip_serializing_if = "Option::is_none")]
    snapshot_expiration: Option<Duration>,
    #[serde(skip)]
    snapshot_retention: Option<SnapshotRetention>,
}

#[derive(Clone, Debug, Default, Serialize)]
struct Resources {
    #[serde(skip_serializing_if = "Option::is_none")]
    vcpus: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory: Option<u64>,
}

fn millis<S: Serializer>(duration: &Option<Duration>, serializer: S) -> Result<S::Ok, S::Error> {
    duration.map(to_millis).serialize(serializer)
}

/// Environment values are often secrets: only their names are printed.
impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let env = self.env.as_ref().map(|env| env.keys().collect::<Vec<_>>());
        f.debug_struct("Config")
            .field("ports", &self.ports)
            .field("execution_time_limit", &self.execution_time_limit)
            .field("resources", &self.resources)
            .field("persistent", &self.persistent)
            .field("network_id", &self.network_id)
            .field("network_policy", &self.network_policy)
            .field("env", &env)
            .field("tags", &self.tags)
            .field("mounts", &self.mounts)
            .field("region", &self.region)
            .field("failover_regions", &self.failover_regions)
            .field(
                "expiry_notification_lead_time",
                &self.expiry_notification_lead_time,
            )
            .field("snapshot_expiration", &self.snapshot_expiration)
            .field("snapshot_retention", &self.snapshot_retention)
            .finish()
    }
}

/// What an unset `mounts` means for the request.
#[derive(Clone, Copy, PartialEq)]
enum Mounts {
    /// Creation leaves out an empty mount map.
    OmitEmpty,
    /// A fork always says which Drives it mounts: none unless set.
    Always,
    /// An update leaves mounts alone unless set, and an empty map removes
    /// them all.
    IfSet,
}

impl Config {
    /// The body fields for this configuration. `region` is the already
    /// resolved one.
    fn body(
        &self,
        project_id: &str,
        region: Option<&str>,
        policy: Mounts,
    ) -> Result<Map<String, Value>> {
        if let Some(regions) = &self.failover_regions {
            for (index, region) in regions.iter().enumerate() {
                if region.is_empty() || regions[..index].contains(region) {
                    return Err(Error::invalid_input(
                        "failover regions must be distinct region ids",
                    ));
                }
            }
        }
        if let Some(expiration) = self.snapshot_expiration {
            check_snapshot_expiration(expiration, "a snapshot expiration")?;
        }
        let Ok(Value::Object(mut body)) = serde_json::to_value(self) else {
            unreachable!("a Config serializes to a JSON object");
        };
        let mounts = match (&self.mounts, policy) {
            (Some(mounts), _) => Some(mounts::serialize(mounts, project_id, region)?),
            (None, Mounts::Always) => Some(Map::new()),
            (None, _) => None,
        };
        if let Some(mounts) = mounts
            && !(mounts.is_empty() && policy == Mounts::OmitEmpty)
        {
            body.insert("mounts".into(), mounts.into());
        }
        if let Some(region) = region {
            body.insert("region".into(), region.into());
        }
        if let Some(policy) = &self.network_policy {
            body.insert(
                "networkPolicy".into(),
                network_policy::to_json(policy)?.into(),
            );
        }
        if let Some(retention) = &self.snapshot_retention {
            body.insert("keepLastSnapshots".into(), retention.to_json()?);
        }
        Ok(body)
    }

    // @lat: [[sandbox#Wire Protocol#Credentials]]
    /// The region to send: the request's, else (where the client's default
    /// applies) the client's. [`Region::Current`] is the function's region
    /// or nothing.
    fn region(&self, client: &SandboxClient, client_default: bool) -> Option<String> {
        let fallback = || client.inner.region.as_ref().filter(|_| client_default);
        self.region
            .as_ref()
            .or_else(fallback)?
            .resolve(client.context.env())
    }
}

/// The setters every builder with a `config` shares.
macro_rules! config_setters {
    () => {
        /// Exposes `port`, giving it a public URL
        /// ([`SandboxInfo::url`](crate::SandboxInfo::url)). May be repeated.
        pub fn port(mut self, port: u16) -> Self {
            self.config.ports.get_or_insert_default().push(port);
            self
        }

        /// Exposes exactly these ports.
        pub fn ports(mut self, ports: impl IntoIterator<Item = u16>) -> Self {
            self.config.ports = Some(ports.into_iter().collect());
            self
        }

        /// How long a session may run before it is stopped.
        pub fn execution_time_limit(mut self, limit: Duration) -> Self {
            self.config.execution_time_limit = Some(limit);
            self
        }

        /// The number of virtual CPUs.
        pub fn vcpus(mut self, vcpus: u32) -> Self {
            self.config.resources.get_or_insert_default().vcpus = Some(vcpus);
            self
        }

        /// Memory in MB.
        pub fn memory(mut self, memory: u64) -> Self {
            self.config.resources.get_or_insert_default().memory = Some(memory);
            self
        }

        /// Whether the sandbox persists beyond its current session.
        pub fn persistent(mut self, persistent: bool) -> Self {
            self.config.persistent = Some(persistent);
            self
        }

        /// Attaches the sandbox to a Secure Compute network.
        pub fn network_id(mut self, network_id: impl Into<String>) -> Self {
            self.config.network_id = Some(network_id.into());
            self
        }

        /// What the sandbox's sessions may reach on the network.
        pub fn network_policy(mut self, policy: impl Into<NetworkPolicy>) -> Self {
            self.config.network_policy = Some(policy.into());
            self
        }

        /// Sets an environment variable for the sandbox. May be repeated.
        pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
            self.config
                .env
                .get_or_insert_default()
                .insert(name.into(), value.into());
            self
        }

        /// Sets several environment variables.
        pub fn envs<K, V>(mut self, vars: impl IntoIterator<Item = (K, V)>) -> Self
        where
            K: Into<String>,
            V: Into<String>,
        {
            self.config
                .env
                .get_or_insert_default()
                .extend(vars.into_iter().map(|(k, v)| (k.into(), v.into())));
            self
        }

        /// Tags the sandbox, for [`ListRequest::tag`]. May be repeated.
        pub fn tag(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
            self.config
                .tags
                .get_or_insert_default()
                .insert(key.into(), value.into());
            self
        }

        /// Mounts a Drive at the absolute `path`: a Drive name, a
        /// [`Drive`](vercel_drives::Drive) or a [`DriveMount`]. May be
        /// repeated, for up to four Drives at paths that do not contain one
        /// another.
        pub fn mount(mut self, path: impl Into<String>, drive: impl Into<DriveMount>) -> Self {
            self.config
                .mounts
                .get_or_insert_default()
                .push((path.into(), drive.into()));
            self
        }

        /// The sandbox's region. Mounted Drives must be in it.
        pub fn region(mut self, region: impl Into<Region>) -> Self {
            self.config.region = Some(region.into());
            self
        }

        /// Regions to use if the sandbox cannot be placed in its region.
        pub fn failover_regions<S: Into<String>>(
            mut self,
            regions: impl IntoIterator<Item = S>,
        ) -> Self {
            self.config.failover_regions = Some(regions.into_iter().map(Into::into).collect());
            self
        }

        /// How long before a session's time limit the
        /// `sandbox.session.expiring` webhook fires.
        pub fn expiry_notification_lead_time(mut self, lead_time: Duration) -> Self {
            self.config.expiry_notification_lead_time = Some(lead_time);
            self
        }

        /// How long the sandbox's snapshots last unless one is given its
        /// own expiration: [`Duration::ZERO`] for ever, otherwise 1 to 3650
        /// days. Other values fail as [`Error::InvalidInput`].
        pub fn snapshot_expiration(mut self, expiration: Duration) -> Self {
            self.config.snapshot_expiration = Some(expiration);
            self
        }

        /// Keeps only the sandbox's latest snapshots.
        pub fn snapshot_retention(mut self, retention: SnapshotRetention) -> Self {
            self.config.snapshot_retention = Some(retention);
            self
        }
    };
}

/// What only a new (not forked) sandbox takes.
#[derive(Clone, Debug, Default)]
struct Spec {
    image: Option<String>,
    source: Option<Source>,
    npm_credentials: bool,
    ai_gateway_credentials: bool,
    config: Config,
}

impl Spec {
    fn body(
        &self,
        client: &SandboxClient,
        credentials: &ProjectCredentials,
        name: Option<&str>,
    ) -> Result<Map<String, Value>> {
        let region = self.config.region(client, true);
        let mut body = self.config.body(
            credentials.project_id(),
            region.as_deref(),
            Mounts::OmitEmpty,
        )?;
        if let Some(name) = name {
            body.insert("name".into(), name.into());
        }
        if let Some(image) = &self.image {
            body.insert("image".into(), image.as_str().into());
        }
        if let Some(source) = &self.source {
            body.insert("source".into(), source.to_json());
        }
        let managed = [
            ("npm", self.npm_credentials),
            ("aiGateway", self.ai_gateway_credentials),
        ];
        let managed: Map<String, Value> = managed
            .into_iter()
            .filter(|&(_, enabled)| enabled)
            .map(|(name, _)| (name.to_owned(), Value::Bool(true)))
            .collect();
        if !managed.is_empty() {
            body.insert("credentials".into(), managed.into());
        }
        Ok(body)
    }
}

/// The setters of builders that may create a sandbox from scratch.
macro_rules! spec_setters {
    () => {
        /// The Vercel Container Registry image to boot.
        pub fn image(mut self, image: impl Into<String>) -> Self {
            self.spec.image = Some(image.into());
            self
        }

        /// What the filesystem is initialized from: a
        /// [`GitSource`](crate::GitSource) or a [`Source`].
        pub fn source(mut self, source: impl Into<Source>) -> Self {
            self.spec.source = Some(source.into());
            self
        }

        /// Lets the sandbox install private npm packages with the team's
        /// Vercel-managed credentials, without a token inside the sandbox.
        pub fn npm_credentials(mut self) -> Self {
            self.spec.npm_credentials = true;
            self
        }

        /// Lets code in the sandbox call Vercel AI Gateway as the sandbox's
        /// project, with no API key inside the sandbox. The team must have
        /// AI Gateway enabled.
        pub fn ai_gateway_credentials(mut self) -> Self {
            self.spec.ai_gateway_credentials = true;
            self
        }
    };
}

/// `POST /v3/sandboxes`, then waits for the sandbox to run.
async fn create(
    client: SandboxClient,
    credentials: &ProjectCredentials,
    mut body: Map<String, Value>,
) -> Result<Sandbox> {
    body.insert("projectId".into(), credentials.project_id().into());
    let call = ApiCall::new(Method::POST, ["v3", "sandboxes"]).body(body);
    let response: SandboxResponse = client.call_as(credentials, call).await?;
    let info = response.into_info(credentials.project_id())?;
    let info = client.wait_until_running(info).await?;
    Ok(Sandbox::new(client, info))
}

/// Creates a sandbox. Created by [`SandboxClient::create`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct CreateRequest {
    client: SandboxClient,
    name: Option<String>,
    spec: Spec,
    config: Config,
}

impl CreateRequest {
    pub(crate) fn new(client: SandboxClient) -> Self {
        Self {
            client,
            name: None,
            spec: Spec::default(),
            config: Config::default(),
        }
    }

    /// The sandbox's name, unique in its project. Without it the API
    /// generates one.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    spec_setters!();
    config_setters!();

    /// Sends the request and waits until the sandbox is running. A sandbox
    /// that stops or fails first is [`Error::NotRunning`].
    pub async fn send(mut self) -> Result<Sandbox> {
        self.spec.config = self.config;
        let credentials = self.client.credentials().await?;
        let body = self
            .spec
            .body(&self.client, &credentials, self.name.as_deref())?;
        create(self.client, &credentials, body).await
    }
}

into_future!(CreateRequest => Sandbox);

/// Returns a sandbox, creating it if needed. Created by
/// [`SandboxClient::get_or_create`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct GetOrCreateRequest {
    client: SandboxClient,
    name: String,
    resume: bool,
    spec: Spec,
    config: Config,
}

impl GetOrCreateRequest {
    pub(crate) fn new(client: SandboxClient, name: String) -> Self {
        Self {
            client,
            name,
            resume: true,
            spec: Spec::default(),
            config: Config::default(),
        }
    }

    /// Whether an existing, stopped sandbox is resumed (the default) or
    /// returned as it is.
    pub fn resume(mut self, resume: bool) -> Self {
        self.resume = resume;
        self
    }

    spec_setters!();
    config_setters!();

    // @lat: [[sandbox#Wire Protocol#Errors And Lifecycle]]
    /// Sends the request. A sandbox whose snapshot is gone is deleted and
    /// created again.
    pub async fn send(mut self) -> Result<GetOrCreateSandbox> {
        self.spec.config = self.config;
        let client = self.client;
        let stale = match client.fetch_sandbox(&self.name, None, self.resume).await {
            Ok(info) => {
                return Ok(GetOrCreateSandbox::new(Sandbox::new(client, info), false));
            }
            Err(err) if err.is_not_found() => false,
            Err(err)
                if err.status() == Some(StatusCode::GONE)
                    && err.code() == Some("snapshot_not_found") =>
            {
                true
            }
            Err(err) => return Err(err),
        };
        let credentials = client.credentials().await?;
        let body = self.spec.body(&client, &credentials, Some(&self.name))?;
        if stale {
            let call =
                ApiCall::new(Method::DELETE, ["v2", "sandboxes", &self.name]).project_id(None);
            match client.call_as::<Value>(&credentials, call).await {
                Err(err) if !err.is_not_found() => return Err(err),
                _ => {}
            }
        }
        let sandbox = create(client, &credentials, body).await?;
        Ok(GetOrCreateSandbox::new(sandbox, true))
    }
}

into_future!(GetOrCreateRequest => GetOrCreateSandbox);

/// Forks a sandbox. Created by [`SandboxClient::fork`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct ForkRequest {
    client: SandboxClient,
    source: String,
    name: Option<String>,
    image: Option<String>,
    config: Config,
}

impl ForkRequest {
    pub(crate) fn new(client: SandboxClient, source: String) -> Self {
        Self {
            client,
            source,
            name: None,
            image: None,
            config: Config::default(),
        }
    }

    /// The fork's name. Without it the API generates one.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Boots the fork from this image instead of the source's.
    pub fn image(mut self, image: impl Into<String>) -> Self {
        self.image = Some(image.into());
        self
    }

    config_setters!();

    /// Sends the request and waits until the fork is running.
    pub async fn send(self) -> Result<Sandbox> {
        check_name(&self.source, "source sandbox name")?;
        let client = self.client;
        let credentials = client.credentials().await?;
        let region = self.config.region(&client, true);
        let mut body =
            self.config
                .body(credentials.project_id(), region.as_deref(), Mounts::Always)?;
        if let Some(name) = self.name {
            body.insert("name".into(), name.into());
        }
        if let Some(image) = self.image {
            body.insert("image".into(), image.into());
        }
        let call = ApiCall::new(Method::POST, ["v2", "sandboxes", &self.source, "fork"])
            .project_id(None)
            .body(body);
        let response: SandboxResponse = client.call_as(&credentials, call).await?;
        let info = response.into_info(credentials.project_id())?;
        let info = client.wait_until_running(info).await?;
        Ok(Sandbox::new(client, info))
    }
}

into_future!(ForkRequest => Sandbox);

/// Looks a sandbox up by name. Created by [`SandboxClient::get`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct GetRequest {
    client: SandboxClient,
    name: String,
}

impl GetRequest {
    pub(crate) fn new(client: SandboxClient, name: String) -> Self {
        Self { client, name }
    }

    /// Sends the request.
    pub async fn send(self) -> Result<Sandbox> {
        let info = self.client.fetch_sandbox(&self.name, None, false).await?;
        Ok(Sandbox::new(self.client, info))
    }
}

into_future!(GetRequest => Sandbox);

/// Looks a sandbox up by name and resumes it. Created by
/// [`SandboxClient::resume`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct ResumeRequest {
    client: SandboxClient,
    name: String,
}

impl ResumeRequest {
    pub(crate) fn new(client: SandboxClient, name: String) -> Self {
        Self { client, name }
    }

    /// Sends the request; the returned sandbox has a current session.
    pub async fn send(self) -> Result<Sandbox> {
        let info = self.client.fetch_sandbox(&self.name, None, true).await?;
        if info.session.is_none() {
            return Err(Error::unexpected("the resumed sandbox has no `session`"));
        }
        Ok(Sandbox::new(self.client, info))
    }
}

into_future!(ResumeRequest => Sandbox);

/// Looks a session up by id. Created by [`SandboxClient::session`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct GetSessionRequest {
    client: SandboxClient,
    id: String,
}

impl GetSessionRequest {
    pub(crate) fn new(client: SandboxClient, id: String) -> Self {
        Self { client, id }
    }

    /// Sends the request.
    pub async fn send(self) -> Result<Session> {
        let info = fetch_session(&self.client, &self.id).await?;
        Ok(Session::new(self.client, info))
    }
}

into_future!(GetSessionRequest => Session);

fn page_size(limit: u32) -> Result<String> {
    if !(1..=SandboxClient::MAX_PAGE_SIZE).contains(&limit) {
        return Err(Error::invalid_input(format!(
            "list limit must be between 1 and {}",
            SandboxClient::MAX_PAGE_SIZE
        )));
    }
    Ok(limit.to_string())
}

/// Lists the project's sandboxes. Created by [`SandboxClient::list`].
///
/// [`send`](Self::send) fetches one page; [`pages`](Self::pages) follows the
/// cursor through every page.
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send`, `pages` or `.await` them"]
pub struct ListRequest {
    client: SandboxClient,
    sort: Option<(SortBy, SortOrder)>,
    name_prefix: Option<String>,
    tag: Option<(String, String)>,
    limit: Option<u32>,
    cursor: Option<String>,
}

impl ListRequest {
    pub(crate) fn new(client: SandboxClient) -> Self {
        Self {
            client,
            sort: None,
            name_prefix: None,
            tag: None,
            limit: None,
            cursor: None,
        }
    }

    /// Orders sandboxes by `by`, in `order`. Without it the API's order
    /// applies.
    pub fn sort(mut self, by: SortBy, order: SortOrder) -> Self {
        self.sort = Some((by, order));
        self
    }

    /// Only lists sandboxes whose name starts with `prefix`. Prefixes need
    /// [`SortBy::Name`], which is used (descending) unless set with
    /// [`sort`](Self::sort); sending one with another order fails as
    /// [`Error::InvalidInput`].
    pub fn name_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.name_prefix = Some(prefix.into());
        self
    }

    /// Only lists sandboxes tagged `key` with `value`. Tags can be listed
    /// by [`SortBy::CreatedAt`] (used, descending, unless set) or
    /// [`SortBy::Name`]; another order fails as [`Error::InvalidInput`].
    pub fn tag(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.tag = Some((key.into(), value.into()));
        self
    }

    /// Maximum sandboxes per page, 1 to [`SandboxClient::MAX_PAGE_SIZE`].
    pub fn limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Continues from a previous page's [`ListPage::cursor`].
    pub fn cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    /// Fetches one page.
    pub async fn send(self) -> Result<ListPage> {
        let call = self.call()?;
        let client = self.client;
        let credentials = client.credentials().await?;
        let mut response: SandboxesResponse = client.call_as(&credentials, call).await?;
        let cursor = response.cursor();
        let sandboxes = response
            .sandboxes
            .into_iter()
            .map(|wire| {
                let info = sandbox_info(wire, credentials.project_id())?;
                Ok(Sandbox::new(client.clone(), info))
            })
            .collect::<Result<_>>()?;
        Ok(ListPage::new(sandboxes, cursor))
    }

    fn call(&self) -> Result<ApiCall> {
        let mut call = ApiCall::new(Method::GET, ["v2", "sandboxes"]).list_project(None);
        if let Some(limit) = self.limit {
            call = call.query("limit", page_size(limit)?);
        }
        if let Some(cursor) = &self.cursor {
            call = call.query("cursor", cursor);
        }
        let sort = match (&self.name_prefix, &self.tag, self.sort) {
            (Some(_), _, None) => Some((SortBy::Name, SortOrder::Desc)),
            (Some(_), _, Some((by, _))) if by != SortBy::Name => {
                return Err(Error::invalid_input(
                    "a name prefix can only be listed sorted by name",
                ));
            }
            (None, Some(_), None) => Some((SortBy::CreatedAt, SortOrder::Desc)),
            (_, Some(_), Some((by, _))) if !matches!(by, SortBy::Name | SortBy::CreatedAt) => {
                return Err(Error::invalid_input(
                    "a tag can only be listed sorted by name or creation time",
                ));
            }
            (_, _, sort) => sort,
        };
        if let Some((by, order)) = sort {
            call = call
                .query("sortBy", by.as_str())
                .query("sortOrder", order.as_str());
        }
        if let Some(prefix) = &self.name_prefix {
            call = call.query("namePrefix", prefix);
        }
        if let Some((key, value)) = &self.tag {
            call = call.query("tags", format!("{key}:{value}"));
        }
        Ok(call)
    }

    /// Every page, starting at [`cursor`](Self::cursor) (or the beginning),
    /// fetched lazily one request at a time. Ends after the last page, an
    /// empty page, or the first error.
    pub fn pages(self) -> ListPages {
        ListPages::new(self)
    }

    /// Every sandbox across pages, starting at [`cursor`](Self::cursor) (or
    /// the beginning), fetched lazily one page at a time. A failed page is
    /// an `Err` item and ends the stream.
    ///
    /// ```no_run
    /// # async fn run(sandboxes: vercel_sandbox::SandboxClient) -> vercel_sandbox::Result<()> {
    /// let mut all = sandboxes.list().tag("env", "preview").sandboxes();
    /// while let Some(sandbox) = all.next_item().await {
    ///     println!("{}", sandbox?.name());
    /// }
    /// # Ok(()) }
    /// ```
    pub fn sandboxes(self) -> ListSandboxes {
        ListSandboxes::new(self.pages())
    }
}

into_future!(ListRequest => ListPage);

/// Lists sessions. Created by [`SandboxClient::sessions`] and
/// [`Sandbox::sessions`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send`, `pages` or `.await` them"]
pub struct ListSessionsRequest {
    client: SandboxClient,
    project: Option<String>,
    sandbox: Option<String>,
    order: Option<SortOrder>,
    limit: Option<u32>,
    cursor: Option<String>,
}

impl ListSessionsRequest {
    pub(crate) fn new(client: SandboxClient) -> Self {
        Self {
            client,
            project: None,
            sandbox: None,
            order: None,
            limit: None,
            cursor: None,
        }
    }

    pub(crate) fn project(mut self, project: impl Into<String>) -> Self {
        self.project = Some(project.into());
        self
    }

    /// Only lists the sessions of the sandbox named `name`.
    pub fn sandbox(mut self, name: impl Into<String>) -> Self {
        self.sandbox = Some(name.into());
        self
    }

    /// Lists sessions in `order`. Without it the API's order applies.
    pub fn order(mut self, order: SortOrder) -> Self {
        self.order = Some(order);
        self
    }

    /// Maximum sessions per page, 1 to [`SandboxClient::MAX_PAGE_SIZE`].
    pub fn limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Continues from a previous page's [`SessionPage::cursor`].
    pub fn cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    /// Fetches one page.
    pub async fn send(self) -> Result<SessionPage> {
        let mut call =
            ApiCall::new(Method::GET, ["v2", "sandboxes", "sessions"]).list_project(self.project);
        if let Some(name) = self.sandbox {
            call = call.query("name", name);
        }
        if let Some(limit) = self.limit {
            call = call.query("limit", page_size(limit)?);
        }
        if let Some(cursor) = self.cursor {
            call = call.query("cursor", cursor);
        }
        if let Some(order) = self.order {
            call = call.query("sortOrder", order.as_str());
        }
        let client = self.client;
        let mut response: SessionsResponse = client.call(call).await?;
        let cursor = response.cursor();
        let sessions = response
            .sessions
            .into_iter()
            .map(|wire| Session::new(client.clone(), wire.into()))
            .collect();
        Ok(SessionPage::new(sessions, cursor))
    }

    /// Every page, starting at [`cursor`](Self::cursor) (or the beginning),
    /// fetched lazily one request at a time.
    pub fn pages(self) -> SessionPages {
        SessionPages::new(self)
    }

    /// Every session across pages, fetched lazily one page at a time. A
    /// failed page is an `Err` item and ends the stream.
    pub fn sessions(self) -> ListSessions {
        ListSessions::new(self.pages())
    }
}

into_future!(ListSessionsRequest => SessionPage);

/// Changes a sandbox's configuration. Created by [`Sandbox::update`].
///
/// Only what is set is changed, and the change applies to the sandbox's
/// next session, with two exceptions: a longer
/// [`execution_time_limit`](Self::execution_time_limit) also extends a
/// session that is running, and a
/// [`network_policy`](Self::network_policy) is also applied to the current
/// session unless it is stopping, stopped, failed or aborted. These live
/// changes are made first: if one fails, nothing is saved, unless it is the
/// extension and it failed only because the session is ending. The saved
/// change is a separate request, so if it fails the running session keeps
/// its live changes. After saving, the policy is also applied to the
/// sandbox's current session if that session is still running and did not
/// get it before the save, for example because it was started concurrently.
/// If that fails, the error is returned even though the change was saved. A
/// stopped sandbox is not resumed.
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct UpdateRequest {
    sandbox: Sandbox,
    clear_network_id: bool,
    clear_snapshot_retention: bool,
    current_snapshot_id: Option<String>,
    config: Config,
}

impl UpdateRequest {
    pub(crate) fn new(sandbox: Sandbox) -> Self {
        Self {
            sandbox,
            clear_network_id: false,
            clear_snapshot_retention: false,
            current_snapshot_id: None,
            config: Config::default(),
        }
    }

    config_setters!();

    /// Detaches the sandbox from its Secure Compute network. A later
    /// [`network_id`](Self::network_id) attaches it to that one instead.
    pub fn clear_network_id(mut self) -> Self {
        self.config.network_id = None;
        self.clear_network_id = true;
        self
    }

    /// Removes every Drive mount. [`mount`](Self::mount) after this sets
    /// the complete new set of mounts.
    pub fn clear_mounts(mut self) -> Self {
        self.config.mounts = Some(Vec::new());
        self
    }

    /// Keeps every snapshot again, removing the
    /// [`snapshot_retention`](Self::snapshot_retention). A later
    /// `snapshot_retention` sets that one instead.
    pub fn clear_snapshot_retention(mut self) -> Self {
        self.config.snapshot_retention = None;
        self.clear_snapshot_retention = true;
        self
    }

    /// The snapshot the sandbox's next session starts from: one of the
    /// project's snapshots that is [`Created`](crate::snapshots::SnapshotStatus::Created).
    pub fn current_snapshot_id(mut self, snapshot_id: impl Into<String>) -> Self {
        self.current_snapshot_id = Some(snapshot_id.into());
        self
    }

    // @lat: [[sandbox#Wire Protocol#Sandbox Bodies]]
    /// Sends the request; returns the updated sandbox, which the handle
    /// also records.
    pub async fn send(self) -> Result<SandboxInfo> {
        let sandbox = self.sandbox;
        check_name(sandbox.name(), "sandbox name")?;
        let client = sandbox.client().clone();
        // The client's default region is for new sandboxes only.
        let region = self.config.region(&client, false);
        let mut body = self
            .config
            .body(sandbox.project_id(), region.as_deref(), Mounts::IfSet)?;
        if self.clear_network_id && self.config.network_id.is_none() {
            body.insert("networkId".into(), Value::Null);
        }
        if self.clear_snapshot_retention && self.config.snapshot_retention.is_none() {
            body.insert("keepLastSnapshots".into(), Value::Null);
        }
        if let Some(id) = self.current_snapshot_id {
            body.insert("currentSnapshotId".into(), id.into());
        }

        let running = sandbox
            .info()
            .session
            .filter(|session| session.status == Some(Status::Running));
        if let (Some(session), Some(limit)) = (running, self.config.execution_time_limit) {
            let extra = session
                .execution_time_limit
                .and_then(|current| limit.checked_sub(current))
                .filter(|extra| !extra.is_zero());
            if let Some(extra) = extra {
                match extend_session(&client, &session.id, extra).await {
                    Ok(session) => sandbox.apply_session(&session),
                    Err(err) if session_is_going_away(&err) => {}
                    Err(err) => return Err(err),
                }
            }
        }

        // @lat: [[sandbox#Rust Design#Lifecycle]]
        let policy = match body.get("networkPolicy") {
            Some(Value::Object(policy)) => Some(policy.clone()),
            _ => None,
        };
        let mut posted = None;
        let info = sandbox.info();
        // Handles from `list()` have no session attached, so this falls back
        // to the sandbox's status.
        if let Some(policy) = &policy
            && !is_ending(info.effective_status())
        {
            let session =
                update_session_policy(&client, &info.current_session_id, policy.clone()).await?;
            sandbox.apply_session(&session);
            posted = Some(info.current_session_id);
        }

        let call = ApiCall::new(Method::PATCH, ["v2", "sandboxes", sandbox.name()])
            .project_id(Some(sandbox.project_id().into()))
            .body(body);
        let response: SandboxResponse = client.call(call).await?;
        let info = response.into_update_of(&sandbox.info())?;
        let current = info.current_session_id.clone();
        let status = info.status;
        sandbox.set_info(info);

        // The PATCH only affects future sessions. If the current session is
        // one we didn't post to above (our cached status said it had
        // stopped, or a concurrent resume started it), it may be running
        // with the old policy, so post to it now. If it has stopped by then,
        // that's fine: any session started after the PATCH uses the new
        // policy.
        if let Some(policy) = policy
            && posted.as_ref() != Some(&current)
            && !is_ending(status)
        {
            match update_session_policy(&client, &current, policy).await {
                Ok(session) => sandbox.apply_session(&session),
                Err(err) if session_is_going_away(&err) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(sandbox.info())
    }
}

fn is_ending(status: Option<Status>) -> bool {
    matches!(
        status,
        Some(Status::Stopping | Status::Stopped | Status::Failed | Status::Aborted)
    )
}

into_future!(UpdateRequest => SandboxInfo);

/// Whether a live change failed because its session has stopped or is
/// stopping: any `410`, or `422 sandbox_stopping`, as in vercel-py.
fn session_is_going_away(err: &Error) -> bool {
    match err.status() {
        Some(StatusCode::GONE) => true,
        Some(StatusCode::UNPROCESSABLE_ENTITY) => err.code() == Some("sandbox_stopping"),
        _ => false,
    }
}

/// Deletes a sandbox. Created by [`Sandbox::delete`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct DeleteRequest {
    sandbox: Sandbox,
    delete_orphan_snapshots: bool,
}

impl DeleteRequest {
    pub(crate) fn new(sandbox: Sandbox) -> Self {
        Self {
            sandbox,
            delete_orphan_snapshots: false,
        }
    }

    /// Also deletes the sandbox's snapshots that no other sandbox uses.
    /// By default they are kept until they expire.
    pub fn delete_orphan_snapshots(mut self, delete: bool) -> Self {
        self.delete_orphan_snapshots = delete;
        self
    }

    /// Sends the request; returns the deleted sandbox, which the handle
    /// also records.
    pub async fn send(self) -> Result<SandboxInfo> {
        let sandbox = self.sandbox;
        check_name(sandbox.name(), "sandbox name")?;
        let mut call = ApiCall::new(Method::DELETE, ["v2", "sandboxes", sandbox.name()])
            .project_id(Some(sandbox.project_id().into()));
        if self.delete_orphan_snapshots {
            call = call.query("deleteOrphanSnapshots", "true");
        }
        let response: SandboxResponse = sandbox.client().call(call).await?;
        let info = response.into_info(sandbox.project_id())?;
        sandbox.set_info(info.clone());
        Ok(info)
    }
}

into_future!(DeleteRequest => SandboxInfo);

#[derive(Clone, Debug)]
enum SnapshotTarget {
    Sandbox(Sandbox),
    Session(Session),
}

/// Snapshots a session's filesystem, which stops the session. Created by
/// [`Sandbox::snapshot`] and [`Session::snapshot`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct SnapshotRequest {
    target: SnapshotTarget,
    expiration: Option<Duration>,
}

impl SnapshotRequest {
    pub(crate) fn of_sandbox(sandbox: Sandbox) -> Self {
        Self {
            target: SnapshotTarget::Sandbox(sandbox),
            expiration: None,
        }
    }

    pub(crate) fn of_session(session: Session) -> Self {
        Self {
            target: SnapshotTarget::Session(session),
            expiration: None,
        }
    }

    /// How long the snapshot lasts: [`Duration::ZERO`] for ever, otherwise
    /// 1 to 3650 days; other values fail as [`Error::InvalidInput`]. Without
    /// it the sandbox's
    /// [`snapshot_expiration`](crate::SandboxInfo::snapshot_expiration)
    /// applies.
    pub fn expiration(mut self, expiration: Duration) -> Self {
        self.expiration = Some(expiration);
        self
    }

    // @lat: [[sandbox#Rust Design#Snapshots]]
    /// Sends the request; returns the new snapshot once it is recorded.
    /// The session has then stopped, and the handle records that; a
    /// sandbox's next session starts from the snapshot.
    pub async fn send(self) -> Result<SnapshotInfo> {
        let expiration = self.expiration;
        if let Some(expiration) = expiration {
            check_snapshot_expiration(expiration, "a snapshot expiration")?;
        }
        match self.target {
            SnapshotTarget::Sandbox(sandbox) => {
                let client = sandbox.client().clone();
                let (snapshot, session) = sandbox
                    .with_session(move |id| {
                        let client = client.clone();
                        async move { take_snapshot(&client, &id, expiration).await }
                    })
                    .await?;
                sandbox.apply_snapshot(&snapshot, session);
                Ok(snapshot)
            }
            SnapshotTarget::Session(session) => {
                let (snapshot, info) =
                    take_snapshot(session.client(), session.id(), expiration).await?;
                session.updated(info);
                Ok(snapshot)
            }
        }
    }
}

into_future!(SnapshotRequest => SnapshotInfo);

fn snapshot_call(method: Method, id: &str) -> Result<ApiCall> {
    check_name(id, "snapshot id")?;
    Ok(ApiCall::new(method, ["v2", "sandboxes", "snapshots", id]))
}

/// Looks a snapshot up by id. Created by [`SandboxClient::snapshot`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct GetSnapshotRequest {
    client: SandboxClient,
    id: String,
}

impl GetSnapshotRequest {
    pub(crate) fn new(client: SandboxClient, id: String) -> Self {
        Self { client, id }
    }

    /// Sends the request.
    pub async fn send(self) -> Result<SnapshotInfo> {
        let call = snapshot_call(Method::GET, &self.id)?;
        let response: SnapshotResponse = self.client.call(call).await?;
        response.into_snapshot(&self.id)
    }
}

into_future!(GetSnapshotRequest => SnapshotInfo);

/// Deletes a snapshot. Created by [`SandboxClient::delete_snapshot`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct DeleteSnapshotRequest {
    client: SandboxClient,
    id: String,
}

impl DeleteSnapshotRequest {
    pub(crate) fn new(client: SandboxClient, id: String) -> Self {
        Self { client, id }
    }

    /// Sends the request; returns the deleted snapshot. Only retried when it
    /// was surely not sent, as deleting a deleted snapshot is a `400`.
    pub async fn send(self) -> Result<SnapshotInfo> {
        let call = snapshot_call(Method::DELETE, &self.id)?.retries(Retries::Unsent);
        let response: SnapshotResponse = self.client.call(call).await?;
        response.into_snapshot(&self.id)
    }
}

into_future!(DeleteSnapshotRequest => SnapshotInfo);

/// Lists snapshots. Created by [`SandboxClient::snapshots`] and
/// [`Sandbox::snapshots`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send`, `pages` or `.await` them"]
pub struct ListSnapshotsRequest {
    client: SandboxClient,
    project: Option<String>,
    sandbox: Option<String>,
    order: Option<SortOrder>,
    limit: Option<u32>,
    cursor: Option<String>,
}

impl ListSnapshotsRequest {
    pub(crate) fn new(client: SandboxClient) -> Self {
        Self {
            client,
            project: None,
            sandbox: None,
            order: None,
            limit: None,
            cursor: None,
        }
    }

    pub(crate) fn project(mut self, project: impl Into<String>) -> Self {
        self.project = Some(project.into());
        self
    }

    /// Only lists the snapshots of the sandbox named `name`.
    pub fn sandbox(mut self, name: impl Into<String>) -> Self {
        self.sandbox = Some(name.into());
        self
    }

    /// Lists snapshots by creation time in `order`. Without it the API's
    /// order (newest first) applies.
    pub fn order(mut self, order: SortOrder) -> Self {
        self.order = Some(order);
        self
    }

    /// Maximum snapshots per page, 1 to [`SandboxClient::MAX_PAGE_SIZE`].
    pub fn limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Continues from a previous page's [`SnapshotPage::cursor`].
    pub fn cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    /// Fetches one page.
    pub async fn send(self) -> Result<SnapshotPage> {
        let mut call =
            ApiCall::new(Method::GET, ["v2", "sandboxes", "snapshots"]).list_project(self.project);
        if let Some(name) = self.sandbox {
            call = call.query("name", name);
        }
        if let Some(limit) = self.limit {
            call = call.query("limit", page_size(limit)?);
        }
        if let Some(cursor) = self.cursor {
            call = call.query("cursor", cursor);
        }
        if let Some(order) = self.order {
            call = call.query("sortOrder", order.as_str());
        }
        let mut response: SnapshotsResponse = self.client.call(call).await?;
        let cursor = response.cursor();
        let snapshots = response.snapshots.into_iter().map(Into::into).collect();
        Ok(SnapshotPage::new(snapshots, cursor))
    }

    /// Every page, starting at [`cursor`](Self::cursor) (or the beginning),
    /// fetched lazily one request at a time.
    pub fn pages(self) -> SnapshotPages {
        SnapshotPages::new(self)
    }

    /// Every snapshot across pages, fetched lazily one page at a time. A
    /// failed page is an `Err` item and ends the stream.
    pub fn snapshots(self) -> ListSnapshots {
        ListSnapshots::new(self.pages())
    }
}

into_future!(ListSnapshotsRequest => SnapshotPage);
