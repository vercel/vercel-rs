//! [`ListPages`]: automatic pagination for `list`.

use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_core::Stream;
use vercel_core::token::BoxFuture;

use crate::ops::ListRequest;
use crate::{ListPage, Result};

/// A [`Stream`] of [`ListPage`]s. Created by [`ListRequest::pages`].
///
/// Use it with any stream combinators, or without extra crates via
/// [`next_page`](Self::next_page).
#[must_use = "streams do nothing unless polled"]
pub struct ListPages {
    /// The next page's request; its cursor advances after each page.
    request: ListRequest,
    pending: Option<BoxFuture<'static, Result<ListPage>>>,
    done: bool,
}

impl ListPages {
    pub(crate) fn new(request: ListRequest) -> Self {
        Self {
            request,
            pending: None,
            done: false,
        }
    }

    /// The next page, or `None` once every page has been returned.
    pub async fn next_page(&mut self) -> Option<Result<ListPage>> {
        std::future::poll_fn(|cx| Pin::new(&mut *self).poll_next(cx)).await
    }
}

impl Stream for ListPages {
    type Item = Result<ListPage>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.done {
            return Poll::Ready(None);
        }
        let this = &mut *self;
        let pending = this
            .pending
            .get_or_insert_with(|| Box::pin(this.request.clone().send()));
        let result = match pending.as_mut().poll(cx) {
            Poll::Ready(result) => result,
            Poll::Pending => return Poll::Pending,
        };
        this.pending = None;
        match &result {
            Ok(page) => match page.next_cursor() {
                Some(cursor) => this.request.cursor = Some(cursor.to_owned()),
                None => this.done = true,
            },
            Err(_) => this.done = true,
        }
        Poll::Ready(Some(result))
    }
}

impl fmt::Debug for ListPages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListPages")
            .field("request", &self.request)
            .field("in_flight", &self.pending.is_some())
            .field("done", &self.done)
            .finish()
    }
}
