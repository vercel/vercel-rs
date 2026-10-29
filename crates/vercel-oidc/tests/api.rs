//! Wire-level behaviour of the OIDC client against a local server.
#![allow(clippy::unwrap_used, clippy::expect_used)] // test helpers: panicking is the point

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use support::{Key, MockServer, Reply, claims, claims_with, expiring_in, jwks, now};
use vercel_oidc::{Error, Expect, OidcClient, RequestContext, TokenProvider};

fn header_map(name: &'static str, value: &str) -> http::HeaderMap {
    let mut headers = http::HeaderMap::new();
    headers.insert(name, value.parse().unwrap());
    headers
}

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

/// A linked project and a logged-in CLI under `root`.
fn linked(root: &Path, auth: serde_json::Value) {
    write(
        &root.join("app/.vercel/project.json"),
        r#"{"projectId":"prj_linked","orgId":"team_linked"}"#,
    );
    write(&root.join("cli/auth.json"), &auth.to_string());
}

fn dev_client(server: &MockServer, root: &Path, vars: &[(&str, &str)]) -> OidcClient {
    server
        .builder(vars)
        .project_dir(root.join("app/src"))
        .data_dir(root.join("data"))
        .cli_config_dir(root.join("cli"))
        .build()
        .unwrap()
}

// @lat: [[tests#vercel-oidc#Token sources follow header, file, environment order]]
#[tokio::test]
async fn token_sources_in_order() {
    let server = MockServer::start(|_| Reply::json(500, json!({}))).await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("oidc-token");
    let (from_header, from_file, from_env) = (expiring_in(600), expiring_in(700), expiring_in(800));
    write(&file, &format!("  {from_file}\n"));
    let file_var = file.to_str().unwrap();

    let oidc = server
        .builder(&[
            ("VERCEL_OIDC_TOKEN", &from_env),
            ("VERCEL_OIDC_TOKEN_FILE", file_var),
        ])
        .build()
        .unwrap();

    // Explicit headers win.
    let headers = header_map("x-vercel-oidc-token", &from_header);
    let token = oidc.token().headers(&headers).await.unwrap();
    assert_eq!(token.expose(), from_header);

    // Then the request context.
    let context = RequestContext::new(headers.clone());
    let token = context.clone().scope(oidc.token().send()).await.unwrap();
    assert_eq!(token.expose(), from_header);

    // Explicit headers without the token skip the context and use the file,
    // trimmed.
    let token = context
        .scope(async { oidc.token().headers(&http::HeaderMap::new()).await })
        .await
        .unwrap();
    assert_eq!(token.expose(), from_file);

    // Without a file, the environment.
    let oidc = server
        .builder(&[("VERCEL_OIDC_TOKEN", &from_env)])
        .build()
        .unwrap();
    assert_eq!(oidc.token().await.unwrap().expose(), from_env);
    assert!(server.requests().is_empty());

    // The synchronous lookup reads the header, then the environment.
    let ambient = vercel_oidc::ambient_token(&http::HeaderMap::new(), oidc.env()).unwrap();
    assert_eq!(ambient.expose(), from_env);
}

// @lat: [[tests#vercel-oidc#Token files must hold a token]]
#[tokio::test]
async fn token_file_errors() {
    let server = MockServer::start(|_| Reply::json(500, json!({}))).await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("empty");
    write(&file, " \n");
    let oidc = server
        .builder(&[
            ("VERCEL_OIDC_TOKEN_FILE", file.to_str().unwrap()),
            ("VERCEL_OIDC_TOKEN", &expiring_in(600)),
        ])
        .build()
        .unwrap();
    assert!(matches!(oidc.token().await, Err(Error::EmptyTokenFile(_))));

    let missing = dir.path().join("missing");
    let oidc = server
        .builder(&[("VERCEL_OIDC_TOKEN_FILE", missing.to_str().unwrap())])
        .build()
        .unwrap();
    assert!(matches!(oidc.token().await, Err(Error::TokenFile { .. })));
}

