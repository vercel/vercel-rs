//! Resolves this deployment's OIDC token and prints its claims.
//!
//! On Vercel the token comes from the environment. Locally, link a project
//! and log in first; the token is then refreshed through the Vercel CLI:
//!
//! ```sh
//! vercel link && vercel login
//! cargo run -p vercel-oidc --example token
//! ```

use vercel_oidc::{OidcClient, decode_unverified};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let oidc = OidcClient::from_env()?;
    let token = oidc.token().send().await?;

    // Our own token, so decoding without verification is fine here.
    let claims = decode_unverified(token.expose())?;
    println!("issuer:      {}", claims.iss);
    println!("subject:     {}", claims.sub);
    println!(
        "project:     {}",
        claims.project_id.as_deref().unwrap_or("-")
    );
    println!(
        "environment: {}",
        claims.environment.as_deref().unwrap_or("-")
    );
    println!(
        "expires in:  {:?}",
        claims
            .expires_at()
            .duration_since(std::time::SystemTime::now())
            .unwrap_or_default()
    );
    Ok(())
}
