use std::time::Duration;

use http::Method;

use super::{PutOptions, put_option_setters};
use crate::blob_ref::Target;
use crate::request::ApiCall;
use crate::{BlobClient, BlobRef, PutBlob, Result, pathname};

/// Copies a blob to a new pathname. Created by [`BlobClient::copy`].
#[derive(Clone, Debug)]
#[must_use = "requests do nothing until you call `send` or `.await` them"]
pub struct CopyRequest {
    client: BlobClient,
    from: BlobRef,
    to: String,
    options: PutOptions,
    timeout: Option<Duration>,
}

impl CopyRequest {
    pub(crate) fn new(client: BlobClient, from: BlobRef, to: String) -> Self {
        Self {
            client,
            from,
            to,
            options: PutOptions::default(),
            timeout: None,
        }
    }

    put_option_setters!();

    /// Sends the request. A source given by pathname is first resolved to its
    /// URL with a `head` request.
    pub async fn send(self) -> Result<PutBlob> {
        pathname::validate(&self.to)?;
        let headers = self.options.headers()?;
        let from_url = match self.from.target()? {
            Target::Url(url) => url.as_str().to_owned(),
            Target::Pathname(_) => {
                let mut head = self.client.head(self.from.clone());
                if let Some(timeout) = self.timeout {
                    head = head.timeout(timeout);
                }
                head.send().await?.url
            }
        };
        let call = ApiCall::new(Method::PUT, "")
            .query("pathname", self.to)
            .query("fromUrl", from_url)
            .headers(headers)
            .timeout(self.timeout);
        self.client.call_json(call).await
    }
}