// @lat: [[tests#vercel-oidc#Development refresh uses the linked project and CLI login]]
#[tokio::test]
async fn development_refresh() {
    let fresh = expiring_in(3600);
    let reply = fresh.clone();
    let server = MockServer::start(move |_| Reply::json(200, json!({ "token": reply }))).await;
    let root = tempfile::tempdir().unwrap();
    linked(
        root.path(),
        json!({ "token": "cli-token", "expiresAt": now() + 600 }),
    );

    // An expired configured token is replaced.
    let expired = expiring_in(-10);
    let oidc = dev_client(&server, root.path(), &[("VERCEL_OIDC_TOKEN", &expired)]);
    assert_eq!(oidc.token().await.unwrap().expose(), fresh);

    let request = server.request_to_token();
    assert_eq!(request.method, "POST");
    assert_eq!(request.path(), "/v1/projects/prj_linked/token");
    assert_eq!(
        request.query(),
        Some("source=vercel-oidc-refresh&teamId=team_linked")
    );
    assert_eq!(request.header("authorization"), Some("Bearer cli-token"));

    // Explicit project and team win over project.json.
    let oidc = dev_client(&server, root.path(), &[]);
    oidc.token()
        .project("prj explicit")
        .team("team_explicit")
        .await
        .unwrap();
    let request = server.requests().pop().unwrap();
    assert_eq!(request.path(), "/v1/projects/prj%20explicit/token");
    assert_eq!(
        request.query(),
        Some("source=vercel-oidc-refresh&teamId=team_explicit")
    );

    // A token expiring within the buffer is refreshed too.
    let soon = expiring_in(60);
    let oidc = server
        .builder(&[("VERCEL_OIDC_TOKEN", &soon)])
        .project_dir(root.path().join("app"))
        .data_dir(root.path().join("buffer-data"))
        .cli_config_dir(root.path().join("cli"))
        .expiration_buffer(Duration::from_secs(300))
        .build()
        .unwrap();
    assert_eq!(oidc.token().await.unwrap().expose(), fresh);
}

impl MockServer {
    fn request_to_token(&self) -> support::Recorded {
        self.requests()
            .into_iter()
            .find(|request| request.path().ends_with("/token"))
            .expect("a token request")
    }
}

// @lat: [[tests#vercel-oidc#Refreshed tokens are stored privately and reused]]
#[tokio::test]
async fn refreshed_tokens_are_stored_and_reused() {
    let fresh = expiring_in(3600);
    let reply = fresh.clone();
    let server = MockServer::start(move |_| Reply::json(200, json!({ "token": reply }))).await;
    let root = tempfile::tempdir().unwrap();
    linked(root.path(), json!({ "token": "cli-token" }));

    let oidc = dev_client(&server, root.path(), &[]);
    assert_eq!(oidc.token().await.unwrap().expose(), fresh);
    // The same client reuses its refreshed token.
    assert_eq!(oidc.token().await.unwrap().expose(), fresh);
    assert_eq!(server.requests().len(), 1);

    let stored = root.path().join("data/com.vercel.token/prj_linked.json");
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&stored).unwrap()).unwrap();
    assert_eq!(json["token"], fresh.as_str());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&stored), 0o600);
        assert_eq!(mode(stored.parent().unwrap()), 0o700);
    }

    // A new client (process) reuses the stored token while it is valid.
    let oidc = dev_client(&server, root.path(), &[]);
    assert_eq!(oidc.token().await.unwrap().expose(), fresh);
    assert_eq!(server.requests().len(), 1);

    // An expired stored token is replaced.
    write(&stored, &json!({ "token": expiring_in(-5) }).to_string());
    let oidc = dev_client(&server, root.path(), &[]);
    assert_eq!(oidc.token().await.unwrap().expose(), fresh);
    assert_eq!(server.requests().len(), 2);
}

