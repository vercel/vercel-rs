# vercel-jwt

Verifies RS256 JWTs against a published key set (JWKS), for services that
receive OIDC tokens. You bring the `reqwest::Client`, the key set's URL and the
issuer; the audience is required on every verification.

> **Experimental alpha.** Any release may change the API or behaviour
> incompatibly. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

```rust,no_run
use vercel_jwt::{Issuer, Validation, Verifier};

async fn check(verifier: &Verifier, token: &str) -> vercel_jwt::Result<()> {
    let claims = verifier
        .verify(token, &Validation::new("https://vercel.com/acme"))
        .await?;
    println!("subject: {:?}", claims.get("sub"));
    Ok(())
}

fn verifier() -> Verifier {
    let jwks = "https://oidc.vercel.com/.well-known/jwks".parse().expect("a URL");
    Verifier::new(reqwest::Client::new(), jwks, Issuer::scoped("https://oidc.vercel.com"))
}
```

For Vercel OIDC tokens, use `vercel-oidc` with feature `verify`: it pins
Vercel's issuers and checks the project, environment and owner as well.
