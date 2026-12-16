//! The [`Sandbox`] and [`Session`] handles.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use http::Method;
use serde_json::{Map, Value};

use crate::ops::{
    DeleteRequest, ListSessionsRequest, ListSnapshotsRequest, SnapshotRequest, UpdateRequest,
};
use crate::request::{ApiCall, Retries, check_name};
use crate::snapshots::{SnapshotInfo, SnapshotResponse};
use crate::types::{SandboxResponse, SessionResponse, WireSandbox, to_millis};
use crate::{
    Error, NetworkPolicy, Result, SandboxClient, SandboxInfo, SessionInfo, Status, network_policy,
};

/// How often a booting sandbox is polled, as in vercel-py.
const BOOT_POLL_INTERVAL: Duration = Duration::from_millis(500);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A handle to a named sandbox.
///
/// Cheap to clone; clones share what is known about the sandbox
/// ([`info`](Self::info)), which every operation on any of them updates.
///
/// A sandbox persists across sessions. Operations that need a running
/// session use the current one; if it has stopped, they resume the sandbox
/// and try once more, and concurrent callers resume it only once. Use
/// [`session`](Self::session) for a handle that stays with one session.
///
/// Nothing stops or deletes a sandbox when its handles are dropped: call
/// [`stop`](Self::stop) and [`delete`](Self::delete).
#[derive(Clone)]
pub struct Sandbox {
    client: SandboxClient,
    shared: Arc<SharedState>,
}

struct SharedState {
    name: String,
    project_id: String,
    info: Mutex<SandboxInfo>,
    /// Held for the length of a resume, so there is one at a time.
    resuming: tokio::sync::Mutex<()>,
}

impl fmt::Debug for Sandbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sandbox")
            .field("name", &self.shared.name)
            .field("project_id", &self.shared.project_id)
            .finish_non_exhaustive()
    }
}

impl Sandbox {
    pub(crate) fn new(client: SandboxClient, info: SandboxInfo) -> Self {
        Self {
            client,
            shared: Arc::new(SharedState {
                name: info.name.clone(),
                project_id: info.project_id.clone(),
                info: Mutex::new(info),
                resuming: tokio::sync::Mutex::new(()),
            }),
        }
    }

    pub(crate) fn client(&self) -> &SandboxClient {
        &self.client
    }

    /// The sandbox's name.
    pub fn name(&self) -> &str {
        &self.shared.name
    }

    /// The project that owns the sandbox.
    pub fn project_id(&self) -> &str {
        &self.shared.project_id
    }

    /// What is known about the sandbox, as of the last operation on this
    /// handle or a clone of it. Sends nothing; see [`refresh`](Self::refresh).
    pub fn info(&self) -> SandboxInfo {
        lock(&self.shared.info).clone()
    }

    pub(crate) fn set_info(&self, info: SandboxInfo) {
        *lock(&self.shared.info) = info;
    }

    /// The current session as last seen, running or not, without resuming
    /// the sandbox. `None` if no response has carried it yet.
    ///
    /// The returned handle is on its own: operations on it, such as
    /// [`Session::stop`], do not update this sandbox handle, which finds out
    /// on its next operation or [`refresh`](Self::refresh).
    pub fn current_session(&self) -> Option<Session> {
        let session = lock(&self.shared.info).session.clone()?;
        Some(Session::new(self.client.clone(), session))
    }