// @lat: [[tests#vercel-oidc#Missing credentials explain every step]]
#[tokio::test]
async fn missing_credentials_explain_every_step() {
    let server = MockServer::start(|_| Reply::json(500, json!({}))).await;
    let root = tempfile::tempdir().unwrap();

    // Not linked.
    let oidc = dev_client(&server, root.path(), &[]);
    let err = oidc.token().await.unwrap_err();
    assert!(err.is_missing_token(), "{err:?}");
    let message = err.to_string();
    assert!(
        message.contains("'x-vercel-oidc-token' header is missing"),
        "{message}"
    );
    assert!(message.contains("vercel link"), "{message}");

    // Linked, but not logged in.
    write(
        &root.path().join("app/.vercel/project.json"),
        r#"{"projectId":"prj_1"}"#,
    );
    let message = oidc.token().await.unwrap_err().to_string();
    assert!(message.contains("header is missing"), "{message}");
    assert!(message.contains("vercel login"), "{message}");

    // An expired login with only a refresh token.
    write(
        &root.path().join("cli/auth.json"),
        &json!({ "token": "old", "expiresAt": now() - 10, "refreshToken": "r" }).to_string(),
    );
    let message = oidc.token().await.unwrap_err().to_string();
    assert!(message.contains("login has expired"), "{message}");

    // The API refusing.
    write(&root.path().join("cli/auth.json"), r#"{"token":"cli"}"#);
    server.set(|_| Reply::json(403, json!({ "error": { "code": "forbidden" } })));
    let message = oidc.token().await.unwrap_err().to_string();
    assert!(message.contains("403 Forbidden"), "{message}");
    assert!(
        !message.contains("cli"),
        "no credentials in errors: {message}"
    );
}

// @lat: [[tests#vercel-oidc#Keyring credentials are refused with a workaround]]
#[tokio::test]
async fn keyring_credentials_are_refused() {
    let server = MockServer::start(|_| Reply::json(500, json!({}))).await;
    let root = tempfile::tempdir().unwrap();
    linked(root.path(), json!({}));
    for vars in [
        vec![("VERCEL_TOKEN_STORAGE", "keyring")],
        // `auto` without usable file credentials means the keyring.
        vec![("VERCEL_TOKEN_STORAGE", "auto")],
    ] {
        let oidc = dev_client(&server, root.path(), &vars);
        let message = oidc.token().await.unwrap_err().to_string();
        assert!(message.contains("keyring"), "{message}");
        assert!(message.contains("vercel project token"), "{message}");
    }
    write(
        &root.path().join("cli/config.json"),
        r#"{"credStorage":"keyring"}"#,
    );
    let message = dev_client(&server, root.path(), &[])
        .token()
        .await
        .unwrap_err()
        .to_string();
    assert!(message.contains("keyring"), "{message}");
    assert!(server.requests().is_empty());
}

// @lat: [[tests#vercel-oidc#Exchanged tokens are cached until expiry]]
#[tokio::test]
async fn exchanges_are_cached_until_expiry() {
    let exchanged = expiring_in(600);
    let reply = exchanged.clone();
    let server = MockServer::start(move |request| {
        let aud = request.json()["aud"].as_str().unwrap().to_owned();
        let expiry = if aud == "no-expiry" {
            serde_json::Value::Null
        } else {
            json!(now() + 600)
        };
        Reply::json(200, json!({ "token": reply, "expiry": expiry }))
    })
    .await;
    let source = expiring_in(900);
    let oidc = server
        .builder(&[("VERCEL_OIDC_TOKEN", &source)])
        .build()
        .unwrap();

    let token = oidc.token().audience("api://a").jti("j-1").await.unwrap();
    assert_eq!(token.expose(), exchanged);
    let request = &server.requests_to("/~token")[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(request.header("accept"), Some("application/json"));
    assert_eq!(
        request.json(),
        json!({ "token": source, "aud": "api://a", "jti": "j-1" })
    );

    // Cached: same source, audience and jti.
    oidc.token().audience("api://a").jti("j-1").await.unwrap();
    assert_eq!(server.requests_to("/~token").len(), 1);
    // A different jti or audience is a new exchange; no jti is omitted.
    oidc.exchange(source.as_str(), "api://a").await.unwrap();
    assert_eq!(server.requests_to("/~token").len(), 2);
    assert_eq!(
        server.requests_to("/~token")[1].json(),
        json!({ "token": source, "aud": "api://a" })
    );
    // skip_cache asks again.
    oidc.exchange(source.as_str(), "api://a")
        .skip_cache(true)
        .await
        .unwrap();
    assert_eq!(server.requests_to("/~token").len(), 3);
    // Without an expiry nothing is cached.
    oidc.exchange(source.as_str(), "no-expiry").await.unwrap();
    oidc.exchange(source.as_str(), "no-expiry").await.unwrap();
    assert_eq!(server.requests_to("/~token").len(), 5);
}

// @lat: [[tests#vercel-oidc#Exchange errors carry the service message]]
#[tokio::test]
async fn exchange_errors() {
    let server =
        MockServer::start(|_| Reply::json(400, json!({ "error": "invalid audience" }))).await;
    let oidc = server.builder(&[]).build().unwrap();
    let err = oidc.exchange("t", "x").await.unwrap_err();
    assert!(matches!(err, Error::Exchange(_)));
    assert!(err.to_string().contains("invalid audience"), "{err}");

    server.set(|_| Reply::json(401, json!({})));
    let err = oidc.exchange("t", "x").await.unwrap_err();
    assert!(err.to_string().contains("401 Unauthorized"), "{err}");

    server.set(|_| Reply::json(200, json!({ "expiry": 1 })));
    let err = oidc.exchange("t", "x").await.unwrap_err();
    assert!(err.to_string().contains("did not contain a token"), "{err}");
}

/// A server publishing `key`'s JWKS.
async fn key_server(key: &Key) -> MockServer {
    let set = jwks(&[key]);
    MockServer::start(move |request| {
        assert_eq!(request.path(), "/.well-known/jwks");
        Reply::json(200, set.clone())
    })
    .await
}

fn verifier(server: &MockServer) -> OidcClient {
    server
        .builder(&[("VERCEL_PROJECT_ID", "prj_1"), ("VERCEL_ENV", "production")])
        .build()
        .unwrap()
}

// @lat: [[tests#vercel-oidc#Verification accepts root and team issuers]]
#[tokio::test]
async fn verification_accepts_vercel_issuers() {
    let key = Key::new("k1");
    let server = key_server(&key).await;
    let oidc = verifier(&server);
    for iss in ["https://oidc.vercel.com", "https://oidc.vercel.com/acme"] {
        let token = key.sign(&claims_with(json!({ "iss": iss })));
        let claims = oidc.verify(token).await.unwrap();
        assert_eq!(claims.iss, iss);
        assert_eq!(claims.project_id.as_deref(), Some("prj_1"));
        assert_eq!(claims.aud, ["https://vercel.com/acme"]);
    }
    // Expired within the default 60 s leeway still verifies.
    let token = key.sign(&claims_with(json!({ "exp": now() - 30 })));
    oidc.verify(token).await.unwrap();
}

// @lat: [[tests#vercel-oidc#Verification rejects forged and malformed tokens]]
#[tokio::test]
async fn verification_rejects_forged_tokens() {
    let key = Key::new("k1");
    let other = Key::new("k1");
    let server = key_server(&key).await;
    let oidc = verifier(&server);

    let reject = |token: String, why: &'static str| {
        let oidc = oidc.clone();
        async move {
            let err = oidc.verify(token).await.unwrap_err();
            assert!(err.is_verification(), "{why}: {err:?}");
            assert!(err.to_string().contains(why), "{why}: {err}");
        }
    };

    let claims = claims();
    reject(
        key.sign_with_header(&json!({ "alg": "none", "kid": "k1" }), &claims),
        "algorithm",
    )
    .await;
    reject(
        key.sign_with_header(&json!({ "alg": "HS256", "kid": "k1" }), &claims),
        "algorithm",
    )
    .await;
    reject(
        key.sign_with_header(&json!({ "alg": "RS256" }), &claims),
        "kid",
    )
    .await;
    reject(
        key.sign_with_header(
            &json!({ "alg": "RS256", "kid": "k1", "crit": ["b64"] }),
            &claims,
        ),
        "critical",
    )
    .await;
    reject(other.sign(&claims), "signature does not verify").await;
    reject(
        key.sign(&claims_with(json!({ "exp": now() - 120 }))),
        "expired",
    )
    .await;
    reject(
        key.sign(&claims_with(json!({ "nbf": now() + 600 }))),
        "not valid yet",
    )
    .await;
    reject(
        key.sign(&claims_with(
            json!({ "iss": "https://oidc.vercel.com.evil.example" }),
        )),
        "issuer",
    )
    .await;
    reject(key.sign(&claims_with(json!({ "exp": null }))), "malformed").await;
    reject("not.a.jwt".into(), "").await;

    // Tampered payload with the original signature.
    let token = key.sign(&claims);
    let mut parts: Vec<&str> = token.split('.').collect();
    let forged = support::unsigned(&claims_with(
        json!({ "project_id": "prj_1", "owner_id": "evil" }),
    ));
    parts[1] = forged.split('.').nth(1).unwrap();
    reject(parts.join("."), "signature does not verify").await;

    // Audience mismatch.
    let err = oidc
        .verify(key.sign(&claims))
        .audience("api://other")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("audience"), "{err}");

    // A non-RSA key under the token's kid.
    let ec = MockServer::start(|_| {
        Reply::json(
            200,
            json!({ "keys": [{ "kty": "EC", "kid": "k1", "crv": "P-256" }] }),
        )
    })
    .await;
    let err = verifier(&ec).verify(key.sign(&claims)).await.unwrap_err();
    assert!(err.to_string().contains("expected RSA"), "{err}");
}

