//! Minting tokens from the Vercel CLI login, against a scripted Vercel API.
#![cfg(feature = "local-refresh")]
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

#[path = "mock_api/mod.rs"]
mod support;

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::json;
use support::{MockServer, Reply};
use vercel_core::context::{LocalRefresh, LocalRefreshBuilder, OIDC_TOKEN_VAR};
use vercel_core::env::Env;
use vercel_core::{Context, RetryPolicy};

/// An unsigned JWT for `project` expiring `secs` from now.
fn jwt(project: &str, secs: u64) -> String {
    let exp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + secs;
    let payload = json!({ "project_id": project, "exp": exp }).to_string();
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload);
    format!("e30.{payload}.sig")
}

/// A linked project, a CLI login and a token cache, all in one temp dir.
struct Dev {
    dir: tempfile::TempDir,
}

impl Dev {
    fn new() -> Self {
        let dev = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(dev.path("project/.vercel")).unwrap();
        std::fs::create_dir_all(dev.path("cli")).unwrap();
        dev.link(json!({ "projectId": "prj_1", "orgId": "team_1" }));
        dev.login(json!({ "token": "cli-token" }));
        dev
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn link(&self, project: serde_json::Value) {
        std::fs::write(
            self.path("project/.vercel/project.json"),
            project.to_string(),
        )
        .unwrap();
    }

    fn login(&self, auth: serde_json::Value) {
        std::fs::write(self.path("cli/auth.json"), auth.to_string()).unwrap();
    }

    fn cache(&self, project: &str) -> PathBuf {
        self.path(&format!("data/com.vercel.token/{project}.json"))
    }

    fn builder(&self, server: &MockServer) -> Setup {
        Setup {
            env: Env::from_iter([("HOME", self.dir.path().to_str().unwrap())]),
            refresh: LocalRefresh::builder()
                .project_dir(self.path("project/src"))
                .data_dir(self.path("data"))
                .cli_config_dir(self.path("cli"))
                .api_url(server.url())
                .retry(
                    RetryPolicy::new(2)
                        .with_backoff(Duration::from_millis(1), Duration::from_millis(2)),
                ),
        }
    }
}

/// A context with `env` and local refresh against the scripted API.
struct Setup {
    env: Env,
    refresh: LocalRefreshBuilder,
}

impl Setup {
    fn env(self, env: Env) -> Self {
        Self { env, ..self }
    }

    fn project(self, project: &str) -> Self {
        Self {
            refresh: self.refresh.project(project),
            ..self
        }
    }

    fn team(self, team: &str) -> Self {
        Self {
            refresh: self.refresh.team(team),
            ..self
        }
    }

    fn build(self) -> vercel_core::Result<Context> {
        client(self.env, self.refresh)
    }
}

fn client(env: Env, refresh: LocalRefreshBuilder) -> vercel_core::Result<Context> {
    Context::builder()
        .env(env)
        .local_refresh(refresh.build()?)
        .build()
}

fn minted(project: &str) -> Reply {
    Reply::Json(200, json!({ "token": jwt(project, 3600) }))
}

async fn token(oidc: &Context) -> String {
    oidc.oidc_token().await.unwrap().expose().to_owned()
}

// @lat: [[tests#vercel-core#Local Refresh#Mints for the linked project and caches it]]
#[tokio::test]
async fn mints_for_the_linked_project_and_caches_it() {
    let dev = Dev::new();
    std::fs::create_dir_all(dev.path("project/src")).unwrap();
    let server = MockServer::start(|_| minted("prj_1")).await;
    let oidc = dev.builder(&server).build().unwrap();
    let first = token(&oidc).await;
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(
        requests[0].uri,
        "/v1/projects/prj_1/token?source=vercel-oidc-refresh&teamId=team_1"
    );
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer cli-token")
    );
    // Written to the shared cache, and served from memory afterwards.
    let cached: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dev.cache("prj_1")).unwrap()).unwrap();
    assert_eq!(cached["token"], first);
    assert_eq!(token(&oidc).await, first);
    // A new client reads the cache instead of minting.
    let again = dev.builder(&server).build().unwrap();
    assert_eq!(token(&again).await, first);
    assert_eq!(server.requests().len(), 1);
}

