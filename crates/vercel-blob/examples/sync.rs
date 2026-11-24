//! Mirror a local directory into a private Blob store's prefix: a complete
//! small program that shares one client across concurrent tasks.
//!
//! Uploads new and changed files, optionally deletes remote blobs with no
//! local file (`--prune`), and checks every file byte for byte. A file whose
//! size matches its blob is downloaded and compared, because equal sizes do
//! not mean equal content (`hello` vs `jello`); a production tool would
//! compare a stored content hash instead.
//!
//! Private stores only: comparing needs the current bytes, and only private
//! stores can bypass the CDN cache (`use_cache(false)`). A public store's CDN
//! may still serve the previous version right after an overwrite.
//!
//! ```sh
//! BLOB_READ_WRITE_TOKEN=vercel_blob_rw_... \
//!   cargo run -p vercel-blob --example sync -- ./backups backups/site [--prune]
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use tokio::task::JoinSet;
use vercel_blob::vercel_core::Context;
use vercel_blob::{Access, BlobClient, ListBlob};

type Error = Box<dyn std::error::Error + Send + Sync>;

/// Files processed at once.
const CONCURRENCY: usize = 8;

#[tokio::main]
async fn main() -> Result<(), Error> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [dir, prefix, flags @ ..] = args.as_slice() else {
        return Err("usage: sync <dir> <prefix> [--prune]".into());
    };
    let prefix = format!("{}/", prefix.trim_end_matches('/'));
    let access = Access::Private;

    // The client is cheap to clone, so every task gets its own handle.
    let ctx = Context::from_env()?; // once, shared by every SDK client
    let client = BlobClient::new(&ctx)?;

    // 1. What is local, what is remote?
    let local = local_files(Path::new(dir))?;
    let remote = remote_blobs(&client, &prefix).await?;
    println!("{} local files, {} remote blobs", local.len(), remote.len());

    // 2. Bring each file up to date: skip it if the stored bytes already
    //    match, otherwise upload it and read it back.
    let mut tasks: JoinSet<Result<bool, Error>> = JoinSet::new();
    let mut uploaded = 0;
    for (name, path) in &local {
        // At most CONCURRENCY files at once: wait for one before the next.
        if tasks.len() >= CONCURRENCY
            && let Some(result) = tasks.join_next().await
            && result??
        {
            uploaded += 1;
        }
        let (client, path) = (client.clone(), path.clone());
        let pathname = format!("{prefix}{name}");
        let remote_size = remote.get(name).map(|blob| blob.size);
        tasks.spawn(async move {
            let bytes = tokio::fs::read(&path).await?;
            if remote_size == Some(bytes.len() as u64)
                && read_stored(&client, &pathname, access).await? == bytes
            {
                return Ok(false); // unchanged
            }
            client
                .put(&pathname, bytes.clone())
                .access(access)
                .allow_overwrite(true)
                .send()
                .await?;
            if read_stored(&client, &pathname, access).await? != bytes {
                return Err(format!("{pathname}: content differs after upload").into());
            }
            println!("  put {pathname}");
            Ok(true)
        });
    }
    while let Some(result) = tasks.join_next().await {
        if result?? {
            uploaded += 1;
        }
    }

    // 3. Delete remote blobs that no longer exist locally, in one request.
    let stale: Vec<&ListBlob> = remote
        .iter()
        .filter(|(name, _)| !local.contains_key(*name))
        .map(|(_, blob)| blob)
        .collect();
    if flags.iter().any(|f| f == "--prune") && !stale.is_empty() {
        client.delete(stale.iter().copied()).send().await?;
        println!("  deleted {} stale blobs", stale.len());
    }

    println!(
        "synced: {uploaded} uploaded, {} unchanged",
        local.len() - uploaded
    );
    Ok(())
}

/// The stored bytes. `use_cache(false)` skips cached copies, so a read right
/// after an overwrite returns the new bytes.
async fn read_stored(
    client: &BlobClient,
    pathname: &str,
    access: Access,
) -> Result<Vec<u8>, Error> {
    let download = client
        .get(pathname)
        .access(access)
        .use_cache(false)
        .send()
        .await?;
    Ok(download.bytes().await?.to_vec())
}

/// Remote files under `prefix`, keyed by their path relative to it.
async fn remote_blobs(
    client: &BlobClient,
    prefix: &str,
) -> Result<BTreeMap<String, ListBlob>, Error> {
    let mut blobs = BTreeMap::new();
    let mut pages = client.list().prefix(prefix).pages();
    while let Some(page) = pages.next_page().await {
        // Folder markers (`dir/`) are not files: never upload or prune them.
        for blob in page?
            .blobs
            .into_iter()
            .filter(|b| !b.pathname.ends_with('/'))
        {
            let name = blob
                .pathname
                .strip_prefix(prefix)
                .unwrap_or(&blob.pathname)
                .to_owned();
            blobs.insert(name, blob);
        }
    }
    Ok(blobs)
}

/// Files under `root`, keyed by their `/`-separated relative path. Symlinks
/// are skipped: following a link to an ancestor would walk forever.
fn local_files(root: &Path) -> Result<BTreeMap<String, PathBuf>, Error> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let file_type = entry.file_type()?; // does not follow symlinks
            if file_type.is_dir() {
                dirs.push(entry.path());
            } else if file_type.is_file() {
                let path = entry.path();
                // Join components with `/` (not the OS separator) for pathnames.
                let relative: Vec<_> = path
                    .strip_prefix(root)?
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect();
                files.insert(relative.join("/"), path);
            }
        }
    }
    Ok(files)
}
