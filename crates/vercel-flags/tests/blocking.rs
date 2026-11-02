//! The blocking Flags SDK mirrors the async one.
#![cfg(feature = "blocking")]
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

use serde_json::json;
use vercel_flags::blocking::Source;
use vercel_flags::core::{Datafile, blocking::FlagsClient};
use vercel_flags::{Flag, Reason};

const SUMMER_SALE: Flag<bool> = Flag::new("summer-sale", false);

// @lat: [[tests#vercel-flags#Blocking SDK mirrors the async API]]
#[test]
fn blocking_sdk_mirrors_the_async_api() {
    let datafile = Datafile::from_value(json!({
        "projectId": "prj_shop",
        "environment": "production",
        "definitions": { "summer-sale": { "variants": [false, true], "environments": { "production": 1 } } }
    }))
    .unwrap();
    let client = FlagsClient::builder()
        .sdk_key("vf_server_test")
        .datafile(datafile)
        .offline()
        .build()
        .unwrap();
    let source: Source = Source::from_client(client);
    let flags = source.evaluator().entities(&json!({})).send();
    assert!(flags.get(&SUMMER_SALE));
    assert_eq!(flags.evaluate(&SUMMER_SALE).reason(), Reason::Paused);
    let (sale,) = flags.get_all((&SUMMER_SALE,));
    assert!(sale);
    flags.flush();
    source.shutdown();
}