    /// Fetches the sandbox again, without resuming it.
    pub fn refresh(&self) -> impl Future<Output = Result<SandboxInfo>> + Send + 'static + use<> {
        let this = self.clone();
        async move {
            let info = this
                .client
                .fetch_sandbox(this.name(), Some(this.project_id()), false)
                .await?;
            this.set_info(info.clone());
            Ok(info)
        }
    }

    /// A running session of the sandbox: the current one, or a new one if
    /// it has stopped. The returned handle stays with that session and
    /// never resumes.
    pub fn session(&self) -> impl Future<Output = Result<Session>> + Send + 'static + use<> {
        let this = self.clone();
        async move {
            match this.resume(None).await {
                Err(err)
                    if matches!(
                        err.code(),
                        Some("sandbox_stopping" | "sandbox_snapshotting")
                    ) =>
                {
                    this.resume(None).await?;
                }
                result => result?,
            }
            this.current_session()
                .ok_or_else(|| Error::unexpected("the resumed sandbox has no `session`"))
        }
    }

    /// Stops the current session. The sandbox stays, and can be resumed.
    pub fn stop(&self) -> impl Future<Output = Result<SandboxInfo>> + Send + 'static + use<> {
        let this = self.clone();
        async move {
            let id = lock(&this.shared.info).current_session_id.clone();
            let (session, sandbox) = stop_session(&this.client, &id).await?;
            let mut info = lock(&this.shared.info);
            if info.current_session_id != id {
                return Ok(info.clone());
            }
            if let Some(sandbox) = sandbox {
                let updated = sandbox.into_update_of(&info)?;
                if updated.current_session_id == id {
                    *info = updated;
                }
            }
            info.attach(session);
            Ok(info.clone())
        }
    }

    /// Lets the current session run for `by` longer than its execution time
    /// limit, resuming the sandbox if it has stopped.
    pub fn extend_execution_time_limit(
        &self,
        by: Duration,
    ) -> impl Future<Output = Result<SessionInfo>> + Send + 'static + use<> {
        let this = self.clone();
        async move {
            let client = this.client.clone();
            let session = this
                .with_session(move |id| {
                    let client = client.clone();
                    async move { extend_session(&client, &id, by).await }
                })
                .await?;
            this.apply_session(&session);
            Ok(session)
        }
    }

    /// Changes the sandbox's configuration, for its next session.
    pub fn update(&self) -> UpdateRequest {
        UpdateRequest::new(self.clone())
    }

    /// Deletes the sandbox for good.
    pub fn delete(&self) -> DeleteRequest {
        DeleteRequest::new(self.clone())
    }

    /// Lists the sandbox's sessions, past and present.
    pub fn sessions(&self) -> ListSessionsRequest {
        ListSessionsRequest::new(self.client.clone())
            .sandbox(self.name())
            .project(self.project_id())
    }

    /// Snapshots the current session's filesystem, resuming the sandbox if
    /// it has stopped. Taking the snapshot stops the session, and the
    /// sandbox's next session starts from the snapshot.
    pub fn snapshot(&self) -> SnapshotRequest {
        SnapshotRequest::of_sandbox(self.clone())
    }

    /// Lists the sandbox's snapshots.
    pub fn snapshots(&self) -> ListSnapshotsRequest {
        ListSnapshotsRequest::new(self.client.clone())
            .sandbox(self.name())
            .project(self.project_id())
    }

    /// Records `session` if it is still the current one.
    pub(crate) fn apply_session(&self, session: &SessionInfo) {
        let mut info = lock(&self.shared.info);
        if info.current_session_id == session.id {
            info.attach(session.clone());
        }
    }

    /// Records a snapshot of `session` if that is still the current
    /// session: the session as the snapshot left it, and the snapshot as
    /// the one the sandbox now resumes from.
    pub(crate) fn apply_snapshot(&self, snapshot: &SnapshotInfo, session: SessionInfo) {
        let mut info = lock(&self.shared.info);
        if info.current_session_id == session.id {
            info.attach(session);
            info.current_snapshot_id = Some(snapshot.id.clone());
        }
    }

    // @lat: [[sandbox#Wire Protocol#Errors And Lifecycle]]
    /// Runs `op` on the current session; if that session is gone, resumes
    /// the sandbox and runs it once more on the new one. A session already
    /// known to have ended is not tried: the sandbox is resumed first.
    pub(crate) async fn with_session<T, F, Fut>(&self, op: F) -> Result<T>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let known_stopped = matches!(
            lock(&self.shared.info).effective_status(),
            Some(Status::Stopped | Status::Failed | Status::Aborted)
        );
        if known_stopped {
            self.resume(Some(self.current_session_id())).await?;
        }
        let id = self.current_session_id();
        match op(id.clone()).await {
            Err(err) if err.is_session_gone() => {
                self.resume(Some(id)).await?;
                op(self.current_session_id()).await
            }
            result => result,
        }
    }

    fn current_session_id(&self) -> String {
        lock(&self.shared.info).current_session_id.clone()
    }

    /// Resumes the sandbox. A caller whose operation found the session
    /// `gone` passes it, and sends nothing if the current session is by now
    /// another: a caller ahead of it has resumed.
    ///
    /// One caller resumes at a time; the others wait their turn. A caller
    /// cancelled mid-resume gives up its turn and its request, and the next
    /// one starts afresh.
    fn resume(
        &self,
        gone: Option<String>,
    ) -> impl Future<Output = Result<()>> + Send + 'static + use<> {
        let this = self.clone();
        async move {
            let _turn = this.shared.resuming.lock().await;
            if gone.is_some_and(|gone| gone != this.current_session_id()) {
                return Ok(());
            }
            let info = this
                .client
                .fetch_sandbox(this.name(), Some(this.project_id()), true)
                .await?;
            if info.session.is_none() {
                return Err(Error::unexpected("the resumed sandbox has no `session`"));
            }
            this.set_info(info);
            Ok(())
        }
    }
}

