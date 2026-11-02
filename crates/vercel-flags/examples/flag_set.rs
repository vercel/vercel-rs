//! `#[derive(FlagSet)]`: the flags a page reads, loaded in one call.
//!
//! ```sh
//! cargo run -p vercel-flags --example flag_set --features derive
//! ```

use serde_json::json;
use vercel_flags::core::Datafile;
use vercel_flags::{Flag, FlagSet, Source};

const SUMMER_SALE: Flag<bool> = Flag::new("summer-sale", false);

#[derive(Debug, FlagSet)]
struct PageFlags {
    /// A flag declared elsewhere.
    #[flag(SUMMER_SALE)]
    summer_sale: bool,
    /// Declared inline; the key is the field name in kebab-case.
    #[flag(default = 10, description = "Items per page")]
    max_items: u32,
    /// A non-`const` default.
    #[flag(key = "theme", default = "light".to_owned())]
    theme: String,
}

#[tokio::main]
async fn main() -> vercel_flags::Result<()> {
    let source = Source::vercel()
        .sdk_key("vf_server_offline")
        .datafile(Datafile::from_json(include_bytes!("datafile.json"))?)
        .offline()
        .build()?;
    let flags = source
        .evaluator()
        .entities(&json!({ "user": { "plan": "pro" } }))
        .await;
    let page: PageFlags = flags.load().await;
    println!("{page:?}");
    println!("defaults: {:?}", PageFlags::default());
    println!("keys: {:?}", PageFlags::keys());
    Ok(())
}