// @lat: [[tests#vercel-oidc#Claim expectations match exactly, one of, or any]]
#[tokio::test]
async fn claim_expectations() {
    let key = Key::new("k1");
    let server = key_server(&key).await;
    let oidc = verifier(&server);
    let preview = key.sign(&claims_with(json!({ "environment": "preview" })));

    // Defaults come from VERCEL_PROJECT_ID and VERCEL_ENV.
    let err = oidc.verify(preview.as_str()).await.unwrap_err();
    assert!(err.to_string().contains("environment"), "{err}");
    oidc.verify(preview.as_str())
        .environment(["production", "preview"])
        .await
        .unwrap();
    oidc.verify(preview.as_str())
        .environment(Expect::Any)
        .await
        .unwrap();

    let token = key.sign(&claims());
    let err = oidc
        .verify(token.as_str())
        .project_id("prj_2")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("project_id"), "{err}");
    let err = oidc
        .verify(token.as_str())
        .owner_id("team_2")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("owner_id"), "{err}");
    // "*" is not a wildcard.
    assert!(oidc.verify(token.as_str()).project_id("*").await.is_err());

    // Any project, but only with an owner or audience.
    let err = oidc
        .verify(token.as_str())
        .project_id(Expect::Any)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("owner or audience"), "{err}");
    oidc.verify(token.as_str())
        .project_id(Expect::Any)
        .owner_id("team_1")
        .await
        .unwrap();
    oidc.verify(token.as_str())
        .project_id(Expect::Any)
        .audience("api://x")
        .audience("https://vercel.com/acme")
        .await
        .unwrap();

    // The client-level default applies to every verification.
    let oidc = server
        .builder(&[("VERCEL_ENV", "production")])
        .expected_project_id(["prj_0", "prj_1"])
        .build()
        .unwrap();
    oidc.verify(token.as_str()).await.unwrap();
}