impl SandboxClient {
    /// `GET /v2/sandboxes/{name}`, in `project` or the credentials' own.
    pub(crate) async fn fetch_sandbox(
        &self,
        name: &str,
        project: Option<&str>,
        resume: bool,
    ) -> Result<SandboxInfo> {
        check_name(name, "sandbox name")?;
        let credentials = self.credentials().await?;
        let project = project.unwrap_or(credentials.project_id());
        let call = ApiCall::new(Method::GET, ["v2", "sandboxes", name])
            .project_id(Some(project.into()))
            .query("resume", if resume { "true" } else { "false" });
        let response: SandboxResponse = self.call_as(&credentials, call).await?;
        response.into_info(project)
    }

    /// Polls a new sandbox until it is running, as vercel-py does.
    pub(crate) async fn wait_until_running(&self, mut info: SandboxInfo) -> Result<SandboxInfo> {
        loop {
            match info.effective_status() {
                Some(Status::Running) => return Ok(info),
                Some(status @ (Status::Stopped | Status::Failed | Status::Aborted)) => {
                    return Err(Error::NotRunning {
                        name: info.name,
                        status,
                    });
                }
                Some(Status::Pending | Status::Stopping | Status::Snapshotting) => {}
                Some(Status::Unknown) | None => {
                    return Err(Error::unexpected(format!(
                        "sandbox {:?} reports no status the SDK knows",
                        info.name
                    )));
                }
            }
            tokio::time::sleep(BOOT_POLL_INTERVAL).await;
            info = self
                .fetch_sandbox(&info.name, Some(&info.project_id), false)
                .await?;
        }
    }
}

fn session_call(method: Method, id: &str, action: Option<&str>) -> Result<ApiCall> {
    check_name(id, "session id")?;
    let segments = ["v2", "sandboxes", "sessions", id]
        .into_iter()
        .chain(action);
    Ok(ApiCall::new(method, segments))
}

pub(crate) async fn fetch_session(client: &SandboxClient, id: &str) -> Result<SessionInfo> {
    let response: SessionResponse = client.call(session_call(Method::GET, id, None)?).await?;
    Ok(response.into_session(id)?.0)
}

async fn stop_session(
    client: &SandboxClient,
    id: &str,
) -> Result<(SessionInfo, Option<WireSandbox>)> {
    let call = session_call(Method::POST, id, Some("stop"))?.body(Map::new());
    let response: SessionResponse = client.call(call).await?;
    response.into_session(id)
}

pub(crate) async fn extend_session(
    client: &SandboxClient,
    id: &str,
    by: Duration,
) -> Result<SessionInfo> {
    let body = Map::from_iter([("duration".to_owned(), Value::from(to_millis(by)))]);
    let call = session_call(Method::POST, id, Some("extend-timeout"))?.body(body);
    let response: SessionResponse = client.call(call).await?;
    Ok(response.into_session(id)?.0)
}

pub(crate) async fn update_session_policy(
    client: &SandboxClient,
    id: &str,
    policy: Map<String, Value>,
) -> Result<SessionInfo> {
    let call = session_call(Method::POST, id, Some("network-policy"))?.body(policy);
    let response: SessionResponse = client.call(call).await?;
    Ok(response.into_session(id)?.0)
}

