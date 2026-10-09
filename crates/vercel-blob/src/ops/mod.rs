//! Request builders, one per operation.
//!
//! Each is created by a [`BlobClient`](crate::BlobClient) (or
//! [`MultipartUpload`](crate::MultipartUpload)) method, configured with chained
//! setters and finished with `.send().await`. Every builder also implements
//! [`IntoFuture`], so `.send()` may be left out:
//! `client.head(url).await?`.
//!
//! Only builders live here; everything they return is at the crate root.

mod copy;
mod delete;
mod folder;
mod get;
mod head;
mod list;
mod multipart;
mod put;
mod put_file;
mod put_stream;

use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue};

pub use copy::CopyRequest;
pub use delete::DeleteRequest;
pub use folder::CreateFolderRequest;
pub use get::GetRequest;
pub use head::HeadRequest;
pub use list::ListRequest;
pub use multipart::{
    CompleteMultipartUploadRequest, CreateMultipartUploadRequest, ResumeMultipartUploadRequest,
    UploadPartRequest,
};
pub use put::PutRequest;
pub(crate) use put::put_single;
pub use put_file::PutFileRequest;
pub use put_stream::PutStreamRequest;

use crate::{Access, Error, Result};

const CONTENT_TYPE: HeaderName = HeaderName::from_static("x-content-type");
const ADD_RANDOM_SUFFIX: HeaderName = HeaderName::from_static("x-add-random-suffix");
const ALLOW_OVERWRITE: HeaderName = HeaderName::from_static("x-allow-overwrite");
const CACHE_CONTROL_MAX_AGE: HeaderName = HeaderName::from_static("x-cache-control-max-age");
pub(crate) const ACCESS: HeaderName = HeaderName::from_static("x-vercel-blob-access");

/// Options shared by uploads and copies, sent as `x-*` headers.
#[derive(Clone, Debug, Default)]
pub(crate) struct PutOptions {
    access: Access,
    content_type: Option<String>,
    add_random_suffix: bool,
    allow_overwrite: bool,
    cache_control_max_age: Option<Duration>,
}

impl PutOptions {
    pub(crate) fn headers(&self) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        if let Some(content_type) = self.content_type.as_deref().filter(|ct| !ct.is_empty()) {
            let value = HeaderValue::try_from(content_type)
                .map_err(|_| Error::invalid_input("content type is not a valid header value"))?;
            headers.insert(CONTENT_TYPE, value);
        }
        headers.insert(ADD_RANDOM_SUFFIX, flag(self.add_random_suffix));
        headers.insert(ALLOW_OVERWRITE, flag(self.allow_overwrite));
        if let Some(max_age) = self.cache_control_max_age {
            headers.insert(CACHE_CONTROL_MAX_AGE, HeaderValue::from(max_age.as_secs()));
        }
        headers.insert(ACCESS, HeaderValue::from_static(self.access.as_str()));
        Ok(headers)
    }
}

fn flag(value: bool) -> HeaderValue {
    HeaderValue::from_static(if value { "1" } else { "0" })
}

/// Implements `IntoFuture` for request builders by boxing `send()`, so the
/// future type is nameable and stays `Send + 'static`.
macro_rules! into_future {
    ($($request:ty => $output:ty),* $(,)?) => {$(
        impl std::future::IntoFuture for $request {
            type Output = crate::Result<$output>;
            type IntoFuture = vercel_core::token::BoxFuture<'static, crate::Result<$output>>;

            fn into_future(self) -> Self::IntoFuture {
                Box::pin(self.send())
            }
        }
    )*};
}

into_future!(
    PutRequest => crate::PutBlob,
    PutFileRequest => crate::PutBlob,
    PutStreamRequest => crate::PutBlob,
    HeadRequest => crate::HeadBlob,
    ListRequest => crate::ListPage,
    DeleteRequest => (),
    CopyRequest => crate::PutBlob,
    CreateFolderRequest => crate::Folder,
    GetRequest => crate::GetBlob,
    CreateMultipartUploadRequest => crate::MultipartUpload,
    UploadPartRequest => crate::Part,
    CompleteMultipartUploadRequest => crate::PutBlob,
);