// @lat: [[tests#vercel-core#Local Refresh#Explicit projects beat the link]]
#[tokio::test]
async fn explicit_projects_beat_the_link() {
    let dev = Dev::new();
    let server = MockServer::start(|request| {
        let project = request.uri.split('/').nth(3).unwrap_or_default().to_owned();
        minted(&project)
    })
    .await;
    // Both given: nothing linked is read.
    std::fs::remove_file(dev.path("project/.vercel/project.json")).unwrap();
    let oidc = dev
        .builder(&server)
        .project("prj_other")
        .team("team_other")
        .build()
        .unwrap();
    token(&oidc).await;
    // A project alone is enough when nothing is linked; a request can name
    // another.
    let oidc = dev.builder(&server).build().unwrap();
    oidc.oidc_token().project("prj_solo").await.unwrap();
    let uris: Vec<String> = server.requests().into_iter().map(|r| r.uri).collect();
    assert_eq!(
        uris,
        [
            "/v1/projects/prj_other/token?source=vercel-oidc-refresh&teamId=team_other",
            "/v1/projects/prj_solo/token?source=vercel-oidc-refresh",
        ]
    );
    // Without a project there is nothing to mint for.
    let err = oidc.oidc_token().await.unwrap_err();
    assert!(err.is_missing_credentials(), "{err}");
}

// @lat: [[tests#vercel-core#Local Refresh#Mint failures retry, back off and fall back]]
#[tokio::test]
async fn mint_failures_retry_back_off_and_fall_back() {
    // Transient failures are retried.
    let dev = Dev::new();
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let server = MockServer::start(move |_| {
        match attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => Reply::Status(503, vec![]),
            1 => Reply::Status(429, vec![("retry-after", "0".to_owned())]),
            _ => minted("prj_1"),
        }
    })
    .await;
    token(&dev.builder(&server).build().unwrap()).await;
    assert_eq!(server.requests().len(), 3);

    // A rejected login, or one without access to the project, is not
    // retried and says what to check.
    for (status, says) in [(401, "rejected the CLI login"), (403, "project `prj_1`")] {
        let dev = Dev::new();
        let server = MockServer::start(move |_| Reply::Status(status, vec![])).await;
        let err = dev
            .builder(&server)
            .build()
            .unwrap()
            .oidc_token()
            .await
            .unwrap_err();
        assert!(err.is_missing_credentials());
        assert!(err.to_string().contains(says), "{err}");
        assert_eq!(server.requests().len(), 1);
    }

    // A cached token near expiry is kept when minting keeps failing, and
    // minting is not tried again for a while.
    let dev = Dev::new();
    let near_expiry = jwt("prj_1", 5 * 60);
    std::fs::create_dir_all(dev.cache("prj_1").parent().unwrap()).unwrap();
    std::fs::write(
        dev.cache("prj_1"),
        json!({ "token": near_expiry }).to_string(),
    )
    .unwrap();
    let server = MockServer::start(|_| Reply::Status(500, vec![])).await;
    let oidc = dev.builder(&server).build().unwrap();
    assert_eq!(token(&oidc).await, near_expiry);
    let after_first = server.requests().len();
    assert_eq!(after_first, 3, "three attempts");
    assert_eq!(token(&oidc).await, near_expiry);
    assert_eq!(server.requests().len(), after_first, "throttled");
}

// @lat: [[tests#vercel-core#Local Refresh#Concurrent lookups share one mint]]
#[tokio::test]
async fn concurrent_lookups_share_one_mint() {
    let dev = Dev::new();
    let server = MockServer::start(|_| {
        Reply::Delayed(Duration::from_millis(100), Box::new(minted("prj_1")))
    })
    .await;
    let oidc = dev.builder(&server).build().unwrap();
    let lookups: Vec<_> = (0..10)
        .map(|_| tokio::spawn(oidc.oidc_token().send()))
        .collect();
    let mut tokens = Vec::new();
    for lookup in lookups {
        tokens.push(lookup.await.unwrap().unwrap().expose().to_owned());
    }
    assert_eq!(server.requests().len(), 1);
    assert!(tokens.windows(2).all(|pair| pair[0] == pair[1]));
}

