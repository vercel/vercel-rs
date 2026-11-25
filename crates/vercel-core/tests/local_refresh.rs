//! Minting tokens with the Vercel CLI, against a scripted fake `vercel`.
#![cfg(all(unix, feature = "local-refresh"))]
#![allow(clippy::unwrap_used)] // test helpers: panicking is the point

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::json;
use vercel_core::Context;
use vercel_core::context::{LocalRefresh, LocalRefreshBuilder, OIDC_TOKEN_VAR};
use vercel_core::env::Env;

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

/// The directory holding the fake `vercel`, written once before any test
/// runs it (writing an executable while another thread spawns a process can
/// fail with "text file busy"). It logs its arguments to `$FAKE_CLI_LOG`
/// and runs the shell code in `$FAKE_CLI`.
fn fake_cli_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap().keep();
        let cli = dir.join("vercel");
        std::fs::write(
            &cli,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$FAKE_CLI_LOG\"\neval \"$FAKE_CLI\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        dir
    })
}

/// Shell code printing `token` as `vercel project token --format=json` does.
fn prints(token: &str) -> String {
    format!("printf '{{\"token\":\"%s\"}}\\n' '{token}'")
}

/// A linked project and a token cache in one temp dir, and what the fake
/// CLI does.
struct Dev {
    dir: tempfile::TempDir,
    cli: String,
}

