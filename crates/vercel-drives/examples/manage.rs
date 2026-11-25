//! A tour: get or create a Drive, fork it, list Drives and delete the fork.
//!
//! ```sh
//! vercel link && vercel env pull   # or VERCEL_TOKEN, VERCEL_TEAM_ID, VERCEL_PROJECT_ID
//! cargo run -p vercel-drives --example manage
//! ```

use std::time::{SystemTime, UNIX_EPOCH};

use vercel_drives::vercel_core::Context;
use vercel_drives::{DriveClient, SortBy, SortOrder};

#[tokio::main]
async fn main() -> vercel_drives::Result<()> {
    let ctx = Context::from_env()?; // once, shared by every SDK client
    let drives = DriveClient::new(&ctx)?;

    // Every operation is a builder: set options, then `.send().await` (or
    // just `.await`).
    let source = drives
        .get_or_create("examples-manage")
        .max_size_bytes(1 << 30)
        .send()
        .await?;
    let source = source.drive;
    println!("{} is in {}", source.name, source.region);

    // A fresh fork name each run.
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let fork_name = format!("examples-manage-{millis}");
    let fork = match drives.fork(&source.name, &fork_name).await {
        Ok(fork) => fork,
        // A Drive that was never mounted has no committed data to fork.
        Err(err) if err.code() == Some("drive_not_initialized") => {
            println!(
                "{} has no data yet; mount it in a sandbox first",
                source.name
            );
            return Ok(());
        }
        Err(err) => return Err(err),
    };
    println!("forked {} from {:?}", fork.name, fork.parent_drive_id);

    let mut pages = drives
        .list()
        .name_prefix("examples-manage")
        .sort(SortBy::Name, SortOrder::Asc)
        .pages();
    while let Some(page) = pages.next_page().await {
        for drive in page?.drives {
            println!("listed {} ({} bytes max)", drive.name, drive.max_size_bytes);
        }
    }

    drives.delete(&fork.name).await?;
    println!("deleted {}", fork.name);
    Ok(())
}