// @lat: [[tests#vercel-core#Local Refresh#CLI logins are read where the CLI keeps them]]
#[tokio::test]
async fn cli_logins_are_read_where_the_cli_keeps_them() {
    let server = MockServer::start(|_| minted("prj_1")).await;
    // An expired OAuth login fails fast, without a request.
    let dev = Dev::new();
    dev.login(json!({ "token": "old", "expiresAt": 1, "refreshToken": "r" }));
    let err = dev
        .builder(&server)
        .build()
        .unwrap()
        .oidc_token()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("expired"), "{err}");
    // A `--token` login has no `expiresAt` and does not expire.
    dev.login(json!({ "token": "cli-token" }));
    token(&dev.builder(&server).build().unwrap()).await;
    // Keyring storage gets its own advice.
    let dev = Dev::new();
    std::fs::write(dev.path("cli/config.json"), r#"{"credStorage":"keyring"}"#).unwrap();
    let err = dev
        .builder(&server)
        .build()
        .unwrap()
        .oidc_token()
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("vercel project token prj_1"),
        "{err}"
    );
    // Without an override, the CLI's directory is found as the CLI finds it.
    let dev = Dev::new();
    let xdg = dev.path("xdg");
    std::fs::create_dir_all(xdg.join("com.vercel.cli")).unwrap();
    std::fs::write(
        xdg.join("com.vercel.cli/auth.json"),
        r#"{"token":"xdg-token"}"#,
    )
    .unwrap();
    let oidc = client(
        Env::from_iter([
            ("HOME", dev.dir.path().to_str().unwrap()),
            ("XDG_DATA_HOME", xdg.to_str().unwrap()),
        ]),
        LocalRefresh::builder()
            .project_dir(dev.path("project"))
            .api_url(server.url()),
    )
    .unwrap();
    token(&oidc).await;
    let last = server.requests().pop().unwrap();
    assert_eq!(last.header("authorization"), Some("Bearer xdg-token"));
    // The cache follows XDG_DATA_HOME too.
    assert!(xdg.join("com.vercel.token/prj_1.json").exists());
}

