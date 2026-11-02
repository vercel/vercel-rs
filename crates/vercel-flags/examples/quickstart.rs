//! A tour against your project's Vercel Flags: declare flags once, evaluate
//! them per request.
//!
//! Create the flags in your project, then run with an SDK key (or, in a
//! linked project, after `vercel env pull` for an OIDC token):
//!
//! ```sh
//! vercel flags create summer-sale
//! vercel flags create checkout --kind string --variant classic --variant one-page
//! FLAGS=vf_server_... cargo run -p vercel-flags --example quickstart
//! ```

use serde::{Deserialize, Serialize};
use serde_json::json;
use vercel_flags::{Flag, Source};

/// Declared once: key, type and default.
const SUMMER_SALE: Flag<bool> = Flag::builder("summer-sale")
    .description("Show the summer sale banner")
    .default_value(false);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Checkout {
    Classic,
    OnePage,
}

const CHECKOUT: Flag<Checkout> = Flag::builder("checkout")
    .options(&[
        (Checkout::Classic, "Classic"),
        (Checkout::OnePage, "One page"),
    ])
    .default_value(Checkout::Classic);

#[tokio::main]
async fn main() -> vercel_flags::Result<()> {
    // FLAGS (an SDK key), else the deployment's Vercel OIDC token. No I/O yet.
    let source = Source::from_env()?;
    // Optional: load definitions now, so a bad credential shows up here.
    source.initialize().await?;

    for user in ["ada", "grace", "linus"] {
        // One evaluator per request: every read sees the same definitions.
        // In a web handler, also pass the request's headers: `.headers(&headers)`.
        let flags = source
            .evaluator()
            .entities(&json!({ "user": { "id": user } }))
            .await;
        let sale = flags.evaluate(&SUMMER_SALE).await;
        let checkout = flags.evaluate(&CHECKOUT).await;
        println!(
            "{user}: summer-sale={} ({}), checkout={:?} ({})",
            sale.value(),
            sale.reason(),
            checkout.value(),
            checkout.reason()
        );
    }

    // Sends pending usage reports before the program exits.
    source.shutdown().await;
    Ok(())
}
