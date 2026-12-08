//! [`Pages`] and [`Items`]: the streams behind every SDK `list` operation.
//!
//! The service crates implement [`PageRequest`] for their list request
//! builders and name these streams with type aliases (`ListPages`,
//! `ListDrives`, …); applications only use the streams.

use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use futures_core::Stream;

use crate::token::BoxFuture;

/// A list request that can be sent repeatedly, one page per cursor.
pub trait PageRequest: Clone + Unpin + Send + 'static {
    /// One page of results.
    type Page: Send + 'static;
    /// The error a failed page is returned as.
    type Error: Send + 'static;

    /// Fetches the page this request names.
    fn fetch(self) -> BoxFuture<'static, Result<Self::Page, Self::Error>>;

    /// The cursor of the page after `page`, or `None` if it is the last.
    fn next_cursor(page: &Self::Page) -> Option<String>;

    /// This request, moved on to `cursor`.
    fn with_cursor(self, cursor: String) -> Self;
}

/// A [`PageRequest`] whose pages hold a list of items.
pub trait ItemPageRequest: PageRequest {
    /// One item on a page.
    type Item: Send + Unpin + 'static;

    /// The items on `page`, in order.
    fn into_items(page: Self::Page) -> Vec<Self::Item>;
}

/// A [`Stream`] of pages, fetched lazily one request at a time.
///
/// A failed page is returned as an `Err` item and ends the stream. Use it
/// with any stream combinators, or without extra crates via
/// [`next_page`](Self::next_page).
#[must_use = "streams do nothing unless polled"]
pub struct Pages<R: PageRequest> {
    /// The next page's request; `None` once the last page has been fetched.
    request: Option<R>,
    pending: Option<BoxFuture<'static, Result<R::Page, R::Error>>>,
}

impl<R: PageRequest> Pages<R> {
    /// The pages starting at `request`.
    pub fn new(request: R) -> Self {
        Self {
            request: Some(request),
            pending: None,
        }
    }

    /// The next page, or `None` once every page has been returned.
    pub async fn next_page(&mut self) -> Option<Result<R::Page, R::Error>> {
        std::future::poll_fn(|cx| Pin::new(&mut *self).poll_next(cx)).await
    }
}

impl<R: PageRequest> Stream for Pages<R> {
    type Item = Result<R::Page, R::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let mut pending = match this.pending.take() {
            Some(pending) => pending,
            None => match &this.request {
                Some(request) => request.clone().fetch(),
                None => return Poll::Ready(None),
            },
        };
        let Poll::Ready(result) = pending.as_mut().poll(cx) else {
            this.pending = Some(pending);
            return Poll::Pending;
        };
        let next = match &result {
            Ok(page) => R::next_cursor(page),
            Err(_) => None,
        };
        this.request = match (this.request.take(), next) {
            (Some(request), Some(cursor)) => Some(request.with_cursor(cursor)),
            _ => None,
        };
        Poll::Ready(Some(result))
    }
}

impl<R: PageRequest + fmt::Debug> fmt::Debug for Pages<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pages")
            .field("request", &self.request)
            .field("in_flight", &self.pending.is_some())
            .finish()
    }
}

/// A [`Stream`] of every item across [`Pages`].
///
/// Pages are fetched lazily, one request at a time; a failed page is
/// returned as an `Err` item and ends the stream.
#[must_use = "streams do nothing unless polled"]
pub struct Items<R: ItemPageRequest> {
    pages: Pages<R>,
    page: std::vec::IntoIter<R::Item>,
}

impl<R: ItemPageRequest> Items<R> {
    /// Every item on `pages`.
    pub fn new(pages: Pages<R>) -> Self {
        Self {
            pages,
            page: Vec::new().into_iter(),
        }
    }

    /// The next item, or `None` once every one has been returned.
    pub async fn next_item(&mut self) -> Option<Result<R::Item, R::Error>> {
        std::future::poll_fn(|cx| Pin::new(&mut *self).poll_next(cx)).await
    }
}

impl<R: ItemPageRequest> Stream for Items<R> {
    type Item = Result<R::Item, R::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(item) = this.page.next() {
                return Poll::Ready(Some(Ok(item)));
            }
            match ready!(Pin::new(&mut this.pages).poll_next(cx)) {
                Some(Ok(page)) => this.page = R::into_items(page).into_iter(),
                Some(Err(err)) => return Poll::Ready(Some(Err(err))),
                None => return Poll::Ready(None),
            }
        }
    }
}

impl<R: ItemPageRequest + fmt::Debug> fmt::Debug for Items<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Items")
            .field("pages", &self.pages)
            .field("buffered", &self.page.len())
            .finish()
    }
}
