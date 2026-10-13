use std::time::Duration;

use http::{HeaderMap, HeaderValue, Method, header};

use crate::request::ApiCall;
use crate::{BlobClient, BlobRef, Body, Result};

/// Deletes blobs. Created by [`BlobClient::delete`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct DeleteRequest {
    client: BlobClient,
    blobs: Vec<BlobRef>,
    timeout: Option<Duration>,
}

impl DeleteRequest {
    pub(crate) fn new(client: BlobClient, blobs: Vec<BlobRef>) -> Self {
        Self {
            client,
            blobs,
            timeout: None,
        }
    }

    /// Overrides the client's timeout for each request attempt. The JSON body
    /// makes it an inactivity limit, and retries are additional time; see
    /// [timeout scopes](crate::BlobClientBuilder::timeout).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sends the request. Deleting a blob that does not exist is not an error.
    pub async fn send(self) -> Result<()> {
        let urls = self
            .blobs
            .iter()
            .map(BlobRef::wire_value)
            .collect::<Result<Vec<_>>>()?;
        let body = serde_json::json!({ "urls": urls }).to_string();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let call = ApiCall::new(Method::POST, "/delete")
            .headers(headers)
            .body(Body::from(body))
            .timeout(self.timeout);
        self.client.call(call).await.map(drop)
    }
}
