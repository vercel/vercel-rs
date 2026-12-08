//! [`ListPages`] and [`ListDrives`]: automatic pagination for `list`.

use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_core::Stream;
use futures_util::stream::{self, BoxStream};
use futures_util::{StreamExt, TryStreamExt};

use crate::ops::ListRequest;
use crate::{Drive, ListPage, Result};

/// A [`Stream`] of [`ListPage`]s. Created by [`ListRequest::pages`].
///
/// Use it with any stream combinators, or without extra crates via
/// [`next_page`](Self::next_page).
#[must_use = "streams do nothing unless polled"]
pub struct ListPages(BoxStream<'static, Result<ListPage>>);

impl ListPages {
    pub(crate) fn new(request: ListRequest) -> Self {
        Self(
            stream::try_unfold(Some(request), |next| async move {
                let Some(request) = next else {
                    return Ok(None);
                };
                let page = request.clone().send().await?;
                // An empty page ends the listing even with a cursor, so a
                // cursor that never advances cannot loop forever.
                let next = match (&page.cursor, page.drives.is_empty()) {
                    (Some(cursor), false) => Some(request.cursor(cursor.clone())),
                    _ => None,
                };
                Ok(Some((page, next)))
            })
            .boxed(),
        )
    }

    /// The next page, or `None` once every page has been returned.
    pub async fn next_page(&mut self) -> Option<Result<ListPage>> {
        self.next().await
    }
}

impl Stream for ListPages {
    type Item = Result<ListPage>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.as_mut().poll_next(cx)
    }
}

impl fmt::Debug for ListPages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListPages").finish_non_exhaustive()
    }
}

/// A [`Stream`] of every [`Drive`] across pages. Created by
/// [`ListRequest::drives`].
///
/// Pages are fetched lazily, one request at a time; a failed page is
/// returned as an `Err` item and ends the stream.
#[must_use = "streams do nothing unless polled"]
pub struct ListDrives(BoxStream<'static, Result<Drive>>);

impl ListDrives {
    pub(crate) fn new(pages: ListPages) -> Self {
        Self(
            pages
                .map_ok(|page| stream::iter(page.drives.into_iter().map(Ok)))
                .try_flatten()
                .boxed(),
        )
    }

    /// The next Drive, or `None` once every Drive has been returned.
    pub async fn next_drive(&mut self) -> Option<Result<Drive>> {
        self.next().await
    }
}

impl Stream for ListDrives {
    type Item = Result<Drive>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.as_mut().poll_next(cx)
    }
}

impl fmt::Debug for ListDrives {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListDrives").finish_non_exhaustive()
    }
}
