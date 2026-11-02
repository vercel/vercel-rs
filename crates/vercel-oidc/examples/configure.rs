//! Configuring the lookup chain: a token file, no CLI-login refresh, a
//! shared connection pool, and errors that say what to do.
//!
//! ```sh
//! VERCEL_OIDC_TOKEN_FILE=/path/to/token cargo run -p vercel-oidc --example configure
//! ```

use vercel_oidc::{Claims, OidcTokenProvider};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The header and environment variables the chain reads.
    println!(
        "reads {}, {} and {}",
        OidcTokenProvider::HEADER,
        OidcTokenProvider::ENV_VAR,
        OidcTokenProvider::TOKEN_FILE_VAR
    );

    // Deployed code: never mint from a CLI login. (Building without the
    // `local-refresh` feature removes that code entirely.)
    let deployed = OidcTokenProvider::builder().without_local_refresh().build();

    // A token file elsewhere than `$VERCEL_OIDC_TOKEN_FILE`.
    let custom_file = OidcTokenProvider::builder()
        .token_file("/run/secrets/vercel-oidc-token")
        .without_local_refresh()
        .build();

    // Local development: minting goes over HTTPS; reuse an existing pool.
    let local = OidcTokenProvider::builder()
        .http_client(vercel_core::http::build_client()?)
        .build();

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
