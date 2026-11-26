//! [`ListPages`] and [`ListBlobs`]: automatic pagination for `list`.

use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_core::Stream;
use futures_util::stream::{self, BoxStream};
use futures_util::{StreamExt, TryStreamExt};

use crate::ops::ListRequest;
use crate::{ListBlob, ListPage, Result};

/// A [`Stream`] of [`ListPage`]s. Created by [`ListRequest::pages`].
///
/// Use it with any stream combinators, or without extra crates via
/// [`next_page`](Self::next_page).
#[must_use = "streams do nothing unless polled"]
pub struct ListPages {
    inner: BoxStream<'static, Result<ListPage>>,
}

impl ListPages {
    pub(crate) fn new(request: ListRequest) -> Self {
        let inner = stream::try_unfold(Some(request), |next| async move {
            let Some(mut request) = next else {
                return Ok(None);
            };
            let page = request.clone().send().await?;
            let next = page.next_cursor().map(|cursor| {
                request.cursor = Some(cursor.to_owned());
                request
            });
            Ok(Some((page, next)))
        });
        Self {
            inner: inner.boxed(),
        }
    }

    /// The next page, or `None` once every page has been returned.
    pub async fn next_page(&mut self) -> Option<Result<ListPage>> {
        self.next().await
    }
}

impl Stream for ListPages {
    type Item = Result<ListPage>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.poll_next_unpin(cx)
    }
}

impl fmt::Debug for ListPages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListPages").finish_non_exhaustive()
    }
}

/// A [`Stream`] of every [`ListBlob`] across pages. Created by
/// [`ListRequest::blobs`].
///
/// Pages are fetched lazily, one request at a time; a failed page is
/// returned as an `Err` item and ends the stream. Folders of a
/// [folded](crate::ListMode::Folded) listing are not included: use
/// [`ListRequest::pages`] for those.
#[must_use = "streams do nothing unless polled"]
pub struct ListBlobs {
    inner: BoxStream<'static, Result<ListBlob>>,
}

impl ListBlobs {
    pub(crate) fn new(pages: ListPages) -> Self {
        let inner = pages
            .map_ok(|page| stream::iter(page.blobs.into_iter().map(Ok)))
            .try_flatten();
        Self {
            inner: inner.boxed(),
        }
    }

    /// The next blob, or `None` once every blob has been returned.
    pub async fn next_blob(&mut self) -> Option<Result<ListBlob>> {
        self.next().await
    }
}

impl Stream for ListBlobs {
    type Item = Result<ListBlob>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.poll_next_unpin(cx)
    }
}

impl fmt::Debug for ListBlobs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListBlobs").finish_non_exhaustive()
    }
}
