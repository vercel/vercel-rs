//! Authenticating with a Vercel OIDC token instead of a read-write token. For
//! a store connected to the project, `BLOB_STORE_ID` and the deployment's
//! OIDC token are all a client needs.
//!
//! On Vercel the token comes with each request (see the handler below).
//! Locally, `vercel env pull` writes `VERCEL_OIDC_TOKEN`, or pass one
//! explicitly; `BLOB_STORE_ID` is the store's id (`vercel blob list-stores`):
//!
//! ```sh
//! BLOB_STORE_ID=store_... VERCEL_OIDC_TOKEN=$(vercel project token <project>) \
//!   cargo run -p vercel-blob --example oidc
//! ```

use http::HeaderMap;
use vercel_blob::vercel_core::Context;
use vercel_blob::{Access, BlobClient};

#[tokio::main]
async fn main() -> vercel_blob::Result<()> {
    // Built once at start-up and kept in the app's state. With BLOB_STORE_ID
    // set, requests use the context's OIDC token; no read-write token is
    // needed.
    let ctx = Context::from_env()?;
    let blob = BlobClient::new(&ctx)?;

    let put = blob
        .put("examples/oidc/hello.txt", "hello over OIDC")
        .access(Access::Private)
        .add_random_suffix(true) // a fresh pathname each run
        .send()
        .await?;
    println!("uploaded {}", put.pathname);

    // In a request handler the token comes with the request instead: use the
    // client's copy for the request's context. Here, the request has none of
    // its own, so the environment's token is used.
    let request_headers = HeaderMap::new();
    let text = handle(&blob, &ctx, &request_headers, &put.pathname).await?;
    println!("read {text:?}");

    blob.delete([&put]).send().await?;
    Ok(())
}

/// What a request handler on Vercel does: Vercel adds the deployment's OIDC
/// token to each request as `x-vercel-oidc-token`.
async fn handle(
    blob: &BlobClient,
    ctx: &Context,
    request_headers: &HeaderMap,
    pathname: &str,
) -> vercel_blob::Result<String> {
    let blob = blob.with_context(&ctx.with_headers(request_headers));
    let got = blob.get(pathname).access(Access::Private).send().await?;
    Ok(String::from_utf8_lossy(&got.bytes().await?).into_owned())
}
