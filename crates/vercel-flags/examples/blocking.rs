//! The synchronous API, for CLIs and scripts without an async runtime.
//!
//! ```sh
//! FLAGS=vf_server_... cargo run -p vercel-flags --example blocking --features blocking
//! ```

use serde_json::json;
use vercel_flags::Flag;
use vercel_flags::blocking::Source;

const SUMMER_SALE: Flag<bool> = Flag::new("summer-sale", false);

fn main() -> vercel_flags::Result<()> {
    let source = Source::from_env()?;
    source.initialize()?;
    let flags = source
        .evaluator()
        .entities(&json!({ "user": { "id": "ada" } }))
        .send();
    let sale = flags.evaluate(&SUMMER_SALE);
    println!("summer-sale={} ({})", sale.value(), sale.reason());
    source.shutdown(); // sends pending usage reports
    Ok(())
}
