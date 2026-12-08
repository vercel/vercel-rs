//! [`ListPages`]: automatic pagination for `list`.

use vercel_core::pages::{PageRequest, Pages};
use vercel_core::token::BoxFuture;

use crate::ops::ListRequest;
use crate::{Error, ListPage, Result};

/// A [`Stream`](futures_core::Stream) of [`ListPage`]s. Created by
/// [`ListRequest::pages`].
pub type ListPages = Pages<ListRequest>;

impl PageRequest for ListRequest {
    type Page = ListPage;
    type Error = Error;

    fn fetch(self) -> BoxFuture<'static, Result<ListPage>> {
        Box::pin(self.send())
    }

    fn next_cursor(page: &ListPage) -> Option<String> {
        page.next_cursor().map(Into::into)
    }

    fn with_cursor(self, cursor: String) -> Self {
        self.cursor(cursor)
    }
}
