//! Pages of sandboxes and sessions, and the streams that follow their
//! cursors.

use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_core::Stream;
use futures_util::stream::{self, BoxStream};
use futures_util::{StreamExt, TryStreamExt};

use crate::ops::{ListRequest, ListSessionsRequest};
use crate::{Result, Sandbox, Session};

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

/// A page stream and the item stream flattened from it.
macro_rules! streams {
    (
        $request:ident, $page:ident . $items:ident : $item:ident,
        $(#[$pages_doc:meta])* $pages:ident . $next_page:ident,
        $(#[$all_doc:meta])* $all:ident . $next_item:ident
    ) => {
        $(#[$pages_doc])*
        #[must_use = "streams do nothing unless polled"]
        pub struct $pages(BoxStream<'static, Result<$page>>);

        impl $pages {
            pub(crate) fn new(request: $request) -> Self {
                Self(
                    stream::try_unfold(Some(request), |next| async move {
                        let Some(request) = next else {
                            return Ok(None);
                        };
                        let page = request.clone().send().await?;
                        // An empty page ends the listing even with a cursor,
                        // so a cursor that never advances cannot loop forever.
                        let next = match (&page.cursor, page.$items.is_empty()) {
                            (Some(cursor), false) => Some(request.cursor(cursor.clone())),
                            _ => None,
                        };
                        Ok(Some((page, next)))
                    })
                    .boxed(),
                )
            }

            /// The next page, or `None` once every page has been returned.
            pub async fn $next_page(&mut self) -> Option<Result<$page>> {
                self.next().await
            }
        }

        impl Stream for $pages {
            type Item = Result<$page>;

            fn poll_next(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<Option<Self::Item>> {
                self.0.as_mut().poll_next(cx)
            }
        }

        impl fmt::Debug for $pages {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($pages)).finish_non_exhaustive()
            }
        }

        $(#[$all_doc])*
        #[must_use = "streams do nothing unless polled"]
        pub struct $all(BoxStream<'static, Result<$item>>);

        impl $all {
            pub(crate) fn new(pages: $pages) -> Self {
                Self(
                    pages
                        .map_ok(|page| stream::iter(page.$items.into_iter().map(Ok)))
                        .try_flatten()
                        .boxed(),
                )
            }

            /// The next item, or `None` once every one has been returned.
            pub async fn $next_item(&mut self) -> Option<Result<$item>> {
                self.next().await
            }
        }

        impl Stream for $all {
            type Item = Result<$item>;

            fn poll_next(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<Option<Self::Item>> {
                self.0.as_mut().poll_next(cx)
            }
        }

        impl fmt::Debug for $all {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($all)).finish_non_exhaustive()
            }
        }
    };
}

streams!(
    ListRequest, ListPage.sandboxes: Sandbox,
    /// A [`Stream`] of [`ListPage`]s. Created by [`ListRequest::pages`].
    ///
    /// Use it with any stream combinators, or without extra crates via
    /// [`next_page`](Self::next_page).
    ListPages.next_page,
    /// A [`Stream`] of every [`Sandbox`] across pages. Created by
    /// [`ListRequest::sandboxes`].
    ///
    /// Pages are fetched lazily, one request at a time; a failed page is
    /// returned as an `Err` item and ends the stream.
    ListSandboxes.next_sandbox
);

streams!(
    ListSessionsRequest, SessionPage.sessions: Session,
    /// A [`Stream`] of [`SessionPage`]s. Created by
    /// [`ListSessionsRequest::pages`].
    SessionPages.next_page,
    /// A [`Stream`] of every [`Session`] across pages. Created by
    /// [`ListSessionsRequest::sessions`].
    ///
    /// Pages are fetched lazily, one request at a time; a failed page is
    /// returned as an `Err` item and ends the stream.
    ListSessions.next_session
);
