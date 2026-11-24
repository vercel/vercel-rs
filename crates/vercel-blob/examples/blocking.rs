//! The synchronous API, for scripts and CLIs without an async runtime.
//!
//! ```sh
//! BLOB_READ_WRITE_TOKEN=vercel_blob_rw_... \
//!   cargo run -p vercel-blob --features blocking --example blocking
//! ```

use std::io::Read;

use vercel_blob::blocking::BlobClient;
use vercel_blob::vercel_core::blocking::Context;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Same names and builders as the async API; `send()` returns the result.
    let ctx = Context::from_env()?;
    let client = BlobClient::new(&ctx)?;

    let uploaded = client
        .put("examples/blocking/todo.txt", "1. write Rust\n2. ship it\n")
        .add_random_suffix(true) // a fresh pathname each run
        .send()?;
    println!("uploaded {}", uploaded.url);

    // Downloads implement `std::io::Read`.
    let mut text = String::new();
    client.get(&uploaded).send()?.read_to_string(&mut text)?;
    print!("{text}");

    // Pagination is an iterator.
    for page in client.list().prefix("examples/blocking/").pages() {
        for blob in page?.blobs {
            println!("listed {}", blob.pathname);
        }
    }

    client.delete([&uploaded]).send()?;
    Ok(())
}
