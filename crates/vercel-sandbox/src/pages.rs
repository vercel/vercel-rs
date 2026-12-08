//! Pages of sandboxes and sessions, and the streams that follow their
//! cursors.

use vercel_core::pages::{ItemPageRequest, Items, PageRequest, Pages};
use vercel_core::token::BoxFuture;

use crate::ops::{ListRequest, ListSessionsRequest};
use crate::{Error, Result, Sandbox, Session};

/// One page of [`SandboxClient::list`](crate::SandboxClient::list).
///
/// The default is an empty final page.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct ListPage {
    /// The sandboxes on this page.
    pub sandboxes: Vec<Sandbox>,
    /// Pass to [`ListRequest::cursor`] to fetch the next page; `None` on
    /// the last page.
    pub cursor: Option<String>,
}

impl ListPage {
    /// A page of `sandboxes`, followed by the page at `cursor` if any.
    pub fn new(sandboxes: Vec<Sandbox>, cursor: Option<String>) -> Self {
        Self { sandboxes, cursor }
    }
}

/// One page of [`SandboxClient::sessions`](crate::SandboxClient::sessions).
///
/// The default is an empty final page.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct SessionPage {
    /// The sessions on this page.
    pub sessions: Vec<Session>,
    /// Pass to [`ListSessionsRequest::cursor`] to fetch the next page;
    /// `None` on the last page.
    pub cursor: Option<String>,
}

impl SessionPage {
    /// A page of `sessions`, followed by the page at `cursor` if any.
    pub fn new(sessions: Vec<Session>, cursor: Option<String>) -> Self {
        Self { sessions, cursor }
    }
}

/// A [`Stream`](futures_core::Stream) of [`ListPage`]s. Created by
/// [`ListRequest::pages`].
pub type ListPages = Pages<ListRequest>;

/// A [`Stream`](futures_core::Stream) of every [`Sandbox`] across pages.
/// Created by [`ListRequest::sandboxes`].
pub type ListSandboxes = Items<ListRequest>;

/// A [`Stream`](futures_core::Stream) of [`SessionPage`]s. Created by
/// [`ListSessionsRequest::pages`].
pub type SessionPages = Pages<ListSessionsRequest>;

/// A [`Stream`](futures_core::Stream) of every [`Session`] across pages.
/// Created by [`ListSessionsRequest::sessions`].
pub type ListSessions = Items<ListSessionsRequest>;

impl PageRequest for ListRequest {
    type Page = ListPage;
    type Error = Error;

    fn fetch(self) -> BoxFuture<'static, Result<ListPage>> {
        Box::pin(self.send())
    }

    /// An empty page ends the listing even with a cursor, so a cursor that
    /// never advances cannot loop forever.
    fn next_cursor(page: &ListPage) -> Option<String> {
        page.cursor.clone().filter(|_| !page.sandboxes.is_empty())
    }

    fn with_cursor(self, cursor: String) -> Self {
        self.cursor(cursor)
    }
}

impl ItemPageRequest for ListRequest {
    type Item = Sandbox;

    fn into_items(page: ListPage) -> Vec<Sandbox> {
        page.sandboxes
    }
}

impl PageRequest for ListSessionsRequest {
    type Page = SessionPage;
    type Error = Error;

    fn fetch(self) -> BoxFuture<'static, Result<SessionPage>> {
        Box::pin(self.send())
    }

    /// An empty page ends the listing even with a cursor, so a cursor that
    /// never advances cannot loop forever.
    fn next_cursor(page: &SessionPage) -> Option<String> {
        page.cursor.clone().filter(|_| !page.sessions.is_empty())
    }

    fn with_cursor(self, cursor: String) -> Self {
        self.cursor(cursor)
    }
}

impl ItemPageRequest for ListSessionsRequest {
    type Item = Session;

    fn into_items(page: SessionPage) -> Vec<Session> {
        page.sessions
    }
}
