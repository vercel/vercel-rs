//! Flags of two projects: each source is a value, and each flag records its
//! source in its type, so reading one from the wrong source does not compile.
//!
//! ```sh
//! cargo run -p vercel-flags --example sources
//! ```

use serde_json::json;
use vercel_flags::core::Datafile;
use vercel_flags::{Flag, Source, SourceMarker};

/// Names the marketing project's source; the type holds no data.
struct Marketing;
impl SourceMarker for Marketing {}

const SUMMER_SALE: Flag<bool> = Flag::new("summer-sale", false);
const HERO_BANNER: Flag<bool, Marketing> = Flag::new("hero-banner", false);

fn datafile(project: &str, key: &str) -> vercel_flags::Result<Datafile> {
    Ok(Datafile::from_value(json!({
        "projectId": project,
        "environment": "production",
        "definitions": { key: { "variants": [false, true], "environments": { "production": 1 } } }
    }))?)
}

#[tokio::main]
async fn main() -> vercel_flags::Result<()> {
    // With credentials: `Source::from_env()?` and
    // `Source::vercel().project("prj_marketing").build()?`.
    let shop_source: Source = Source::vercel()
        .sdk_key("vf_server_offline")
        .datafile(datafile("prj_shop", "summer-sale")?)
        .offline()
        .build()?;
    let marketing_source: Source<Marketing> = Source::vercel()
        .sdk_key("vf_server_offline")
        .datafile(datafile("prj_marketing", "hero-banner")?)
        .offline()
        .build()?;

    let shop_flags = shop_source.evaluator().await;
    let marketing_flags = marketing_source.evaluator().await;
    println!("summer-sale={}", shop_flags.get(&SUMMER_SALE).await);
    println!("hero-banner={}", marketing_flags.get(&HERO_BANNER).await);
    // shop_flags.get(&HERO_BANNER)  // error: `Flag<bool, Marketing>` is not a flag of this source
    Ok(())
}
