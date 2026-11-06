//! Verifying received tokens against a scripted key set, with tokens signed
//! by test keys (`fixtures`).
#![cfg(feature = "verify")]
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

mod fixtures;
mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use support::{MockServer, Reply};
use vercel_oidc::{Error, Expect, OidcClient};

fn jwks(document: &str) -> Reply {
    Reply::Json(200, serde_json::from_str(document).unwrap())
}

/// A client for project `prj_1` in production, fetching keys from `server`.
fn client(server: &MockServer, vars: &[(&str, &str)]) -> OidcClient {
    OidcClient::builder()
        .env(vars.iter().copied().collect())
        .oidc_url(server.url())
        .without_local_refresh()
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
    let server = MockServer::start(|_| jwks(fixtures::JWKS_K1)).await;
    let oidc = client(&server, DEPLOYMENT);
    let claims = oidc.verify(fixtures::VALID).await.unwrap();
    assert_eq!(claims.project_id(), Some("prj_1"));
    assert_eq!(server.requests()[0].uri, "/.well-known/jwks");
    // Expectations narrow it further.
    oidc.verify(fixtures::VALID)
        .owner_id("team_1")
        .audience("https://vercel.com/acme")
        .await
        .unwrap();
    for (name, request) in [
        ("owner", oidc.verify(fixtures::VALID).owner_id("team_2")),
        (
            "audience",
            oidc.verify(fixtures::VALID).audience("api://other"),
        ),
        ("project", oidc.verify(fixtures::VALID).project_id("prj_2")),
        (
            "environment",
            oidc.verify(fixtures::VALID).environment("preview"),
        ),
    ] {
        assert!(request.await.is_err(), "{name}");
    }
    // Several accepted values.
    oidc.verify(fixtures::VALID)
        .project_id(Expect::one_of(["prj_0", "prj_1"]))
        .await
        .unwrap();
    // Passport tokens share the signing key but are not OIDC tokens.
    let err = oidc.verify(fixtures::PASSPORT).await.unwrap_err();
    assert!(err.to_string().contains("issuer"), "{err}");
    assert!(oidc.identity(fixtures::PASSPORT).await.is_err());
    // Keys are cached: one fetch for all of the above.
    assert_eq!(server.requests().len(), 1);
}

// @lat: [[tests#vercel-oidc#Rejects forged, stale and confused tokens]]
#[tokio::test]
async fn rejects_forged_stale_and_confused_tokens() {
    let server = MockServer::start(|_| jwks(fixtures::JWKS_K1)).await;
    let oidc = client(&server, DEPLOYMENT);
    for (name, token, says) in [
        ("expired", fixtures::EXPIRED, "expired"),
        ("nbf", fixtures::NOT_YET_VALID, "not valid yet"),
        ("iat", fixtures::ISSUED_IN_FUTURE, "issued in the future"),
        ("lookalike issuer", fixtures::LOOKALIKE_ISSUER, "issuer"),
        ("no exp", fixtures::NO_EXP, "no `exp`"),
        ("tampered", fixtures::TAMPERED, "signature"),
    ] {
        let err = oidc.verify(token).await.unwrap_err();
        assert!(err.to_string().contains(says), "{name}: {err}");
    }
    // Structural problems fail before any key is fetched.
    let fresh = MockServer::start(|_| jwks(fixtures::JWKS_K1)).await;
    let oidc = client(&fresh, DEPLOYMENT);
    for (name, token, says) in [
        ("no kid", fixtures::NO_KID, "kid"),
        ("crit", fixtures::CRIT, "crit"),
        ("hs256", fixtures::HS256, "RS256"),
        ("not a jwt", "nope", "not a JWT"),
    ] {
        let err = oidc.verify(token).await.unwrap_err();
        assert!(err.to_string().contains(says), "{name}: {err}");
    }
    assert!(fresh.requests().is_empty());
}