/// `POST …/{id}/snapshot`, with no body unless an expiration is given, as
/// in vercel-py. Only retried when it was surely not sent: a repeat would
/// find the session stopped, and a sandbox would resume and snapshot again.
pub(crate) async fn take_snapshot(
    client: &SandboxClient,
    id: &str,
    expiration: Option<Duration>,
) -> Result<(SnapshotInfo, SessionInfo)> {
    let mut call = session_call(Method::POST, id, Some("snapshot"))?.retries(Retries::Unsent);
    if let Some(expiration) = expiration {
        call = call.body(Map::from_iter([(
            "expiration".to_owned(),
            Value::from(to_millis(expiration)),
        )]));
    }
    let response: SnapshotResponse = client.call(call).await?;
    response.into_taken(id)
}

/// A handle to one session: one boot of a sandbox.
///
/// Cheap to clone; clones share what is known about the session
/// ([`info`](Self::info)). Unlike a [`Sandbox`], it stays with its session:
/// once that has stopped, operations fail with an error for which
/// [`Error::is_session_gone`] is true.
#[derive(Clone)]
pub struct Session {
    client: SandboxClient,
    id: Arc<str>,
    info: Arc<Mutex<SessionInfo>>,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Session {
    pub(crate) fn new(client: SandboxClient, info: SessionInfo) -> Self {
        Self {
            client,
            id: Arc::from(info.id.as_str()),
            info: Arc::new(Mutex::new(info)),
        }
    }

    pub(crate) fn client(&self) -> &SandboxClient {
        &self.client
    }

    /// The session id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// What is known about the session, as of the last operation on this
    /// handle or a clone of it. Sends nothing; see [`refresh`](Self::refresh).
    pub fn info(&self) -> SessionInfo {
        lock(&self.info).clone()
    }

    pub(crate) fn updated(&self, info: SessionInfo) -> SessionInfo {
        lock(&self.info).clone_from(&info);
        info
    }

    /// Fetches the session again.
    pub fn refresh(&self) -> impl Future<Output = Result<SessionInfo>> + Send + 'static + use<> {
        let this = self.clone();
        async move { Ok(this.updated(fetch_session(&this.client, &this.id).await?)) }
    }

    /// Stops the session. Its sandbox stays, and can be resumed.
    pub fn stop(&self) -> impl Future<Output = Result<SessionInfo>> + Send + 'static + use<> {
        let this = self.clone();
        async move { Ok(this.updated(stop_session(&this.client, &this.id).await?.0)) }
    }

    /// Lets the session run for `by` longer than its execution time limit.
    pub fn extend_execution_time_limit(
        &self,
        by: Duration,
    ) -> impl Future<Output = Result<SessionInfo>> + Send + 'static + use<> {
        let this = self.clone();
        async move { Ok(this.updated(extend_session(&this.client, &this.id, by).await?)) }
    }

    /// Replaces the running session's network policy. The API also saves it
    /// as the sandbox's policy, so later sessions start with it too.
    /// [`Sandbox::update`] does the same through a sandbox handle.
    pub fn update_network_policy<P: Into<NetworkPolicy>>(
        &self,
        policy: P,
    ) -> impl Future<Output = Result<SessionInfo>> + Send + 'static + use<P> {
        let this = self.clone();
        let body = network_policy::to_json(&policy.into());
        async move {
            let session = update_session_policy(&this.client, &this.id, body?).await?;
            Ok(this.updated(session))
        }
    }

    /// Snapshots the session's filesystem, which stops it. Its sandbox's
    /// next session starts from the snapshot.
    pub fn snapshot(&self) -> SnapshotRequest {
        SnapshotRequest::of_session(self.clone())
    }
}

/// The result of [`SandboxClient::get_or_create`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct GetOrCreateSandbox {
    /// The sandbox, existing or new.
    pub sandbox: Sandbox,
    /// `true` if this call created it.
    pub created: bool,
}

impl GetOrCreateSandbox {
    /// A result for `sandbox`, `created` by the call or not.
    pub fn new(sandbox: Sandbox, created: bool) -> Self {
        Self { sandbox, created }
    }
}
