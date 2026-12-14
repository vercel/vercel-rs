//! Verifying tokens signed by test keys against a scripted key set.
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use support::{AUD, KeyServer, fixtures};
use vercel_jwt::{Expect, Issuer, Validation, Verifier};

/// A verifier for `server`'s key set, accepting Vercel's issuers.
fn verifier_for(server: &KeyServer) -> Verifier {
    let jwks = format!("{}/.well-known/jwks", server.url).parse().unwrap();
    Verifier::new(
        reqwest::Client::new(),
        jwks,
        Issuer::scoped("https://oidc.vercel.com"),
    )
}

// @lat: [[tests#vercel-jwt#Verifies signature, time, issuer and audience]]
#[tokio::test]
async fn verifies_signature_time_issuer_and_audience() {
    let server = KeyServer::start(|| fixtures::JWKS_K1).await;
    let verifier = verifier_for(&server);
    let claims = verifier
        .verify(fixtures::VALID, &Validation::new(AUD))
        .await
        .unwrap();
    assert_eq!(claims["project_id"], "prj_1");
    assert_eq!(server.requests(), ["/.well-known/jwks"]);
    verifier
        .verify(fixtures::VALID, &Validation::new(Expect::Any))
        .await
        .unwrap();
    verifier
        .verify(
            fixtures::VALID,
            &Validation::new(Expect::one_of(["api://other", AUD])),
        )
        .await
        .unwrap();
    let err = verifier
        .verify(fixtures::VALID, &Validation::new("api://other"))
        .await
        .unwrap_err();
    assert!(err.is_verification(), "{err:?}");
    assert!(err.to_string().contains("audience"), "{err}");
    // An array audience matches on any entry.
    verifier
        .verify(fixtures::UNICODE, &Validation::new("a-aud"))
        .await
        .unwrap();
    // An exact issuer rejects the team issuer the fixtures carry.
    let jwks = format!("{}/.well-known/jwks", server.url).parse().unwrap();
    let exact = Verifier::new(
        reqwest::Client::new(),
        jwks,
        Issuer::exact("https://oidc.vercel.com"),
    );
    let err = exact
        .verify(fixtures::VALID, &Validation::new(AUD))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("issuer"), "{err}");
    // Keys are cached per verifier: one fetch for each.
    assert_eq!(server.requests().len(), 2);
}

// @lat: [[tests#vercel-jwt#Rejects forged, stale and confused tokens]]
#[tokio::test]
async fn rejects_forged_stale_and_confused_tokens() {
    let server = KeyServer::start(|| fixtures::JWKS_K1).await;
    let verifier = verifier_for(&server);
    let validation = Validation::new(AUD);
    for (name, token, says) in [
        ("expired", fixtures::EXPIRED, "expired"),
        ("nbf", fixtures::NOT_YET_VALID, "not valid yet"),
        ("iat", fixtures::ISSUED_IN_FUTURE, "issued in the future"),
        ("lookalike issuer", fixtures::LOOKALIKE_ISSUER, "issuer"),
        ("passport issuer", fixtures::PASSPORT, "issuer"),
        ("no exp", fixtures::NO_EXP, "no `exp`"),
        ("tampered", fixtures::TAMPERED, "signature"),
    ] {
        let err = verifier.verify(token, &validation).await.unwrap_err();
        assert!(err.is_verification(), "{name}: {err:?}");
        assert!(err.to_string().contains(says), "{name}: {err}");
    }
    // A generous leeway accepts the recently expired token.
    verifier
        .verify(
            fixtures::EXPIRED,
            &Validation::new(AUD).leeway(Duration::from_secs(u32::MAX.into())),
        )
        .await
        .unwrap();
    // Structural problems fail before any key is fetched.
    let fresh = KeyServer::start(|| fixtures::JWKS_K1).await;
    let verifier = verifier_for(&fresh);
    for (name, token, says) in [
        ("no kid", fixtures::NO_KID, "kid"),
        ("crit", fixtures::CRIT, "crit"),
        ("hs256", fixtures::HS256, "RS256"),
        ("not a jwt", "nope", "not a JWT"),
    ] {
        let err = verifier.verify(token, &validation).await.unwrap_err();
        assert!(err.is_verification(), "{name}: {err:?}");
        assert!(err.to_string().contains(says), "{name}: {err}");
    }
    assert!(fresh.requests().is_empty());
}

// @lat: [[tests#vercel-jwt#Key rotations are fetched, unknown keys throttled]]
#[tokio::test]
async fn key_rotations_are_fetched_unknown_keys_throttled() {
    let validation = Validation::new(AUD);
    // A rotated key appears in the next key set: fetched again at once.
    let rotated = Arc::new(AtomicBool::new(false));
    let serving = Arc::clone(&rotated);
    let server = KeyServer::start(move || {
        if serving.load(Ordering::SeqCst) {
            fixtures::JWKS_K1_K2
        } else {
            fixtures::JWKS_K1
        }
    })
    .await;
    let verifier = verifier_for(&server);
    verifier.verify(fixtures::VALID, &validation).await.unwrap();
    rotated.store(true, Ordering::SeqCst);
    verifier
        .verify(fixtures::ROTATED, &validation)
        .await
        .unwrap();
    assert_eq!(server.requests().len(), 2);

    // A key that is never published costs one fetch per throttle interval.
    let server = KeyServer::start(|| fixtures::JWKS_K1).await;
    let verifier = verifier_for(&server);
    for _ in 0..3 {
        let err = verifier
            .verify(fixtures::ROTATED, &validation)
            .await
            .unwrap_err();
        assert!(err.is_verification(), "{err:?}");
        assert!(err.to_string().contains("no signing key"), "{err}");
    }
    assert_eq!(server.requests().len(), 1);

    // Concurrent misses share one fetch, also across clones.
    let server = KeyServer::delayed(Duration::from_millis(100), || fixtures::JWKS_K1).await;
    let verifier = verifier_for(&server);
    let checks: Vec<_> = (0..10)
        .map(|_| {
            let (verifier, validation) = (verifier.clone(), validation.clone());
            tokio::spawn(async move { verifier.verify(fixtures::VALID, &validation).await })
        })
        .collect();
    for check in checks {
        check.await.unwrap().unwrap();
    }
    assert_eq!(server.requests().len(), 1);
}

// @lat: [[tests#vercel-jwt#Unavailable keys are not invalid tokens]]
#[tokio::test]
async fn unavailable_keys_are_not_invalid_tokens() {
    let validation = Validation::new(AUD);
    let server = KeyServer::status(503).await;
    let verifier = verifier_for(&server);
    for _ in 0..2 {
        // Also while the failed fetch throttles fetching.
        let err = verifier
            .verify(fixtures::VALID, &validation)
            .await
            .unwrap_err();
        assert!(err.is_keys_unavailable(), "{err:?}");
        assert!(!err.is_verification(), "{err:?}");
        assert!(err.to_string().contains("503"), "{err}");
    }
    assert_eq!(server.requests().len(), 1);
    // An unreadable key set is unavailable too.
    let server = KeyServer::start(|| r#"{"nope": 1}"#).await;
    let err = verifier_for(&server)
        .verify(fixtures::VALID, &validation)
        .await
        .unwrap_err();
    assert!(err.is_keys_unavailable(), "{err:?}");
    // A key the set does not publish is a verification failure.
    let server = KeyServer::start(|| fixtures::JWKS_K1).await;
    let err = verifier_for(&server)
        .verify(fixtures::ROTATED, &validation)
        .await
        .unwrap_err();
    assert!(err.is_verification(), "{err:?}");
    assert!(!err.is_keys_unavailable(), "{err:?}");
}
