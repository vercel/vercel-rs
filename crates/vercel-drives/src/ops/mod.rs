//! Request builders, one per operation.
//!
//! Each is created by a [`DriveClient`] method, configured with chained
//! setters and finished with `.send().await`. Every builder also implements
//! [`IntoFuture`], so `.send()` may be left out: `drives.get("cache").await?`.
//!
//! Only builders live here; everything they return is at the crate root.

use std::future::IntoFuture;
use std::time::Duration;

use http::{Method, StatusCode};
use serde_json::{Map, Value};
use vercel_core::token::BoxFuture;

use crate::request::{ApiCall, ProjectIn, check_name};
use crate::types::{DriveResponse, DrivesResponse};
use crate::{
    Drive, DriveClient, Error, GetOrCreateDrive, ListDrives, ListPage, ListPages, Region, Result,
    SortBy, SortOrder,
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

/// Looks a Drive up by name or id. Created by [`DriveClient::get`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct GetRequest {
    client: DriveClient,
    name_or_id: String,
    timeout: Option<Duration>,
}

impl GetRequest {
    pub(crate) fn new(client: DriveClient, name_or_id: String) -> Self {
        Self {
            client,
            name_or_id,
            timeout: None,
        }
    }

    /// Overrides the client's per-attempt timeout.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sends the request.
    pub async fn send(self) -> Result<Drive> {
        check_name(&self.name_or_id, "name_or_id")?;
        let call = ApiCall::new(Method::GET, [self.name_or_id]).timeout(self.timeout);
        let (_, response): (_, DriveResponse) = self.client.call(call).await?;
        Ok(response.drive.into())
    }
}

into_future!(GetRequest -> Drive);

/// Returns a Drive, creating it if needed. Created by
/// [`DriveClient::get_or_create`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct GetOrCreateRequest {
    client: DriveClient,
    name: String,
    max_size_bytes: Option<u64>,
    region: Option<Region>,
    timeout: Option<Duration>,
}

impl GetOrCreateRequest {
    pub(crate) fn new(client: DriveClient, name: String) -> Self {
        Self {
            client,
            name,
            max_size_bytes: None,
            region: None,
            timeout: None,
        }
    }

    /// The maximum size of a new Drive. Without it the project's default
    /// applies.
    pub fn max_size_bytes(mut self, max_size_bytes: u64) -> Self {
        self.max_size_bytes = Some(max_size_bytes);
        self
    }

    /// The region of a new Drive, instead of the client's
    /// ([`DriveClientBuilder::region`](crate::DriveClientBuilder::region)).
    /// An existing Drive must already be there.
    pub fn region(mut self, region: impl Into<Region>) -> Self {
        self.region = Some(region.into());
        self
    }

    /// Overrides the client's per-attempt timeout.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    // @lat: [[drives#Regions]]
    /// Sends the request.
    pub async fn send(self) -> Result<GetOrCreateDrive> {
        check_name(&self.name, "name")?;
        let client = self.client;
        let region = match self.region.or_else(|| client.inner.region.clone()) {
            Some(Region::Id(id)) => Some(id),
            Some(Region::Current) => client.context.env().get(Region::ENV_VAR).map(Into::into),
            None => None,
        };
        let mut body = Map::new();
        if let Some(max_size_bytes) = self.max_size_bytes {
            body.insert("maxSizeBytes".into(), max_size_bytes.into());
        }
        if let Some(region) = region {
            body.insert("region".into(), Value::String(region));
        }
        let call = ApiCall::new(Method::POST, [self.name])
            .body(body, ProjectIn::Body)
            .timeout(self.timeout);
        let (status, response): (_, DriveResponse) = client.call(call).await?;
        Ok(GetOrCreateDrive::new(
            response.drive.into(),
            status == StatusCode::CREATED,
        ))
    }
}

into_future!(GetOrCreateRequest -> GetOrCreateDrive);

/// Forks a Drive. Created by [`DriveClient::fork`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct ForkRequest {
    client: DriveClient,
    source: String,
    name: String,
    timeout: Option<Duration>,
}

impl ForkRequest {
    pub(crate) fn new(client: DriveClient, source: String, name: String) -> Self {
        Self {
            client,
            source,
            name,
            timeout: None,
        }
    }

    /// Overrides the client's per-attempt timeout.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sends the request; returns the new Drive.
    pub async fn send(self) -> Result<Drive> {
        check_name(&self.source, "source")?;
        check_name(&self.name, "name")?;
        let body = Map::from_iter([("name".to_owned(), Value::String(self.name))]);
        let call = ApiCall::new(Method::POST, [self.source, "fork".to_owned()])
            .body(body, ProjectIn::Query)
            .timeout(self.timeout);
        let (_, response): (_, DriveResponse) = self.client.call(call).await?;
        Ok(response.drive.into())
    }
}

into_future!(ForkRequest -> Drive);