// @lat: [[tests#vercel-oidc#Undetermined expectations fail closed without requests]]
#[tokio::test]
async fn undetermined_expectations_fail_closed() {
    let key = Key::new("k1");
    let server = key_server(&key).await;
    let token = key.sign(&claims());

    let none = server.builder(&[]).build().unwrap();
    let err = none.verify(token.as_str()).await.unwrap_err();
    assert!(err.is_verification());
    assert!(err.to_string().contains("VERCEL_PROJECT_ID"), "{err}");

    let no_env = server
        .builder(&[("VERCEL_PROJECT_ID", "prj_1")])
        .build()
        .unwrap();
    let err = no_env.verify(token.as_str()).await.unwrap_err();
    assert!(err.to_string().contains("VERCEL_TARGET_ENV"), "{err}");

    let empty = verifier(&server);
    assert!(empty.verify(token.as_str()).project_id("").await.is_err());
    assert!(
        empty
            .verify(token.as_str())
            .environment(Vec::<String>::new())
            .await
            .is_err()
    );

    // VERCEL_TARGET_ENV wins over VERCEL_ENV.
    let custom = server
        .builder(&[
            ("VERCEL_PROJECT_ID", "prj_1"),
            ("VERCEL_ENV", "production"),
            ("VERCEL_TARGET_ENV", "staging"),
        ])
        .build()
        .unwrap();
    assert!(custom.verify(token.as_str()).await.is_err());
    assert!(
        server.requests().len() <= 1,
        "only the last call may fetch keys"
    );
}

