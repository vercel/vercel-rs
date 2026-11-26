//! The Vercel Blob SDK: object storage for files and media.
//!
//! <div class="warning">
//!
//! **Experimental alpha.** This SDK is in early development and is published
//! only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
//! alpha, may change the API or behaviour incompatibly, and it is not yet
//! recommended for production use. Cargo can update between alpha releases, so
//! pin an exact version (`=0.1.0-alpha.N`) and read the
//! [release notes](https://github.com/vercel/vercel-rs/releases) before
//! upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).
//!
//! </div>
//!
//! Async on tokio, with an optional synchronous API (`vercel_blob::blocking`,
//! feature `blocking`). Behaviour (endpoints,
//! headers, retries, defaults and error codes) matches Vercel's other Blob
//! SDKs; the interface is idiomatic Rust: one cloneable [`BlobClient`],
//! request builders finished with `.send().await` (or just `.await`), typed
//! results and one [`enum@Error`] enum.
//!
//! ```no_run
//! # async fn run() -> vercel_blob::Result<()> {
//! use vercel_blob::vercel_core::Context;
//! use vercel_blob::{Access, BlobClient};
//!
//! // One context per app, shared by every SDK client: the environment
//! // (BLOB_READ_WRITE_TOKEN) and the connection pool.
//! let ctx = Context::from_env()?;
//! let client = BlobClient::new(&ctx)?;
//!
//! let put = client
//!     .put("avatars/ada.png", std::fs::read("ada.png").unwrap_or_default())
//!     .access(Access::Private)
//!     .allow_overwrite(true)
//!     .send()
//!     .await?;
//!
//! // Results convert into `BlobRef`; private access is read from the URL.
//! let avatar = client.get(&put).await?;
//! let bytes = avatar.bytes().await?;
//!
//! // Every blob under a prefix, fetching pages as needed (or `.pages()`).
//! let mut blobs = client.list().prefix("avatars/").blobs();
//! while let Some(item) = blobs.next_blob().await {
//!     let item = item?;
//!     println!("{} ({} bytes)", item.pathname, item.size);
//! }
//!
//! client.delete([&put]).await?;
//! # drop(bytes);
//! # Ok(()) }
//! ```
//!
//! # Examples
//!
//! [Runnable programs](https://github.com/vercel/vercel-rs/tree/main/crates/vercel-blob/examples),
//! each small and focused. From a clone of the repository, run
//! `cargo run -p vercel-blob --example <name>` with `BLOB_READ_WRITE_TOKEN`
//! set; they clean up what they create.
//!
//! | Example | Shows |
//! |---|---|
//! | `quickstart` | put, head, get, list, delete, matching errors |
//! | `upload_options` | content type, caching, overwrite, random suffix, copy, folders |
//! | `list` | pagination with `pages()`, folder-style listing |
//! | `private` | private blobs, fresh reads, conditional (`ETag`) reads, streaming to a file |
//! | `files` | uploading files and streams, saving downloads to disk |
//! | `multipart` | multipart for in-memory bodies, manual parts, resuming |
//! | `configure` | explicit tokens, timeouts, retries, a shared context and pool, token providers |
//! | `oidc` | a Vercel OIDC token and `BLOB_STORE_ID` instead of a read-write token, per request |
//! | `blocking` | the synchronous API (`--features blocking`) |
//! | `sync` | a complete program: mirror a directory with concurrent tasks |
//!
//! # Layout
//!
//! - The crate root holds everything you name: the client and its builder,
//!   inputs ([`BlobRef`], [`Body`], [`Access`], [`ListMode`]), results
//!   ([`PutBlob`], [`HeadBlob`], [`GetBlob`], [`ListPage`], ...), streams and
//!   the error type.
//! - [`ops`] holds the request builders that client methods return; you rarely
//!   name them.
//! - `blocking` (feature `blocking`) mirrors the client with the same names and
//!   a synchronous `.send()`.
//!
//! # Large uploads
//!
//! [`BlobClient::put_file`] and [`BlobClient::put_stream`] upload without
//! holding the body in memory, as one streamed request by default. A file is
//! retried by reopening it; a stream cannot be replayed, so it is not retried.
//! `.multipart(true)` (on these and on `put`) sends 8 MiB parts, 8 at a time,
//! each retried on its own; drive parts yourself with
//! [`BlobClient::create_multipart_upload`]. [`GetBlob::save_to`] streams a
//! download to disk.
//!
//! Every upload can report [`UploadProgress`] with `.on_progress(..)`.
//! Results carry a `download_url` that makes browsers save the file;
//! [`download_url()`] builds one from a stored URL.
//!
//! Timeouts apply to each HTTP request attempt, not a whole operation. Uploads
//! and downloads are bounded by inactivity, so a steady large transfer can
//! outlast them; see [`BlobClientBuilder::timeout`].
//!
//! # Configuration
//!
//! [`BlobClient::builder`] sets the token, timeout, retry policy and API URL,
//! and the [`vercel_core::Context`] the client shares with the app's other SDK
//! clients: its environment snapshot and connection pool (TLS roots, an
//! existing `reqwest::Client`). Unset options come from the environment like
//! the other SDKs:
//! `BLOB_STORE_ID` (with the context's Vercel OIDC token),
//! `BLOB_READ_WRITE_TOKEN` / `VERCEL_BLOB_READ_WRITE_TOKEN`,
//! `VERCEL_BLOB_API_URL`, `VERCEL_BLOB_RETRIES`,
//! `VERCEL_BLOB_API_VERSION_OVERRIDE`,
//! `VERCEL_BLOB_PROXY_THROUGH_ALTERNATIVE_API` and
//! `VERCEL_BLOB_USE_X_CONTENT_LENGTH`.
//!
//! With `BLOB_STORE_ID`, requests authenticate with the context's OIDC
//! token (falling back to the read-write token). Inside a request, use the
//! client's copy for the request's context,
//! `client.with_context(&ctx.with_headers(&headers))`, so its
//! `x-vercel-oidc-token` is used. Other credentials, fixed or fetched before
//! every attempt, are given with [`BlobClientBuilder::credentials`]; see
//! [`credentials`].
//!
//! # Retries
//!
//! API calls (including each multipart part) are retried up to 10 times with
//! capped exponential backoff on transport failures and the `unknown_error`,
//! `service_unavailable` and `internal_server_error` codes. Downloads
//! ([`BlobClient::get`]) are not retried.
//!
//! # Features
//!
//! | Feature | Default | Effect |
//! |---|---|---|
//! | `rustls-aws-lc-rs`, `native-roots`, `webpki-roots` | yes | TLS (see `vercel-core`) |
//! | `compression` | yes | decode gzip, deflate and brotli responses; the CDN brotli-encodes compressible blobs |
//! | `blocking` | | the synchronous `vercel_blob::blocking` API |
//! | `rustls-ring`, `http2`, `hickory-dns`, `system-proxy` | | forwarded to `vercel-core` |
//!
//! No feature links a system library, so applications can ship static musl
//! binaries.
#![cfg_attr(docsrs, feature(doc_cfg))]

mod blob_ref;
#[cfg(feature = "blocking")]
pub mod blocking;
mod body;
mod client;
pub mod credentials;
mod download;
mod error;
mod idle;
mod multipart;
pub mod ops;
mod pages;
mod pathname;
mod progress;
mod request;
mod timefmt;
mod types;
mod upload;

pub use blob_ref::{BlobRef, download_url};
pub use body::Body;
pub use client::{BlobClient, BlobClientBuilder};
pub use download::{BodyStream, GetBlob};
pub use error::{Error, Result};
pub use multipart::MultipartUpload;
pub use pages::{ListBlobs, ListPages};
pub use progress::UploadProgress;
pub use types::{
    Access, Folder, HeadBlob, HeadBlobHeaders, ListBlob, ListMode, ListPage, Part, PutBlob,
};

/// URLs accepted by [`BlobRef`] (re-exported from `url` via reqwest).
pub use reqwest::Url;
/// Re-exported for building tokens, token providers, TLS settings and retry
/// policies passed to [`BlobClientBuilder`].
pub use vercel_core::{self, ApiError, RetryPolicy, TlsConfig, Token, TokenProvider};

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
