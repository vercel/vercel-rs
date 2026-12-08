//! [`ListPages`] and [`ListDrives`]: automatic pagination for `list`.

use vercel_core::pages::{ItemPageRequest, Items, PageRequest, Pages};
use vercel_core::token::BoxFuture;

use crate::ops::ListRequest;
use crate::{Drive, Error, ListPage, Result};

/// A [`Stream`](futures_core::Stream) of [`ListPage`]s. Created by
/// [`ListRequest::pages`].
pub type ListPages = Pages<ListRequest>;

/// A [`Stream`](futures_core::Stream) of every [`Drive`] across pages.
/// Created by [`ListRequest::drives`].
pub type ListDrives = Items<ListRequest>;

impl PageRequest for ListRequest {
    type Page = ListPage;
    type Error = Error;

    fn fetch(self) -> BoxFuture<'static, Result<ListPage>> {
        Box::pin(self.send())
    }

    /// An empty page ends the listing even with a cursor, so a cursor that
    /// never advances cannot loop forever.
    fn next_cursor(page: &ListPage) -> Option<String> {
        page.cursor.clone().filter(|_| !page.drives.is_empty())
    }

    fn with_cursor(self, cursor: String) -> Self {
        self.cursor(cursor)
    }
}

impl ItemPageRequest for ListRequest {
    type Item = Drive;

    fn into_items(page: ListPage) -> Vec<Drive> {
        page.drives
    }
}