// @lat: [[tests#vercel-core#Local Refresh#Deployments never look for a linked project]]
#[tokio::test]
async fn deployments_never_look_for_a_linked_project() {
    let dev = Dev::new();
    let server = MockServer::start(|_| minted("prj_1")).await;
    let oidc = client(
        Env::from_iter([("VERCEL", "1"), ("HOME", dev.dir.path().to_str().unwrap())]),
        LocalRefresh::builder()
            .project_dir(dev.path("project"))
            .cli_config_dir(dev.path("cli"))
            .api_url(server.url()),
    )
    .unwrap();
    assert!(
        oidc.oidc_token()
            .await
            .unwrap_err()
            .is_missing_credentials()
    );
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn cached_tokens_are_reused_before_minting() {
    let dev = Dev::new();
    let cached = jwt("prj_1", 3600);
    std::fs::create_dir_all(dev.cache("prj_1").parent().unwrap()).unwrap();
    std::fs::write(dev.cache("prj_1"), json!({ "token": cached }).to_string()).unwrap();
    let server = MockServer::start(|_| minted("prj_1")).await;
    let oidc = dev.builder(&server).build().unwrap();
    assert_eq!(token(&oidc).await, cached);
    assert!(server.requests().is_empty());
}

// @lat: [[tests#vercel-core#Local Refresh#Team overrides never share tokens]]
#[tokio::test]
async fn team_overrides_never_share_tokens() {
    let dev = Dev::new();
    let server = MockServer::start(|request: &support::Recorded| {
        let team = if request.uri.contains("teamId=a") {
            "team-a"
        } else {
            "team-b"
        };
        Reply::Json(200, json!({ "token": jwt(team, 3600) }))
    })
    .await;
    let oidc = dev.builder(&server).build().unwrap();
    let a = oidc.oidc_token().project("web").team("a").await.unwrap();
    let b = oidc.oidc_token().project("web").team("b").await.unwrap();
    assert_ne!(a.expose(), b.expose());
    // Each target's token is reused from memory…
    let again = oidc.oidc_token().project("web").team("a").await.unwrap();
    assert_eq!(again.expose(), a.expose());
    assert_eq!(server.requests().len(), 2);
    // …but never cached on disk, where only the linked project's id names
    // a file.
    assert!(!dev.cache("web").exists());
    let other = dev.builder(&server).build().unwrap();
    other.oidc_token().project("web").team("b").await.unwrap();
    assert_eq!(server.requests().len(), 3);
}

// @lat: [[tests#vercel-core#Local Refresh#Failed mints throttle every lookup]]
#[tokio::test]
async fn failed_mints_throttle_every_lookup() {
    // Without a cached token to fall back on, a failure still throttles.
    let dev = Dev::new();
    let server = MockServer::start(|_| Reply::Status(500, vec![])).await;
    let oidc = dev.builder(&server).build().unwrap();
    let first = oidc.oidc_token().await.unwrap_err();
    assert!(!first.is_missing_credentials(), "{first}");
    assert_eq!(server.requests().len(), 3, "three attempts");
    let second = oidc.oidc_token().await.unwrap_err();
    assert!(second.to_string().contains("moments ago"), "{second}");
    assert_eq!(server.requests().len(), 3, "throttled");
    // A rejected login stays a missing-credentials error while throttled.
    let dev = Dev::new();
    let server = MockServer::start(|_| Reply::Status(401, vec![])).await;
    let oidc = dev.builder(&server).build().unwrap();
    for _ in 0..2 {
        let err = oidc.oidc_token().await.unwrap_err();
        assert!(err.is_missing_credentials(), "{err}");
        assert!(err.to_string().contains("rejected the CLI login"), "{err}");
    }
    assert_eq!(server.requests().len(), 1);
}

// @lat: [[tests#vercel-core#Local Refresh#A refused target throttles only itself]]
#[tokio::test]
async fn a_refused_target_throttles_only_itself() {
    let dev = Dev::new();
    let server = MockServer::start(|request: &support::Recorded| {
        if request.uri.contains("/projects/denied/") {
            Reply::Status(403, vec![])
        } else if request.uri.contains("/projects/gone/") {
            Reply::Status(404, vec![])
        } else {
            minted("ok")
        }
    })
    .await;
    let oidc = dev.builder(&server).build().unwrap();
    let denied = oidc
        .oidc_token()
        .project("denied")
        .team("t")
        .await
        .unwrap_err();
    assert!(denied.to_string().contains("`denied`"), "{denied}");
    let gone = oidc
        .oidc_token()
        .project("gone")
        .team("t")
        .await
        .unwrap_err();
    assert_eq!(gone.status().map(|s| s.as_u16()), Some(404), "{gone}");
    // Another target still mints, and gets neither failure.
    oidc.oidc_token().project("ok").team("t").await.unwrap();
    assert_eq!(server.requests().len(), 3);
    // The refused targets stay throttled, with their own failures.
    let again = oidc
        .oidc_token()
        .project("denied")
        .team("t")
        .await
        .unwrap_err();
    assert!(again.to_string().contains("`denied`"), "{again}");
    assert!(again.is_missing_credentials(), "{again}");
    let again = oidc
        .oidc_token()
        .project("gone")
        .team("t")
        .await
        .unwrap_err();
    assert!(again.to_string().contains("moments ago"), "{again}");
    // The same project in another team is another target.
    oidc.oidc_token()
        .project("denied")
        .team("u")
        .await
        .unwrap_err();
    assert_eq!(server.requests().len(), 4);

    // A rejected login throttles every target.
    let dev = Dev::new();
    let server = MockServer::start(|_| Reply::Status(401, vec![])).await;
    let oidc = dev.builder(&server).build().unwrap();
    oidc.oidc_token().project("a").team("t").await.unwrap_err();
    let other = oidc.oidc_token().project("b").team("t").await.unwrap_err();
    assert!(
        other.to_string().contains("rejected the CLI login"),
        "{other}"
    );
    assert_eq!(server.requests().len(), 1);
}

// @lat: [[tests#vercel-core#Local Refresh#Expiring environment tokens yield to a local refresh]]
#[tokio::test]
async fn expiring_environment_tokens_yield_to_a_local_refresh() {
    let dev = Dev::new();
    let server = MockServer::start(|_| minted("prj_1")).await;
    let builder = |env_token: &str| {
        dev.builder(&server).env(Env::from_iter([
            ("HOME", dev.dir.path().to_str().unwrap()),
            (OIDC_TOKEN_VAR, env_token),
        ]))
    };
    // More than 15 minutes left: the environment token is used.
    let lasting = jwt("prj_env", 20 * 60);
    assert_eq!(token(&builder(&lasting).build().unwrap()).await, lasting);
    assert!(server.requests().is_empty());
    // Less: a fresh one is minted.
    let expiring = jwt("prj_env", 10 * 60);
    let fresh = token(&builder(&expiring).build().unwrap()).await;
    assert_ne!(fresh, expiring);
    assert_eq!(server.requests().len(), 1);
}
