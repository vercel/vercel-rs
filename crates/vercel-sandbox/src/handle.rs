//! The [`Sandbox`] and [`Session`] handles.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use http::Method;

use crate::ops::ListSessionsRequest;
use crate::request::{ApiCall, ProjectIn, check_name};
use crate::types::{SandboxResponse, SessionResponse};
use crate::{Result, SandboxClient, SandboxInfo, SessionInfo};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A handle to a named sandbox.
///
/// Cheap to clone; clones share what is known about the sandbox
/// ([`info`](Self::info)), which every operation on any of them updates.
#[derive(Clone)]
pub struct Sandbox {
    client: SandboxClient,
    shared: Arc<SharedState>,
}

struct SharedState {
    name: String,
    project_id: String,
    info: Mutex<SandboxInfo>,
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
            }),
        }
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

    /// Lists the sandbox's sessions, past and present.
    pub fn sessions(&self) -> ListSessionsRequest {
        ListSessionsRequest::new(self.client.clone())
            .sandbox(self.name())
            .project(self.project_id())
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
        let call = ApiCall::new(Method::GET, ["v2", "sandboxes", name], ProjectIn::Query)
            .project(project)
            .query("resume", if resume { "true" } else { "false" });
        let response: SandboxResponse = self.call_as(&credentials, call).await?;
        response.into_info(project)
    }
}

pub(crate) async fn fetch_session(client: &SandboxClient, id: &str) -> Result<SessionInfo> {
    check_name(id, "session id")?;
    let call = ApiCall::new(
        Method::GET,
        ["v2", "sandboxes", "sessions", id],
        ProjectIn::Nowhere,
    );
    let response: SessionResponse = client.call(call).await?;
    response.into_session(id)
}

/// A handle to one session: one boot of a sandbox.
///
/// Cheap to clone; clones share what is known about the session
/// ([`info`](Self::info)).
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
}
