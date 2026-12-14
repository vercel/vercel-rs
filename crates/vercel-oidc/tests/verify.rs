//! Verifying received tokens against a scripted key set, with tokens signed
//! by test keys (`fixtures`).
#![cfg(feature = "verify")]
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

#[path = "../../vercel-jwt/tests/support/mod.rs"]
mod support;

use support::{AUD, KeyServer, fixtures};
use vercel_core::Context;
use vercel_oidc::{Expect, OidcClient};

/// A client fetching keys from `server`, with `vars` as its context's
/// environment.
fn client(server: &KeyServer, vars: &[(&str, &str)]) -> OidcClient {
    let ctx = Context::builder()
        .env(vars.iter().copied().collect())
        .build()
        .unwrap();
    OidcClient::builder(&ctx)
        .oidc_url(&server.url)
        .build()
        .unwrap()
}

const DEPLOYMENT: &[(&str, &str)] = &[
    ("VERCEL_PROJECT_ID", "prj_1"),
    ("VERCEL_TARGET_ENV", "production"),
];

// @lat: [[tests#vercel-oidc#Verifies signature, issuer, time and claims]]
#[tokio::test]
async fn verifies_signature_issuer_time_and_claims() {
    let server = KeyServer::start(|| fixtures::JWKS_K1).await;
    let oidc = client(&server, DEPLOYMENT);
    let claims = oidc.verify(fixtures::VALID).audience(AUD).await.unwrap();
    assert_eq!(claims.project_id(), Some("prj_1"));
    assert_eq!(server.requests(), ["/.well-known/jwks"]);
    // Expectations narrow it further.
    oidc.verify(fixtures::VALID)
        .audience(AUD)
        .owner_id("team_1")
        .await
        .unwrap();
    for (name, request) in [
        (
            "owner",
            oidc.verify(fixtures::VALID)
                .audience(AUD)
                .owner_id("team_2"),
        ),
        (
            "audience",
            oidc.verify(fixtures::VALID).audience("api://other"),
        ),
        (
            "project",
            oidc.verify(fixtures::VALID)
                .audience(AUD)
                .project_id("prj_2"),
        ),
        (
            "environment",
            oidc.verify(fixtures::VALID)
                .audience(AUD)
                .environment("preview"),
        ),
    ] {
        assert!(request.await.unwrap_err().is_verification(), "{name}");
    }
    // Several accepted values.
    oidc.verify(fixtures::VALID)
        .audience(AUD)
        .project_id(Expect::one_of(["prj_0", "prj_1"]))
        .await
        .unwrap();
    // Passport tokens share the signing key but are not OIDC tokens.
    let err = oidc
        .verify(fixtures::PASSPORT)
        .audience(AUD)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("issuer"), "{err}");
    assert!(
        oidc.identity(fixtures::PASSPORT)
            .await
            .unwrap_err()
            .is_verification()
    );
    // Keys are cached: one fetch for all of the above.
    assert_eq!(server.requests().len(), 1);
}

// @lat: [[tests#vercel-oidc#Verification fails closed without expectations]]
#[tokio::test]
async fn verification_fails_closed_without_expectations() {
    let server = KeyServer::start(|| fixtures::JWKS_K1).await;
    // No project or environment known: rejected before any request.
    let err = client(&server, &[("VERCEL_TARGET_ENV", "production")])
        .verify(fixtures::VALID)
        .audience(AUD)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("VERCEL_PROJECT_ID"), "{err}");
    let err = client(&server, &[("VERCEL_PROJECT_ID", "prj_1")])
        .verify(fixtures::VALID)
        .audience(AUD)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("VERCEL_ENV"), "{err}");
    // No audience given and no own token to derive it from: rejected
    // before any request, as with an own token that names no owner.
    for vars in [DEPLOYMENT, &with_own_token(OWN_NO_OWNER)] {
        let err = client(&server, vars)
            .verify(fixtures::VALID)
            .await
            .unwrap_err();
        assert!(err.is_verification(), "{err:?}");
        assert!(err.to_string().contains("audience is unknown"), "{err}");
    }
    // Any project only together with an owner or audience.
    let oidc = client(&server, &[("VERCEL_TARGET_ENV", "production")]);
    assert!(
        oidc.verify(fixtures::VALID)
            .audience(Expect::Any)
            .project_id(Expect::Any)
            .await
            .unwrap_err()
            .is_verification()
    );
    assert!(server.requests().is_empty());
    oidc.verify(fixtures::VALID)
        .audience(Expect::Any)
        .project_id(Expect::Any)
        .owner_id("team_1")
        .await
        .unwrap();
    oidc.verify(fixtures::VALID)
        .audience(AUD)
        .project_id(Expect::Any)
        .await
        .unwrap();
    // A default audience does not stand in for an owner or a given audience:
    // the own token it comes from is not verified.
    let own_any_env = [
        ("VERCEL_TARGET_ENV", "production"),
        ("VERCEL_OIDC_TOKEN", OWN_ACME),
    ];
    let err = client(&server, &own_any_env)
        .verify(fixtures::VALID)
        .project_id(Expect::Any)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("any project"), "{err}");
    // The audience defaults to `https://vercel.com/<owner>` from the
    // deployment's own token.
    client(&server, &with_own_token(OWN_ACME))
        .verify(fixtures::VALID)
        .await
        .unwrap();
    let err = client(&server, &with_own_token(OWN_OTHER))
        .verify(fixtures::VALID)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("audience"), "{err}");
}

