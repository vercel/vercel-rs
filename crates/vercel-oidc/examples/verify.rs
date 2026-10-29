//! Verifies a Vercel OIDC token against Vercel's signing keys.
//!
//! Pass the token as the first argument, or let the example resolve this
//! deployment's own token. Verification expects the token's own project and
//! environment unless `VERCEL_PROJECT_ID` and `VERCEL_TARGET_ENV`/`VERCEL_ENV`
//! say otherwise:
//!
//! ```sh
//! cargo run -p vercel-oidc --example verify -- "$VERCEL_OIDC_TOKEN"
//! ```

use vercel_oidc::{Expect, OidcClient, Token, decode_unverified};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let oidc = OidcClient::from_env()?;
    let token = match std::env::args().nth(1) {
        Some(token) => Token::from(token),
        None => oidc.token().send().await?,
    };

    // Expect the token's own project and environment when the environment
    // does not name them; a real service always configures its expectations.
    let unverified = decode_unverified(token.expose())?;
    let mut request = oidc.verify(token.clone());
    if oidc.env().project_id().is_none() {
        request = request
            .project_id(Expect::Any)
            .owner_id(unverified.owner_id.unwrap_or_default());
    }
    if oidc.env().target_env().is_none() {
        request = request.environment(Expect::Any);
    }

    let claims = request.send().await?;
    let identity = oidc.identity(token).send().await?;
    println!("verified {} ({})", claims.sub, claims.iss);
    println!("identity {identity}");
    Ok(())
}