// @lat: [[tests#vercel-oidc#Verification fails closed without expectations]]
#[tokio::test]
async fn verification_fails_closed_without_expectations() {
    let server = MockServer::start(|_| jwks(fixtures::JWKS_K1)).await;
    // No project or environment known: rejected before any request.
    let err = client(&server, &[("VERCEL_TARGET_ENV", "production")])
        .verify(fixtures::VALID)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("VERCEL_PROJECT_ID"), "{err}");
    let err = client(&server, &[("VERCEL_PROJECT_ID", "prj_1")])
        .verify(fixtures::VALID)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("VERCEL_ENV"), "{err}");
    // Any project only together with an owner or audience.
    let oidc = client(&server, &[("VERCEL_TARGET_ENV", "production")]);
    assert!(
        oidc.verify(fixtures::VALID)
            .project_id(Expect::Any)
            .await
            .is_err()
    );
    assert!(server.requests().is_empty());
    oidc.verify(fixtures::VALID)
        .project_id(Expect::Any)
        .owner_id("team_1")
        .await
        .unwrap();
}

// @lat: [[tests#vercel-oidc#Key rotations are fetched, unknown keys throttled]]
#[tokio::test]
async fn key_rotations_are_fetched_unknown_keys_throttled() {
    // A rotated key appears in the next key set: fetched again at once.
    let rotated = Arc::new(AtomicBool::new(false));
    let serving = Arc::clone(&rotated);
    let server = MockServer::start(move |_| {
        jwks(if serving.load(Ordering::SeqCst) {
            fixtures::JWKS_K1_K2
        } else {
            fixtures::JWKS_K1
        })
    })
    .await;
    let oidc = client(&server, DEPLOYMENT);
    oidc.verify(fixtures::VALID).await.unwrap();
    rotated.store(true, Ordering::SeqCst);
    oidc.verify(fixtures::ROTATED).await.unwrap();
    assert_eq!(server.requests().len(), 2);

    // A key that is never published costs one fetch per throttle interval.
    let server = MockServer::start(|_| jwks(fixtures::JWKS_K1)).await;
    let oidc = client(&server, DEPLOYMENT);
    for _ in 0..3 {
        let err = oidc.verify(fixtures::ROTATED).await.unwrap_err();
        assert!(err.to_string().contains("no signing key"), "{err}");
    }
    assert_eq!(server.requests().len(), 1);

    // Concurrent misses share one fetch.
    let server = MockServer::start(|_| {
        Reply::Delayed(
            Duration::from_millis(100),
            Box::new(jwks(fixtures::JWKS_K1)),
        )
    })
    .await;
    let oidc = client(&server, DEPLOYMENT);
    let checks: Vec<_> = (0..10)
        .map(|_| tokio::spawn(oidc.verify(fixtures::VALID).send()))
        .collect();
    for check in checks {
        check.await.unwrap().unwrap();
    }
    assert_eq!(server.requests().len(), 1);
}

// @lat: [[tests#vercel-oidc#Unavailable keys are not invalid tokens]]
#[tokio::test]
async fn unavailable_keys_are_not_invalid_tokens() {
    let server = MockServer::start(|_| Reply::Status(503, vec![])).await;
    let oidc = client(&server, DEPLOYMENT);
    for _ in 0..2 {
        // Also while the failed fetch throttles fetching.
        let err = oidc.verify(fixtures::VALID).await.unwrap_err();
        assert!(matches!(err, Error::KeysUnavailable(_)), "{err:?}");
        assert!(err.is_transient(), "{err}");
        assert!(err.to_string().contains("503"), "{err}");
    }
    assert_eq!(server.requests().len(), 1);
    // An unreadable key set is unavailable too.
    let server = MockServer::start(|_| Reply::Json(200, serde_json::json!({ "nope": 1 }))).await;
    let err = client(&server, DEPLOYMENT)
        .identity(fixtures::VALID)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::KeysUnavailable(_)), "{err:?}");
    // A key Vercel does not publish is a verification failure.
    let server = MockServer::start(|_| jwks(fixtures::JWKS_K1)).await;
    let err = client(&server, DEPLOYMENT)
        .verify(fixtures::ROTATED)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Verification(_)), "{err:?}");
    assert!(!err.is_transient());
}

// @lat: [[tests#vercel-oidc#Identities match the other SDKs]]
#[tokio::test]
async fn identities_match_the_other_sdks() {
    let server = MockServer::start(|_| jwks(fixtures::JWKS_K1)).await;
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
    assert!(oidc.identity(fixtures::EXPIRED).await.is_err());
    assert!(oidc.identity(fixtures::TAMPERED).await.is_err());
}
