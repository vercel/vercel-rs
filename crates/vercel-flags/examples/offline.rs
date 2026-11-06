//! Flags without a network: an embedded datafile (as written by
//! `vercel flags datafile --json`), rules over entities, a local flag decided
//! in code, and a test evaluator. Runs anywhere:
//!
//! ```sh
//! cargo run -p vercel-flags --example offline
//! ```

use serde::{Deserialize, Serialize};
use serde_json::json;
use vercel_flags::core::Datafile;
use vercel_flags::{Evaluator, Flag, Local, Source};

const SUMMER_SALE: Flag<bool> = Flag::new("summer-sale", false);
const MAX_ITEMS: Flag<u32> = Flag::new("max-items", 10);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Checkout {
    Classic,
    OnePage,
}

const CHECKOUT: Flag<Checkout> = Flag::new("checkout", Checkout::Classic);

/// The evaluation context: what targeting rules (and local flags) see.
#[derive(Serialize, Deserialize)]
struct Entities {
    user: User,
}

#[derive(Serialize, Deserialize)]
struct User {
    id: String,
    plan: String,
    email: String,
}

/// Decided in code: no provider involved.
const NEW_NAV: Flag<bool, Local<Entities>> = Flag::builder("new-nav")
    .decide(|e: &Entities| e.user.email.ends_with("@example.com"))
    .default_value(false);

#[tokio::main]
async fn main() -> vercel_flags::Result<()> {
    let datafile = Datafile::from_json(include_bytes!("datafile.json"))?;
    let source = Source::vercel()
        .sdk_key("vf_server_offline") // never sent: the source is offline
        .datafile(datafile)
        .offline()
        .build()?;

    for (id, plan, email) in [
        ("u1", "pro", "ada@example.com"),
        ("u2", "free", "grace@example.org"),
    ] {
        let entities = Entities {
            user: User {
                id: id.into(),
                plan: plan.into(),
                email: email.into(),
            },
        };
        let flags = source.evaluator().entities(&entities).await;
        let (sale, checkout, limit, nav) = flags
            .get_all((&SUMMER_SALE, &CHECKOUT, &MAX_ITEMS, &NEW_NAV))
            .await;
        println!(
            "{id} ({plan}): sale={sale} checkout={checkout:?} max-items={limit} new-nav={nav}"
        );
    }

    // Code that takes an `&Evaluator` is tested with fixed values.
    let fixed = Evaluator::builder().value(&SUMMER_SALE, true).build();
    println!("test evaluator: sale={}", fixed.get(&SUMMER_SALE).await);

    println!(
        "{}",
        json!({ "summer-sale": SUMMER_SALE.definition().default_value })
    );
    Ok(())
}
