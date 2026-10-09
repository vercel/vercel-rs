use std::time::Duration;

use http::Method;

use crate::request::ApiCall;
use crate::{BlobClient, BlobRef, HeadBlob, Result};

/// Fetches blob metadata. Created by [`BlobClient::head`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct HeadRequest {
    client: BlobClient,
    blob: BlobRef,
    timeout: Option<Duration>,
}

impl HeadRequest {
    pub(crate) fn new(client: BlobClient, blob: BlobRef) -> Self {
        Self {
            client,
            blob,
            timeout: None,
        }
    }

    /// Overrides the client's timeout for each request attempt. Retries and
    /// backoff can make `send()` take longer; see
    /// [timeout scopes](crate::BlobClientBuilder::timeout).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sends the request. A missing blob is [`Error::NotFound`](crate::Error::NotFound).
    pub async fn send(self) -> Result<HeadBlob> {
        let call = ApiCall::new(Method::GET, "")
            .query("url", self.blob.wire_value()?)
            .timeout(self.timeout);
        self.client.call_json(call).await
    }
}