/// One schema for async upload setters and their blocking forwards.
macro_rules! put_option_setters {
    () => { crate::ops::put_option_setters!(@schema direct); };
    (forward) => { crate::ops::put_option_setters!(@schema forward); };
    (@schema $mode:ident) => {
        crate::ops::put_option_setters!(@setter $mode;
            /// Who can read the blob (default [`Access::Public`](crate::Access::Public)).
            fn access(access: crate::Access) => options.access = access);
        crate::ops::put_option_setters!(@setter $mode;
            /// The stored content type. By default the service infers it from the
            /// pathname's extension.
            fn content_type(content_type: impl Into<String>) => options.content_type = Some(content_type.into()));
        crate::ops::put_option_setters!(@setter $mode;
            /// Appends a random suffix to the pathname so uploads never collide
            /// (default `false`).
            fn add_random_suffix(add_random_suffix: bool) => options.add_random_suffix = add_random_suffix);
        crate::ops::put_option_setters!(@setter $mode;
            /// Replaces an existing blob at the pathname instead of failing
            /// (default `false`).
            fn allow_overwrite(allow_overwrite: bool) => options.allow_overwrite = allow_overwrite);
        crate::ops::put_option_setters!(@setter $mode;
            /// How long browsers and the CDN may cache the blob, in whole seconds
            /// (the service default is one month).
            fn cache_control_max_age(max_age: std::time::Duration) => options.cache_control_max_age = Some(max_age));
        crate::ops::put_option_setters!(@setter $mode;
            /// Overrides the client's per-request timeout for this operation. For
            /// a resumed upload, it is the default for later part and completion
            /// requests. See [timeout scopes](crate::BlobClientBuilder::timeout)
            /// for retries, inactivity, multipart and lookup behavior.
            fn timeout(timeout: std::time::Duration) => timeout = Some(timeout));
    };
    (@setter direct; $(#[$doc:meta])* fn $setter:ident($arg:ident: $ty:ty)
        => $($field:ident).+ = $value:expr) => {
        $(#[$doc])*
        pub fn $setter(mut self, $arg: $ty) -> Self {
            self.$($field).+ = $value;
            self
        }
    };
    (@setter forward; $(#[$doc:meta])* fn $setter:ident($arg:ident: $ty:ty)
        => $($field:ident).+ = $value:expr) => {
        $(#[$doc])*
        pub fn $setter(self, $arg: $ty) -> Self {
            Self { inner: self.inner.$setter($arg), rt: self.rt }
        }
    };
}
pub(crate) use put_option_setters;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_headers_match_other_sdks() {
        let headers = PutOptions::default().headers().unwrap();
        assert_eq!(headers["x-add-random-suffix"], "0");
        assert_eq!(headers["x-allow-overwrite"], "0");
        assert_eq!(headers["x-vercel-blob-access"], "public");
        assert!(headers.get("x-content-type").is_none());
        assert!(headers.get("x-cache-control-max-age").is_none());

        let headers = PutOptions {
            access: Access::Private,
            content_type: Some("text/csv".into()),
            add_random_suffix: true,
            allow_overwrite: true,
            cache_control_max_age: Some(Duration::from_secs(60)),
        }
        .headers()
        .unwrap();
        assert_eq!(headers["x-content-type"], "text/csv");
        assert_eq!(headers["x-add-random-suffix"], "1");
        assert_eq!(headers["x-allow-overwrite"], "1");
        assert_eq!(headers["x-cache-control-max-age"], "60");
        assert_eq!(headers["x-vercel-blob-access"], "private");
    }

    #[test]
    fn rejects_header_injection() {
        let options = PutOptions {
            content_type: Some("text/plain\r\nx-evil: 1".into()),
            ..PutOptions::default()
        };
        assert!(matches!(options.headers(), Err(Error::InvalidInput(_))));
    }
}
