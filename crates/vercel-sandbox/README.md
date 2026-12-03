# vercel-sandbox

Rust SDK for Vercel Sandbox: isolated microVMs for running untrusted code.

> **Experimental alpha.** This SDK is in early development and is published
> only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
> alpha, may change the API or behaviour incompatibly, and it is not yet
> recommended for production use. Cargo can update between alpha releases, so
> pin an exact version (`=0.1.0-alpha.N`) and read the
> [release notes](https://github.com/vercel/vercel-rs/releases) before
> upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).

This version manages sandboxes, their sessions and snapshots, runs commands
in them, writes their input and reads their output as it is written, and reads,
writes, lists, inspects, removes, renames and copies files.

## Manage sandboxes

```rust,no_run
use std::time::Duration;

use vercel_sandbox::vercel_core::Context;
use vercel_sandbox::SandboxClient;

async fn run() -> vercel_sandbox::Result<()> {
    let ctx = Context::from_env()?;
    let sandboxes = SandboxClient::new(&ctx)?;

    // Returns once the sandbox is running.
    let sandbox = sandboxes
        .create()
        .name("preview")
        .port(3000)
        .execution_time_limit(Duration::from_secs(600))
        .await?;
    println!("{} at {:?}", sandbox.name(), sandbox.info().url(3000));

    // A sandbox persists across sessions: stop it, then resume it by name.
    sandbox.stop().await?;
    let sandbox = sandboxes.resume("preview").await?;

    // Or get it if it exists and create it otherwise.
    let found = sandboxes.get_or_create("preview").await?;
    assert!(!found.created);

    let mut all = sandboxes.list().tag("env", "preview").sandboxes();
    while let Some(sandbox) = all.next_item().await {
        println!("{}", sandbox?.name());
    }

    sandbox.stop().await?;
    sandbox.delete().await?;
    Ok(())
}
```

Nothing stops or deletes a sandbox when its handle is dropped.

## Run commands

`sandbox.command(..)` mirrors `tokio::process::Command`. Output is collected
byte for byte; a `Child` is a handle to a remote process, which keeps running
when the handle is dropped.

```rust,no_run
use std::time::Duration;

use vercel_sandbox::{Sandbox, Signal};

async fn run(sandbox: Sandbox) -> vercel_sandbox::Result<()> {
    let output = sandbox
        .command("sh")
        .args(["-c", "echo $GREETING; exit 3"])
        .env("GREETING", "hello")
        .output()
        .await?;
    assert_eq!(output.stdout, b"hello\n");
    assert_eq!(output.status.code(), 3);

    let mut child = sandbox
        .command("sleep")
        .arg("600")
        .kill_after(Duration::from_secs(60))
        .spawn()
        .await?;
    child.signal(Signal::Term).await?;
    println!("{}", child.wait().await?);
    Ok(())
}
```

## Read output as it is written

`child.stdout` and `child.stderr` implement tokio's `AsyncRead` and
`AsyncBufRead`, and also give chunks directly. Both arrive over one
connection, so reading only one keeps the other's output in memory: set a
stream you do not want to `Stdio::null()`.

```rust,no_run
use tokio::io::AsyncBufReadExt;
use vercel_sandbox::{Sandbox, Stdio};

async fn run(sandbox: Sandbox) -> Result<(), Box<dyn std::error::Error>> {
    let mut child = sandbox
        .command("npm")
        .args(["run", "build"])
        .stderr(Stdio::null())
        .spawn()
        .await?;
    let mut lines = child.stdout.take().expect("stdout is piped").lines();
    while let Some(line) = lines.next_line().await? {
        println!("{line}");
    }
    println!("{}", child.wait().await?);
    Ok(())
}
```

## Read and write files

`sandbox.fs()` has methods named and shaped like `tokio::fs` functions, on
POSIX paths in the sandbox. Transfers stream in both directions. Listing,
metadata, removing, renaming, copying and permissions each run one command in
the sandbox.

```rust,no_run
use vercel_sandbox::Sandbox;

async fn run(sandbox: Sandbox) -> Result<(), Box<dyn std::error::Error>> {
    let fs = sandbox.fs();
    fs.create_dir_all("src").await?;
    fs.write("src/main.rs", "fn main() {}\n").await?;
    let hostname = fs.read_to_string("/etc/hostname").await?;
    println!("{hostname}");

    // Copy local files in and out.
    fs.upload("build.sh", "build.sh").await?;
    fs.download("/var/log/build.log", "build.log").await?;

    // Or stream one of a known size from any `AsyncRead`.
    let body: &[u8] = b"abc";
    fs.write_from("data.bin", 3, body).await?;

    let mut entries = fs.read_dir("src").await?;
    while let Some(entry) = entries.next_entry().await? {
        println!("{} {}", entry.file_name(), entry.file_type().is_dir());
    }
    fs.rename("data.bin", "data.old").await?;
    fs.remove_dir_all("src").await?;
    Ok(())
}
```

## Network policies

```rust,no_run
use vercel_sandbox::network_policy::{CustomNetworkPolicy, NetworkRule};
use vercel_sandbox::{NetworkPolicy, SandboxClient};

async fn run(sandboxes: SandboxClient) -> vercel_sandbox::Result<()> {
    // Only npm and GitHub; GitHub requests get a token the sandbox never sees.
    let policy = CustomNetworkPolicy::new()
        .allow("registry.npmjs.org")
        .rule("api.github.com", NetworkRule::inject_headers([("authorization", "Bearer ghp_...")]));
    let sandbox = sandboxes.create().network_policy(policy).await?;

    // Saved for later sessions and applied to the running one first.
    sandbox.update().network_policy(NetworkPolicy::DenyAll).await?;
    Ok(())
}
```

`info().network_policy` reports a policy without its header values.

## Snapshots

A snapshot saves a session's filesystem and stops the session. The sandbox
resumes from its latest snapshot, and new sandboxes can start from one.

```rust,no_run
use std::time::Duration;

use vercel_sandbox::snapshots::SnapshotRetention;
use vercel_sandbox::{SandboxClient, Source};

async fn run(sandboxes: SandboxClient) -> vercel_sandbox::Result<()> {
    let sandbox = sandboxes
        .create()
        .snapshot_expiration(Duration::from_secs(30 * 86_400))
        .snapshot_retention(SnapshotRetention::new(3))
        .await?;

    let snapshot = sandbox.snapshot().await?;
    let copy = sandboxes
        .create()
        .source(Source::snapshot(&snapshot.id))
        .await?;

    let mut all = sandbox.snapshots().snapshots();
    while let Some(snapshot) = all.next_item().await {
        println!("{}", snapshot?.id);
    }

    copy.stop().await?;
    sandboxes.delete_snapshot(&snapshot.id).await?;
    Ok(())
}
```

## Credentials

Requests use the Vercel OIDC token of the context (`vercel env pull` locally),
for the project and team it names, or `VERCEL_TOKEN` with `VERCEL_PROJECT_ID`
and `VERCEL_TEAM_ID`. Pass fixed credentials or your own provider with
`SandboxClient::builder(&ctx).credentials(..)`.

## License

Apache-2.0