/// Deletes a Drive by name. Created by [`DriveClient::delete`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct DeleteRequest {
    client: DriveClient,
    name: String,
    timeout: Option<Duration>,
}

impl DeleteRequest {
    pub(crate) fn new(client: DriveClient, name: String) -> Self {
        Self {
            client,
            name,
            timeout: None,
        }
    }

    /// Overrides the client's per-attempt timeout.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sends the request; returns the deleted Drive.
    pub async fn send(self) -> Result<Drive> {
        check_name(&self.name, "name")?;
        let call = ApiCall::new(Method::DELETE, [self.name]).timeout(self.timeout);
        let (_, response): (_, DriveResponse) = self.client.call(call).await?;
        Ok(response.drive.into())
    }
}

into_future!(DeleteRequest -> Drive);

/// Lists the project's Drives. Created by [`DriveClient::list`].
///
/// [`send`](Self::send) fetches one page; [`pages`](Self::pages) follows the
/// cursor through every page.
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send`, `pages` or `.await` them"]
pub struct ListRequest {
    client: DriveClient,
    sort: Option<(SortBy, SortOrder)>,
    name_prefix: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
    timeout: Option<Duration>,
}

impl ListRequest {
    pub(crate) fn new(client: DriveClient) -> Self {
        Self {
            client,
            sort: None,
            name_prefix: None,
            limit: None,
            cursor: None,
            timeout: None,
        }
    }

    /// Orders Drives by `by`, in `order`. Without it the API's order applies.
    pub fn sort(mut self, by: SortBy, order: SortOrder) -> Self {
        self.sort = Some((by, order));
        self
    }

    /// Only lists Drives whose name starts with `prefix`. Prefixes need
    /// [`SortBy::Name`], which is used (descending) unless set with
    /// [`sort`](Self::sort); sending one with another order fails as
    /// [`Error::InvalidInput`].
    pub fn name_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.name_prefix = Some(prefix.into());
        self
    }

    /// Maximum Drives per page, 1 to [`DriveClient::MAX_PAGE_SIZE`].
    pub fn limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Continues from a previous page's [`ListPage::cursor`].
    pub fn cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    /// Overrides the client's per-attempt timeout for each page request.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Fetches one page.
    pub async fn send(self) -> Result<ListPage> {
        let call = self.call()?;
        let (_, page): (_, DrivesResponse) = self.client.call(call).await?;
        Ok(page.into())
    }

    fn call(&self) -> Result<ApiCall> {
        let mut call = ApiCall::new(Method::GET, []).timeout(self.timeout);
        if let Some(limit) = self.limit {
            if !(1..=DriveClient::MAX_PAGE_SIZE).contains(&limit) {
                return Err(Error::invalid_input(format!(
                    "list limit must be between 1 and {}",
                    DriveClient::MAX_PAGE_SIZE
                )));
            }
            call = call.query("limit", limit.to_string());
        }
        if let Some(cursor) = &self.cursor {
            call = call.query("cursor", cursor);
        }
        let sort = match (&self.name_prefix, self.sort) {
            (Some(_), None) => Some((SortBy::Name, SortOrder::Desc)),
            (Some(_), Some((by, _))) if by != SortBy::Name => {
                return Err(Error::invalid_input(
                    "a name prefix can only be listed sorted by name",
                ));
            }
            (_, sort) => sort,
        };
        if let Some((by, order)) = sort {
            call = call
                .query("sortBy", by.as_str())
                .query("sortOrder", order.as_str());
        }
        if let Some(prefix) = &self.name_prefix {
            call = call.query("namePrefix", prefix);
        }
        Ok(call)
    }

    /// Every page, starting at [`cursor`](Self::cursor) (or the beginning),
    /// fetched lazily one request at a time. Ends after the last page, an
    /// empty page, or the first error.
    ///
    /// ```no_run
    /// # async fn run(drives: vercel_drives::DriveClient) -> vercel_drives::Result<()> {
    /// let mut pages = drives.list().name_prefix("cache-").pages();
    /// while let Some(page) = pages.next_page().await {
    ///     for drive in page?.drives {
    ///         println!("{} ({} bytes max)", drive.name, drive.max_size_bytes);
    ///     }
    /// }
    /// # Ok(()) }
    /// ```
    pub fn pages(self) -> ListPages {
        ListPages::new(self)
    }

    /// Every Drive across pages, starting at [`cursor`](Self::cursor) (or
    /// the beginning), fetched lazily one page at a time. A failed page is
    /// an `Err` item and ends the stream.
    ///
    /// ```no_run
    /// # async fn run(drives: vercel_drives::DriveClient) -> vercel_drives::Result<()> {
    /// let mut all = drives.list().name_prefix("cache-").drives();
    /// while let Some(drive) = all.next_drive().await {
    ///     println!("{}", drive?.name);
    /// }
    /// # Ok(()) }
    /// ```
    pub fn drives(self) -> ListDrives {
        ListDrives::new(self.pages())
    }
}

into_future!(ListRequest -> ListPage);
