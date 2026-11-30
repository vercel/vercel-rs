//! Request builders, one per operation.
//!
//! Each is created by a [`SandboxClient`] or [`Sandbox`] method, configured
//! with chained setters and finished with `.send().await`. Every builder
//! also implements [`IntoFuture`], so `.send()` may be left out:
//! `sandboxes.get("preview").await?`.
//!
//! Only builders live here; everything they return is at the crate root.

use std::future::IntoFuture;

use http::Method;
use vercel_core::token::BoxFuture;

use crate::handle::fetch_session;
use crate::request::ApiCall;
use crate::request::ProjectIn;
use crate::types::{SandboxesResponse, SessionsResponse, sandbox_info};
use crate::{
    Error, ListPage, ListPages, ListSandboxes, ListSessions, Result, Sandbox, SandboxClient,
    Session, SessionPage, SessionPages, SortBy, SortOrder,
};

/// `IntoFuture` through the builder's `send()`, boxed so it is nameable.
macro_rules! into_future {
    ($name:ident -> $output:ty) => {
        impl IntoFuture for $name {
            type Output = Result<$output>;
            type IntoFuture = BoxFuture<'static, Result<$output>>;

            fn into_future(self) -> Self::IntoFuture {
                Box::pin(self.send())
            }
        }
    };
}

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

into_future!(GetRequest -> Sandbox);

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

into_future!(GetSessionRequest -> Session);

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
        let mut call = ApiCall::new(Method::GET, ["v2", "sandboxes"], ProjectIn::ListQuery);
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
    /// while let Some(sandbox) = all.next_sandbox().await {
    ///     println!("{}", sandbox?.name());
    /// }
    /// # Ok(()) }
    /// ```
    pub fn sandboxes(self) -> ListSandboxes {
        ListSandboxes::new(self.pages())
    }
}

into_future!(ListRequest -> ListPage);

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
        let mut call = ApiCall::new(
            Method::GET,
            ["v2", "sandboxes", "sessions"],
            ProjectIn::ListQuery,
        );
        if let Some(project) = self.project {
            call = call.project(project);
        }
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

into_future!(ListSessionsRequest -> SessionPage);
