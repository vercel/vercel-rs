//! The synchronous API, for scripts and CLIs without an async runtime.
//!
//! ```sh
//! cargo run -p vercel-drives --features blocking --example manage_blocking
//! ```

use vercel_drives::blocking::DriveClient;
use vercel_drives::vercel_core::blocking::Context;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Same names and builders as the async API; `send()` returns the result.
    let drives = DriveClient::new(&Context::from_env()?)?;

    let cache = drives.get_or_create("examples-manage-blocking").send()?;
    println!("{} (created: {})", cache.drive.name, cache.created);

    // Pagination is an iterator.
    for page in drives.list().name_prefix("examples-").pages() {
        for drive in page?.drives {
            println!("listed {}", drive.name);
        }
    }

    drives.delete(&cache.drive.name).send()?;
    Ok(())
}
