use std::time::Duration;

use http::{HeaderMap, HeaderValue, Method};

use super::{ACCESS, ADD_RANDOM_SUFFIX, ALLOW_OVERWRITE, flag};
use crate::request::ApiCall;
use crate::{Access, BlobClient, Folder, Result, pathname};

/// Creates a folder entry. Created by [`BlobClient::create_folder`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct CreateFolderRequest {
    client: BlobClient,
    pathname: String,
    access: Access,
    allow_overwrite: bool,
    timeout: Option<Duration>,
}

impl CreateFolderRequest {
    pub(crate) fn new(client: BlobClient, pathname: String) -> Self {
        Self {
            client,
            pathname,
            access: Access::Public,
            allow_overwrite: false,
            timeout: None,
        }
    }

    /// The store's access level (default public, as in `@vercel/blob`). A
    /// private store refuses public folders, so set `Access::Private` there.
    pub fn access(mut self, access: Access) -> Self {
        self.access = access;
        self
    }

    /// Succeeds even if the folder already exists (default `false`).
    pub fn allow_overwrite(mut self, allow_overwrite: bool) -> Self {
        self.allow_overwrite = allow_overwrite;
        self
    }

    /// Overrides the client's timeout for each request attempt. Retries and
    /// backoff can make `send()` take longer; see
    /// [timeout scopes](crate::BlobClientBuilder::timeout).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sends the request.
    pub async fn send(self) -> Result<Folder> {
        let mut folder = self.pathname;
        if !folder.ends_with('/') {
            folder.push('/');
        }
        pathname::validate(&folder)?;
        let mut headers = HeaderMap::new();
        headers.insert(ACCESS, HeaderValue::from_static(self.access.as_str()));
        headers.insert(ADD_RANDOM_SUFFIX, flag(false));
        headers.insert(ALLOW_OVERWRITE, flag(self.allow_overwrite));
        let call = ApiCall::new(Method::PUT, "")
            .query("pathname", folder)
            .headers(headers)
            .timeout(self.timeout);
        self.client.call_json(call).await
    }
}