// @lat: [[tests#vercel-oidc#Signing keys are cached, refetched once and throttled]]
#[tokio::test]
async fn signing_keys_are_cached_and_throttled() {
    let k1 = Key::new("k1");
    let k2 = Key::new("k2");
    let server = key_server(&k1).await;
    let oidc = verifier(&server);
    let fetches = || server.requests_to("/.well-known/jwks").len();

    oidc.verify(k1.sign(&claims())).await.unwrap();
    oidc.verify(k1.sign(&claims())).await.unwrap();
    assert_eq!(fetches(), 1, "cached");

    // An unknown kid refetches once; it is still unknown, so later unknown
    // kids are throttled while known keys keep verifying.
    let err = oidc.verify(k2.sign(&claims())).await.unwrap_err();
    assert!(err.to_string().contains("no signing key"), "{err}");
    assert_eq!(fetches(), 2);
    for kid in ["k3", "k4", "k5"] {
        let token = Key::new(kid).sign(&claims());
        assert!(oidc.verify(token).await.is_err());
    }
    assert_eq!(fetches(), 2, "throttled");
    oidc.verify(k1.sign(&claims())).await.unwrap();
    assert_eq!(fetches(), 2);

    // A rotation is picked up at once after a productive fetch.
    let original = jwks(&[&k1]);
    server.set(move |_| Reply::json(200, original.clone()));
    let oidc = verifier(&server);
    oidc.verify(k1.sign(&claims())).await.unwrap();
    assert_eq!(fetches(), 3);
    let rotated = jwks(&[&k1, &k2]);
    server.set(move |_| Reply::json(200, rotated.clone()));
    oidc.verify(k2.sign(&claims())).await.unwrap();
    assert_eq!(fetches(), 4);

    // A failing endpoint is not hammered either.
    let failing = MockServer::start(|_| Reply::json(503, json!({}))).await;
    let oidc = verifier(&failing);
    for _ in 0..3 {
        let err = oidc.verify(k1.sign(&claims())).await.unwrap_err();
        assert!(err.to_string().contains("could not fetch"), "{err}");
    }
    assert_eq!(failing.requests().len(), 1);
}

// @lat: [[tests#vercel-oidc#Concurrent verifications share one key fetch]]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_verifications_share_one_fetch() {
    let key = Key::new("k1");
    let server = key_server(&key).await;
    let oidc = verifier(&server);
    let token = key.sign(&claims());
    let tasks: Vec<_> = (0..32)
        .map(|_| tokio::spawn(oidc.verify(token.as_str()).send()))
        .collect();
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn identity_is_verified_and_stable() {
    let key = Key::new("k1");
    let server = key_server(&key).await;
    // Identity needs no expectations.
    let oidc = server.builder(&[]).build().unwrap();
    let first = oidc.identity(key.sign(&claims())).await.unwrap();
    let reissued = key.sign(&claims_with(json!({ "exp": now() + 7200, "jti": "x" })));
    assert_eq!(oidc.identity(reissued).await.unwrap(), first);
    assert_eq!(first.as_str().len(), 64);

    let other = Key::new("k1");
    assert!(oidc.identity(other.sign(&claims())).await.is_err());
}

// @lat: [[tests#vercel-oidc#Request futures are Send and 'static]]
#[tokio::test]
async fn futures_are_send_and_static() {
    let key = Key::new("k1");
    let server = key_server(&key).await;
    let source = expiring_in(600);
    let (token, verify, identity) = {
        let oidc = server
            .builder(&[
                ("VERCEL_OIDC_TOKEN", &source),
                ("VERCEL_PROJECT_ID", "prj_1"),
                ("VERCEL_ENV", "production"),
            ])
            .build()
            .unwrap();
        (
            oidc.token().send(),
            oidc.verify(key.sign(&claims())).send(),
            oidc.identity(key.sign(&claims())).send(),
        )
    };
    // The client is gone; the futures own what they need.
    assert_eq!(tokio::spawn(token).await.unwrap().unwrap().expose(), source);
    tokio::spawn(verify).await.unwrap().unwrap();
    tokio::spawn(identity).await.unwrap().unwrap();
}

// @lat: [[tests#vercel-oidc#The client authenticates other SDK clients]]
#[tokio::test]
async fn client_is_a_token_provider() {
    let server = MockServer::start(|_| Reply::json(500, json!({}))).await;
    let source = expiring_in(600);
    let oidc = server
        .builder(&[("VERCEL_OIDC_TOKEN", &source)])
        .build()
        .unwrap();
    let provider: Arc<dyn TokenProvider> = Arc::new(oidc);
    assert_eq!(provider.token().await.unwrap().expose(), source);

    // Inside a request scope, the request's token.
    let from_header = expiring_in(700);
    let context = RequestContext::new(header_map("x-vercel-oidc-token", &from_header));
    // Providers are called inside the SDK call, so inside the scope.
    let token = context
        .scope(async { provider.token().await })
        .await
        .unwrap();
    assert_eq!(token.expose(), from_header);

    // Errors surface as core errors without the token.
    let empty = server.builder(&[]).project_dir("/").build().unwrap();
    let provider: Arc<dyn TokenProvider> = Arc::new(empty);
    let err = provider.token().await.unwrap_err();
    assert!(err.to_string().contains("header is missing"), "{err}");
}
