//! The engine directly: evaluate flags by key, with untyped bulk evaluation
//! and the datafile's metadata.
//!
//! ```sh
//! FLAGS=vf_server_... cargo run -p vercel-flags-core --example evaluate
//! ```

use serde_json::json;
use vercel_flags_core::FlagsClient;

#[tokio::main]
async fn main() -> vercel_flags_core::Result<()> {
    let client = FlagsClient::from_env()?;
    client.initialize().await?;

    let datafile = client.datafile().await?;
    println!(
        "project {} ({}), revision {:?}, {} flags",
        datafile.project_id(),
        datafile.environment(),
        datafile.revision(),
        datafile.keys().count()
    );

    let entities = json!({ "user": { "id": "ada" } });
    let sale = client
        .evaluate("summer-sale", false)
        .entities(&entities)
        .await;
    println!("summer-sale={} ({})", sale.value(), sale.reason());

    let all = client
        .bulk_evaluate(datafile.keys().map(|key| (key.to_owned(), json!(null))))
        .entities(&entities)
        .await;
    for (key, evaluation) in all {
        println!("{key}={} ({})", evaluation.value(), evaluation.reason());
    }

    client.shutdown().await;
    Ok(())
}
