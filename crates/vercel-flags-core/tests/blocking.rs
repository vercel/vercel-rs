//! The blocking client mirrors the async one on its own runtime thread.
#![cfg(feature = "blocking")]
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

mod support;

use std::time::Duration;

use serde_json::json;
use support::{MockServer, Reply, SDK_KEY, datafile_json, sale};
use vercel_flags_core::blocking::FlagsClient;
use vercel_flags_core::{Reason, RetryPolicy};

// @lat: [[tests#vercel-flags-core#Blocking client mirrors the async API]]
#[test]
fn blocking_client_mirrors_the_async_api() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = runtime.block_on(MockServer::start(|request| match request.path.as_str() {
        "/v1/datafile" => Reply::Json(200, datafile_json(1, 1, sale(true))),
        _ => Reply::Status(200, vec![]),
    }));
    let client = FlagsClient::builder()
        .sdk_key(SDK_KEY)
        .api_url(server.url())
        .version_headers(false)
        .retry(RetryPolicy::new(1).with_backoff(Duration::from_millis(1), Duration::from_millis(1)))
        .build()
        .unwrap();

    let sale = client
        .evaluate("summer-sale", false)
        .entities(&json!({}))
        .send();
    assert_eq!((*sale.value(), sale.reason()), (true, Reason::Paused));
    let all = client
        .bulk_evaluate([("summer-sale", json!(false)), ("missing", json!(7))])
        .send();
    assert_eq!(all["summer-sale"].value(), &json!(true));
    assert_eq!(all["missing"].value(), &json!(7));
    let snapshot = client.snapshot().send();
    assert!(*snapshot.evaluate("summer-sale", false, &json!({})).value());
    assert_eq!(client.datafile().unwrap().project_id(), "prj_test");

    // From inside an async runtime too: the work runs on the client's thread.
    let inner = client.clone();
    let value = runtime.block_on(async move {
        tokio::task::spawn_blocking(move || *inner.evaluate("summer-sale", false).send().value())
            .await
            .unwrap()
    });
    assert!(value);
    client.shutdown();
    drop(client);
}
