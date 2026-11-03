//! Configuring the lookup chain: a token file, project overrides, no
//! CLI-login refresh, a shared connection pool, and errors that say what to
//! do.
//!
//! ```sh
//! VERCEL_OIDC_TOKEN_FILE=/path/to/token cargo run -p vercel-oidc --example configure
//! ```

use std::time::Duration;

use vercel_oidc::{Claims, OidcClient};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The header and environment variables the chain reads, in order.
    println!(
        "reads {}, {} and {}",
        OidcClient::HEADER,
        OidcClient::TOKEN_FILE_VAR,
        OidcClient::ENV_VAR
    );

    // One snapshot of the environment, taken at start-up and shared by every
    // SDK client. Deployed code: never mint from a CLI login. (Building
    // without the `local-refresh` feature removes that code entirely.)
    let env = vercel_core::env::Env::from_process();
    let deployed = OidcClient::builder()
        .env(env.clone())
        .without_local_refresh()
        .build()?;

    // A token file elsewhere than `$VERCEL_OIDC_TOKEN_FILE`, and tokens that
    // must stay valid for at least five minutes.
    let custom_file = OidcClient::builder()
        .token_file("/run/secrets/vercel-oidc-token")
        .expiration_buffer(Duration::from_secs(5 * 60))
        .without_local_refresh()
        .build()?;

    // Local development: mint for a named project (no `vercel link` needed),
    // reusing an existing connection pool.
    let local = OidcClient::builder()
        .project("my-project")
        .team("my-team")
        .http_client(vercel_core::http::build_client()?)
        .build()?;

    for (name, oidc) in [
        ("deployed", deployed),
        ("custom file", custom_file),
        ("local", local),
    ] {
        match oidc.token().await {
            Ok(token) => println!(
                "{name}: a token for {}",
                Claims::decode(&token)?.project_id().unwrap_or("-")
            ),
            // No source had a token: the message names the fix.
            Err(err) if err.is_missing_credentials() => println!("{name}: {err}"),
            // Minting failed (the API was unreachable, say); a retry may help.
            Err(err) => println!("{name}: failed: {err}"),
        }
    }
    Ok(())
}