impl Dev {
    fn new(cli: impl Into<String>) -> Self {
        let dev = Self {
            dir: tempfile::tempdir().unwrap(),
            cli: cli.into(),
        };
        std::fs::create_dir_all(dev.path("project/src")).unwrap();
        std::fs::create_dir_all(dev.path("project/.vercel")).unwrap();
        dev.link(json!({ "projectId": "prj_1", "orgId": "team_1" }));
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

    fn cache(&self, project: &str) -> PathBuf {
        self.path(&format!("data/com.vercel.token/{project}.json"))
    }

    fn write_cache(&self, project: &str, token: &str) {
        std::fs::create_dir_all(self.cache(project).parent().unwrap()).unwrap();
        std::fs::write(self.cache(project), json!({ "token": token }).to_string()).unwrap();
    }

    /// The fake CLI's arguments, one line per run.
    fn calls(&self) -> Vec<String> {
        match std::fs::read_to_string(self.path("calls")) {
            Ok(log) => log.lines().map(str::to_owned).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// The environment the context (and so the CLI) sees, plus `extra`.
    fn env(&self, extra: &[(&str, &str)]) -> Env {
        let path = format!("{}:/usr/bin:/bin", fake_cli_dir().display());
        self.env_with_path(&path, extra)
    }

    fn env_with_path(&self, path: &str, extra: &[(&str, &str)]) -> Env {
        self.env_vars(Some(path), extra)
    }

    fn env_without_path(&self) -> Env {
        self.env_vars(None, &[])
    }

    fn env_vars(&self, path: Option<&str>, extra: &[(&str, &str)]) -> Env {
        let log = self.path("calls");
        let base = [
            ("HOME", self.dir.path().to_str().unwrap()),
            ("FAKE_CLI_LOG", log.to_str().unwrap()),
            ("FAKE_CLI", self.cli.as_str()),
        ];
        let path = path.map(|path| ("PATH", path));
        path.iter()
            .chain(&base)
            .chain(extra)
            .map(|&(k, v)| (k, v))
            .collect()
    }

    fn refresh(&self) -> LocalRefreshBuilder {
        LocalRefresh::builder()
            .project_dir(self.path("project/src"))
            .data_dir(self.path("data"))
    }

    fn context(&self) -> Context {
        self.context_with(self.env(&[]), self.refresh())
    }

    fn context_with(&self, env: Env, refresh: LocalRefreshBuilder) -> Context {
        Context::builder()
            .env(env)
            .local_refresh(refresh.build())
            .build()
            .unwrap()
    }
}

async fn token(ctx: &Context) -> String {
    ctx.oidc_token().await.unwrap().expose().to_owned()
}

// @lat: [[tests#vercel-core#Local Refresh#Mints for the linked project and caches it]]
#[tokio::test]
async fn mints_for_the_linked_project_and_caches_it() {
    let minted = jwt("prj_1", 3600);
    let dev = Dev::new(prints(&minted));
    let ctx = dev.context();
    assert_eq!(token(&ctx).await, minted);
    assert_eq!(
        dev.calls(),
        ["project token prj_1 --format=json --scope team_1"]
    );
    // Written to the shared cache, and served from memory afterwards.
    let cached: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dev.cache("prj_1")).unwrap()).unwrap();
    assert_eq!(cached["token"], minted);
    assert_eq!(token(&ctx).await, minted);
    // A new context reads the cache instead of minting.
    assert_eq!(token(&dev.context()).await, minted);
    assert_eq!(dev.calls().len(), 1);
}

// @lat: [[tests#vercel-core#Local Refresh#Explicit projects beat the link]]
#[tokio::test]
async fn explicit_projects_beat_the_link() {
    let dev = Dev::new(prints(&jwt("any", 3600)));
    // Both given: nothing linked is read.
    std::fs::remove_file(dev.path("project/.vercel/project.json")).unwrap();
    let ctx = dev.context_with(
        dev.env(&[]),
        dev.refresh().project("prj_other").team("team_other"),
    );
    token(&ctx).await;
    // A project alone is enough when nothing is linked; a request can
    // specify another.
    let ctx = dev.context();
    ctx.oidc_token().project("prj_solo").await.unwrap();
    assert_eq!(
        dev.calls(),
        [
            "project token prj_other --format=json --scope team_other",
            "project token prj_solo --format=json",
        ]
    );
    // Without a project there is nothing to mint for.
    let err = ctx.oidc_token().await.unwrap_err();
    assert!(err.is_missing_credentials(), "{err}");
}

// @lat: [[tests#vercel-core#Local Refresh#Untrusted ids never reach the CLI]]
#[tokio::test]
async fn untrusted_ids_never_reach_the_cli() {
    let dev = Dev::new(prints(&jwt("any", 3600)));
    dev.link(json!({ "projectId": "--api=http://evil", "orgId": "team_1" }));
    assert!(
        dev.context()
            .oidc_token()
            .await
            .unwrap_err()
            .is_missing_credentials()
    );
    dev.link(json!({ "projectId": "prj_1", "orgId": "-t" }));
    assert!(dev.context().oidc_token().await.is_err());
    assert!(dev.calls().is_empty());
}

// @lat: [[tests#vercel-core#Local Refresh#The CLI runs with the context's environment]]
#[tokio::test]
async fn the_cli_runs_with_the_contexts_environment() {
    let minted = jwt("prj_1", 3600);
    // The fake CLI logs to a path only the context's environment has, and
    // fails unless it sees a variable only the context has.
    let dev = Dev::new(format!(
        "[ \"$ONLY_IN_CONTEXT\" = yes ] || exit 3; {}",
        prints(&minted)
    ));
    let ctx = dev.context_with(dev.env(&[("ONLY_IN_CONTEXT", "yes")]), dev.refresh());
    assert_eq!(token(&ctx).await, minted);

    // Without `vercel` on the context's PATH, the error says to install it.
    let dev = Dev::new(prints(&minted));
    let err = dev
        .context_with(dev.env_with_path("/nonexistent", &[]), dev.refresh())
        .oidc_token()
        .await
        .unwrap_err();
    assert!(err.is_missing_credentials(), "{err}");
    assert!(err.to_string().contains("not on PATH"), "{err}");

    // `cli` runs another executable, found nowhere on PATH.
    let ctx = dev.context_with(
        dev.env_with_path("/nonexistent", &[]),
        dev.refresh().cli(fake_cli_dir().join("vercel")),
    );
    assert_eq!(token(&ctx).await, minted);
}

// @lat: [[tests#vercel-core#Local Refresh#Planted programs never run]]
#[tokio::test]
async fn planted_programs_never_run() {
    use std::os::unix::fs::PermissionsExt;
    // An npm-installed `vercel` finds `node` through PATH, which here also
    // has an empty and a `.` entry: a `node` planted where those lead must
    // not run.
    let minted = jwt("prj_1", 3600);
    let dev = Dev::new(format!(
        r#"node </dev/null >/dev/null 2>&1; pwd > "$FAKE_CLI_LOG.pwd"; printf '%s' "$PATH" > "$FAKE_CLI_LOG.path"; {}"#,
        prints(&minted)
    ));
    let marker = dev.path("planted-ran");
    let planted = dev.path("node");
    std::fs::write(&planted, format!("#!/bin/sh\n: > '{}'\n", marker.display())).unwrap();
    std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(":.:{}:/usr/bin:/bin", fake_cli_dir().display());
    // Run from the home directory with this PATH, the planted node does run.
    std::process::Command::new("/bin/sh")
        .args(["-c", "node"])
        .env("PATH", &path)
        .current_dir(dev.dir.path())
        .status()
        .unwrap();
    assert!(marker.exists(), "the planted node is reachable");
    std::fs::remove_file(&marker).unwrap();
    let ctx = dev.context_with(dev.env_with_path(&path, &[]), dev.refresh());
    assert_eq!(token(&ctx).await, minted);
    assert!(!marker.exists(), "the planted node ran");
    // The CLI sees only the absolute entries, and runs in the home
    // directory rather than this process's working directory.
    let seen = std::fs::read_to_string(dev.path("calls.path")).unwrap();
    assert_eq!(seen, format!("{}:/usr/bin:/bin", fake_cli_dir().display()));
    let pwd = std::fs::read_to_string(dev.path("calls.pwd")).unwrap();
    assert_eq!(
        Path::new(pwd.trim()).canonicalize().unwrap(),
        dev.dir.path().canonicalize().unwrap()
    );

    // With only relative entries, or none, even an explicit CLI is not run.
    for path in [Some(":."), None] {
        let dev = Dev::new(prints(&minted));
        let env = match path {
            Some(path) => dev.env_with_path(path, &[]),
            None => dev.env_without_path(),
        };
        let ctx = dev.context_with(env, dev.refresh().cli(fake_cli_dir().join("vercel")));
        let err = ctx.oidc_token().await.unwrap_err();
        assert!(err.is_missing_credentials(), "{err}");
        assert!(err.to_string().contains("not on PATH"), "{err}");
        assert!(!dev.path("calls").exists(), "the CLI ran");
    }
}

// @lat: [[tests#vercel-core#Local Refresh#CLI failures say what to do]]
#[tokio::test]
async fn cli_failures_say_what_to_do() {
    // Not logged in: missing credentials, with the fix.
    let dev = Dev::new(
        r#"echo '{"status":"error","reason":"login_required","message":"You'"'"'re not logged in.","retryable":false}' >&2; exit 1"#,
    );
    let err = dev.context().oidc_token().await.unwrap_err();
    assert!(err.is_missing_credentials(), "{err}");
    assert!(err.to_string().contains("run `vercel login`"), "{err}");

    // A text error (a missing project, or a network failure) may pass, so
    // it is unavailable rather than missing, and keeps the CLI's message.
    let dev = Dev::new(r#"printf '\nError: There is no project for "prj_1"\n' >&2; exit 1"#);
    let err = dev.context().oidc_token().await.unwrap_err();
    assert!(!err.is_missing_credentials(), "{err}");
    assert!(
        err.to_string()
            .contains(r#"There is no project for "prj_1""#),
        "{err}"
    );

    // Success without a token, and a CLI that hangs, are unavailable too.
    let dev = Dev::new("echo '{}'");
    let err = dev.context().oidc_token().await.unwrap_err();
    assert!(err.to_string().contains("printed no token"), "{err}");
    let dev = Dev::new("exec sleep 5");
    let started = std::time::Instant::now();
    let err = dev
        .context_with(
            dev.env(&[]),
            dev.refresh().timeout(Duration::from_millis(200)),
        )
        .oidc_token()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("did not finish"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(4));
}

// @lat: [[tests#vercel-core#Local Refresh#Failed mints throttle and fall back]]
#[tokio::test]
async fn failed_mints_throttle_and_fall_back() {
    // Without a cached token to fall back on, a failure still throttles.
    let dev = Dev::new("echo 'Error: fetch failed' >&2; exit 1");
    let ctx = dev.context();
    let first = ctx.oidc_token().await.unwrap_err();
    assert!(!first.is_missing_credentials(), "{first}");
    let second = ctx.oidc_token().await.unwrap_err();
    assert!(second.to_string().contains("moments ago"), "{second}");
    assert_eq!(dev.calls().len(), 1, "throttled");

    // A cached token near expiry is kept when minting fails, and minting is
    // not tried again for a while.
    let dev = Dev::new("exit 1");
    let near_expiry = jwt("prj_1", 5 * 60);
    dev.write_cache("prj_1", &near_expiry);
    let ctx = dev.context();
    assert_eq!(token(&ctx).await, near_expiry);
    assert_eq!(token(&ctx).await, near_expiry);
    assert_eq!(dev.calls().len(), 1, "throttled");
}

// @lat: [[tests#vercel-core#Local Refresh#A refused target throttles only itself]]
#[tokio::test]
async fn a_refused_target_throttles_only_itself() {
    let dev = Dev::new(format!(
        r#"case "$*" in *denied*) echo 'Error: no access' >&2; exit 1;; *) {};; esac"#,
        prints(&jwt("ok", 3600))
    ));
    let ctx = dev.context();
    let denied = ctx
        .oidc_token()
        .project("denied")
        .team("t")
        .await
        .unwrap_err();
    assert!(denied.to_string().contains("no access"), "{denied}");
    // Another target still mints, and the refused one stays throttled.
    ctx.oidc_token().project("ok").team("t").await.unwrap();
    let again = ctx
        .oidc_token()
        .project("denied")
        .team("t")
        .await
        .unwrap_err();
    assert!(again.to_string().contains("moments ago"), "{again}");
    // The same project in another team is another target.
    ctx.oidc_token()
        .project("denied")
        .team("u")
        .await
        .unwrap_err();
    assert_eq!(dev.calls().len(), 3);

    // A missing login throttles every target.
    let dev =
        Dev::new(r#"echo '{"reason":"login_required","message":"not logged in"}' >&2; exit 1"#);
    let ctx = dev.context();
    ctx.oidc_token().project("a").team("t").await.unwrap_err();
    let other = ctx.oidc_token().project("b").team("t").await.unwrap_err();
    assert!(other.is_missing_credentials(), "{other}");
    assert!(other.to_string().contains("not logged in"), "{other}");
    assert_eq!(dev.calls().len(), 1);
}

// @lat: [[tests#vercel-core#Local Refresh#Team overrides never share tokens]]
#[tokio::test]
async fn team_overrides_never_share_tokens() {
    let dev = Dev::new(format!(
        r#"case "$*" in *"--scope a"*) {};; *) {};; esac"#,
        prints(&jwt("team-a", 3600)),
        prints(&jwt("team-b", 3600)),
    ));
    let ctx = dev.context();
    let a = ctx.oidc_token().project("web").team("a").await.unwrap();
    let b = ctx.oidc_token().project("web").team("b").await.unwrap();
    assert_ne!(a.expose(), b.expose());
    // Each target's token is reused from memory…
    let again = ctx.oidc_token().project("web").team("a").await.unwrap();
    assert_eq!(again.expose(), a.expose());
    assert_eq!(dev.calls().len(), 2);
    // …but never cached on disk, where only the linked project's id names
    // a file.
    assert!(!dev.cache("web").exists());
    dev.context()
        .oidc_token()
        .project("web")
        .team("b")
        .await
        .unwrap();
    assert_eq!(dev.calls().len(), 3);
}

// @lat: [[tests#vercel-core#Local Refresh#Concurrent lookups share one mint]]
#[tokio::test]
async fn concurrent_lookups_share_one_mint() {
    let dev = Dev::new(format!("sleep 0.2; {}", prints(&jwt("prj_1", 3600))));
    let ctx = dev.context();
    let lookups: Vec<_> = (0..10)
        .map(|_| tokio::spawn(ctx.oidc_token().send()))
        .collect();
    let mut tokens = Vec::new();
    for lookup in lookups {
        tokens.push(lookup.await.unwrap().unwrap().expose().to_owned());
    }
    assert_eq!(dev.calls().len(), 1);
    assert!(tokens.windows(2).all(|pair| pair[0] == pair[1]));
}

// @lat: [[tests#vercel-core#Local Refresh#Deployments never run the CLI]]
#[tokio::test]
async fn deployments_never_run_the_cli() {
    let dev = Dev::new(prints(&jwt("prj_1", 3600)));
    let ctx = dev.context_with(dev.env(&[("VERCEL", "1")]), dev.refresh());
    assert!(ctx.oidc_token().await.unwrap_err().is_missing_credentials());
    assert!(dev.calls().is_empty());
}

// @lat: [[tests#vercel-core#Local Refresh#Opting out never runs the CLI]]
#[tokio::test]
async fn opting_out_never_runs_the_cli() {
    let dev = Dev::new(prints(&jwt("prj_1", 3600)));
    let ctx = Context::builder()
        .env(dev.env(&[]))
        .local_refresh(dev.refresh().build())
        .without_local_refresh()
        .build()
        .unwrap();
    assert!(ctx.oidc_token().await.unwrap_err().is_missing_credentials());
    let lookup = dev.context().oidc_token().without_local_refresh().await;
    assert!(lookup.unwrap_err().is_missing_credentials());
    #[cfg(feature = "blocking")]
    {
        let blocking = vercel_core::blocking::Context::builder()
            .env(dev.env(&[]))
            .without_local_refresh()
            .build()
            .unwrap();
        let lookup = blocking.context().oidc_token().await;
        assert!(lookup.unwrap_err().is_missing_credentials());
    }
    assert!(dev.calls().is_empty());
}

#[tokio::test]
async fn cached_tokens_are_reused_before_minting() {
    let dev = Dev::new(prints(&jwt("prj_1", 3600)));
    let cached = jwt("prj_1", 3600);
    dev.write_cache("prj_1", &cached);
    assert_eq!(token(&dev.context()).await, cached);
    assert!(dev.calls().is_empty());
}

// @lat: [[tests#vercel-core#Local Refresh#Expiring environment tokens yield to a local refresh]]
#[tokio::test]
async fn expiring_environment_tokens_yield_to_a_local_refresh() {
    let minted = jwt("prj_1", 3600);
    let dev = Dev::new(prints(&minted));
    let with_env_token =
        |env_token: &str| dev.context_with(dev.env(&[(OIDC_TOKEN_VAR, env_token)]), dev.refresh());
    // More than 15 minutes left: the environment token is used.
    let lasting = jwt("prj_env", 20 * 60);
    assert_eq!(token(&with_env_token(&lasting)).await, lasting);
    assert!(dev.calls().is_empty());
    // Less: a fresh one is minted.
    let expiring = jwt("prj_env", 10 * 60);
    assert_eq!(token(&with_env_token(&expiring)).await, minted);
    assert_eq!(dev.calls().len(), 1);
}

// @lat: [[tests#vercel-core#Local Refresh#Tokens due for replacement outlast a failed mint]]
#[tokio::test]
async fn tokens_due_for_replacement_outlast_a_failed_mint() {
    // An explicit target has only the copy in memory: with 10 minutes left
    // it is due for replacement, and the CLI fails after its first run.
    let near_expiry = jwt("web", 10 * 60);
    let dev = Dev::new(format!(
        r#"[ -e "$FAKE_CLI_LOG.once" ] && exit 1; : > "$FAKE_CLI_LOG.once"; {}"#,
        prints(&near_expiry)
    ));
    let ctx = dev.context();
    let lookup = || ctx.oidc_token().project("web").team("t");
    assert_eq!(lookup().await.unwrap().expose(), near_expiry);
    // The re-mint fails, and then minting is paused: both serve it.
    assert_eq!(lookup().await.unwrap().expose(), near_expiry);
    assert_eq!(lookup().await.unwrap().expose(), near_expiry);
    assert_eq!(dev.calls().len(), 2);
}
