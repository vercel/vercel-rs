//! [`ListPages`]: automatic pagination for `list`.

use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_core::Stream;
use futures_util::StreamExt;
use futures_util::stream::{self, BoxStream};

use crate::ops::ListRequest;
use crate::{ListPage, Result};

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
