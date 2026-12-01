//! The [`Sandbox`] and [`Session`] handles.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use http::Method;
use serde_json::{Map, Value};

use crate::ops::{DeleteRequest, ListSessionsRequest, UpdateRequest};
use crate::request::{ApiCall, ProjectIn, check_name};
use crate::types::{SandboxResponse, SessionResponse, WireSandbox, to_millis};
use crate::{Error, Result, SandboxClient, SandboxInfo, SessionInfo, Status};

/// How often a booting sandbox is polled, as in vercel-py.
const BOOT_POLL_INTERVAL: Duration = Duration::from_millis(500);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One resume, polled by every caller that needs it.
type Resume = Shared<BoxFuture<'static, Result<SandboxInfo, Arc<Error>>>>;

/// The resume under way, if any.
#[derive(Default)]
struct ResumeSlot {
    last_id: u64,
    pending: Option<Pending>,
}

struct Pending {
    id: u64,
    resume: Resume,
    /// Callers still waiting on it. With none left nothing polls it, so it
    /// is dropped rather than handed, stale, to a later caller.
    waiters: usize,
}

/// One caller's wait on the resume `id`.
struct Waiter {
    shared: Arc<SharedState>,
    id: u64,
}

impl Waiter {
    /// Takes the finished resume out of the slot and records what it
    /// fetched, unless another waiter already has.
    fn finish(&self, result: &Result<SandboxInfo, Arc<Error>>) {
        let mut slot = lock(&self.shared.resume);
        if slot.pending.as_ref().is_some_and(|p| p.id == self.id) {
            slot.pending = None;
            if let Ok(info) = result {
                lock(&self.shared.info).clone_from(info);
            }
        }
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        let mut slot = lock(&self.shared.resume);
        if let Some(pending) = slot.pending.as_mut().filter(|p| p.id == self.id) {
            pending.waiters -= 1;
            if pending.waiters == 0 {
                slot.pending = None;
            }
        }
    }
}

/// A handle to a named sandbox.
///
/// Cheap to clone; clones share what is known about the sandbox
/// ([`info`](Self::info)), which every operation on any of them updates.
///
/// A sandbox persists across sessions. Operations that need a running
/// session use the current one; if it has stopped, they resume the sandbox
/// and try once more, and concurrent callers share that resume. Use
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
    resume: Mutex<ResumeSlot>,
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
                resume: Mutex::default(),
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
            match this.resume().await {
                Err(err)
                    if matches!(
                        err.code(),
                        Some("sandbox_stopping" | "sandbox_snapshotting")
                    ) =>
                {
                    this.resume().await?;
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

    /// Records `session` if it is still the current one.
    pub(crate) fn apply_session(&self, session: &SessionInfo) {
        let mut info = lock(&self.shared.info);
        if info.current_session_id == session.id {
            info.attach(session.clone());
        }
    }

    // @lat: [[sandbox#Wire Protocol#Errors And Lifecycle]]
    /// Runs `op` on the current session; if that session is gone, resumes
    /// the sandbox and runs it once more on the new one.
    pub(crate) async fn with_session<T, F, Fut>(&self, op: F) -> Result<T>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let id = lock(&self.shared.info).current_session_id.clone();
        match op(id).await {
            Err(err) if err.is_session_gone() => {
                self.resume().await?;
                let id = lock(&self.shared.info).current_session_id.clone();
                op(id).await
            }
            result => result,
        }
    }

    /// Resumes the sandbox, joining a resume already under way.
    ///
    /// The resume is one shared future that every waiting caller polls, so
    /// no lock is held while it runs and it carries on while any of them is
    /// still waiting. It knows nothing of the handle: whichever caller sees
    /// it finish first takes it out of the slot and records the sandbox it
    /// fetched. If every caller is cancelled first, it is dropped.
    fn resume(&self) -> impl Future<Output = Result<()>> + Send + 'static + use<> {
        let shared = Arc::clone(&self.shared);
        let (id, resume) = {
            let mut slot = lock(&shared.resume);
            let next_id = slot.last_id + 1;
            let pending = slot.pending.get_or_insert_with(|| Pending {
                id: next_id,
                resume: resume_once(
                    self.client.clone(),
                    shared.name.clone(),
                    shared.project_id.clone(),
                )
                .boxed()
                .shared(),
                waiters: 0,
            });
            pending.waiters += 1;
            let joined = (pending.id, pending.resume.clone());
            slot.last_id = slot.last_id.max(joined.0);
            joined
        };
        let waiter = Waiter { shared, id };
        async move {
            let result = resume.await;
            waiter.finish(&result);
            match result {
                Ok(_) => Ok(()),
                Err(err) => Err(Arc::try_unwrap(err).unwrap_or_else(Error::Shared)),
            }
        }
    }
}

async fn resume_once(
    client: SandboxClient,
    name: String,
    project_id: String,
) -> Result<SandboxInfo, Arc<Error>> {
    let info = client
        .fetch_sandbox(&name, Some(&project_id), true)
        .await
        .map_err(Arc::new)?;
    if info.session.is_none() {
        return Err(Arc::new(Error::unexpected(
            "the resumed sandbox has no `session`",
        )));
    }
    Ok(info)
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
        let call = ApiCall::new(Method::GET, ["v2", "sandboxes", name], ProjectIn::Query)
            .project(project)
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
    Ok(ApiCall::new(method, segments, ProjectIn::Nowhere))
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

    /// The session id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// What is known about the session, as of the last operation on this
    /// handle or a clone of it. Sends nothing; see [`refresh`](Self::refresh).
    pub fn info(&self) -> SessionInfo {
        lock(&self.info).clone()
    }

    fn updated(&self, info: SessionInfo) -> SessionInfo {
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