/// The deployment's own tokens (unsigned: only their claims are read), naming
/// team `acme`, team `other`, and no team.
const OWN_ACME: &str = "eyJhbGciOiJub25lIn0.eyJvd25lciI6ImFjbWUiLCJleHAiOjQxMDI0NDQ4MDB9.sig";
const OWN_OTHER: &str = "eyJhbGciOiJub25lIn0.eyJvd25lciI6Im90aGVyIiwiZXhwIjo0MTAyNDQ0ODAwfQ.sig";
const OWN_NO_OWNER: &str = "eyJhbGciOiJub25lIn0.eyJleHAiOjQxMDI0NDQ4MDB9.sig";

fn with_own_token(token: &'static str) -> Vec<(&'static str, &'static str)> {
    let mut vars = DEPLOYMENT.to_vec();
    vars.push(("VERCEL_OIDC_TOKEN", token));
    vars
}

// @lat: [[tests#vercel-oidc#Unavailable keys are not invalid tokens]]
#[tokio::test]
async fn unavailable_keys_are_not_invalid_tokens() {
    let server = KeyServer::status(503).await;
    let oidc = client(&server, DEPLOYMENT);
    for _ in 0..2 {
        // Also while the failed fetch throttles fetching.
        let err = oidc
            .verify(fixtures::VALID)
            .audience(AUD)
            .await
            .unwrap_err();
        assert!(err.is_keys_unavailable(), "{err:?}");
        assert!(!err.is_verification(), "{err:?}");
        assert!(err.to_string().contains("503"), "{err}");
    }
    assert_eq!(server.requests().len(), 1);
    // An unreadable key set is unavailable too, for identities as well.
    let server = KeyServer::start(|| r#"{"nope": 1}"#).await;
    let err = client(&server, DEPLOYMENT)
        .identity(fixtures::VALID)
        .await
        .unwrap_err();
    assert!(err.is_keys_unavailable(), "{err:?}");
    // A key Vercel does not publish is a verification failure.
    let server = KeyServer::start(|| fixtures::JWKS_K1).await;
    let err = client(&server, DEPLOYMENT)
        .verify(fixtures::ROTATED)
        .audience(AUD)
        .await
        .unwrap_err();
    assert!(err.is_verification(), "{err:?}");
    assert!(!err.is_keys_unavailable(), "{err:?}");
}

// @lat: [[tests#vercel-oidc#Identities match the other SDKs]]
#[tokio::test]
async fn identities_match_the_other_sdks() {
    let server = KeyServer::start(|| fixtures::JWKS_K1).await;
    // Identity needs no project or environment expectations.
    let oidc = client(&server, &[]);
    assert_eq!(
        oidc.identity(fixtures::VALID).await.unwrap(),
        fixtures::VALID_IDENTITY
    );
    // Sorted audiences and escaped non-ASCII text, as computed by the
    // reference implementation.
    assert_eq!(
        oidc.identity(fixtures::UNICODE).await.unwrap(),
        fixtures::UNICODE_IDENTITY
    );
    // Still a verified token.
    assert!(
        oidc.identity(fixtures::EXPIRED)
            .await
            .unwrap_err()
            .is_verification()
    );
    assert!(
        oidc.identity(fixtures::TAMPERED)
            .await
            .unwrap_err()
            .is_verification()
    );
}
