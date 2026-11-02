//! Find this project's Vercel OIDC token and read its claims.
//!
//! In a directory linked with `vercel link`, while logged in to the Vercel
//! CLI (a token is minted from the login), or with `VERCEL_OIDC_TOKEN` set
//! (`vercel env pull` writes it to `.env.local`):
//!
//! ```sh
//! vercel link && vercel login
//! cargo run -p vercel-oidc --example quickstart
//! ```

use std::time::SystemTime;

use vercel_oidc::{Claims, OidcTokenProvider};

#[tokio::main(flavor = "current_thread")]
async fn main() -> vercel_oidc::Result<()> {
    // Reads nothing yet: tokens are looked up when asked for.
    let oidc = OidcTokenProvider::from_env();

    // Outside a request there is no header, so the rest of the chain answers:
    // VERCEL_OIDC_TOKEN, VERCEL_OIDC_TOKEN_FILE, then the CLI login.
    let token = match oidc.token().await {
        Ok(token) => token,
        Err(err) if err.is_missing_credentials() => {
            // The message says what to run (`vercel link`, `vercel env pull`).
            eprintln!("{err}");
            std::process::exit(1);
        }
        Err(err) => return Err(err),
    };
    // Tokens never print: `Debug` is redacted.
    println!("token: {token:?}");

    // Claims are decoded, not verified: this crate finds tokens to send.
    let claims = Claims::decode(&token)?;
    println!("project: {}", claims.project_id().unwrap_or("-"));
    println!("team:    {}", claims.owner_id().unwrap_or("-"));
    if let Some(left) = claims
        .expires_at()
        .and_then(|exp| exp.duration_since(SystemTime::now()).ok())
    {
        println!("expires in {} min", left.as_secs() / 60);
    }

    // Clones share what was found, so this is answered from memory.
    oidc.clone().token().await?;
    Ok(())
}
