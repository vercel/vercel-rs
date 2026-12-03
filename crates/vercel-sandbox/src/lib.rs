//! Vercel Sandbox: isolated microVMs for running untrusted code.
//!
//! <div class="warning">
//!
//! **Experimental alpha.** This SDK is in early development and is published
//! only as alpha prereleases (`0.1.0-alpha.N`). Any release, including the next
//! alpha, may change the API or behaviour incompatibly, and it is not yet
//! recommended for production use. Cargo can update between alpha releases, so
//! pin an exact version (`=0.1.0-alpha.N`) and read the
//! [release notes](https://github.com/vercel/vercel-rs/releases) before
//! upgrading. Report problems in [GitHub issues](https://github.com/vercel/vercel-rs/issues).
//!
//! </div>
//!
//! This version manages sandboxes, their sessions and snapshots, runs commands
//! in them, writes their input and reads their output as it is written, and reads,
//! writes, lists, inspects, removes, renames and copies files.
//!
//! ```no_run
//! # async fn run() -> vercel_sandbox::Result<()> {
//! use std::time::Duration;
//!
//! use vercel_sandbox::SandboxClient;
//! use vercel_sandbox::vercel_core::Context;
//!
//! let ctx = Context::from_env()?; // once, shared by every SDK client
//! let sandboxes = SandboxClient::new(&ctx)?;
//!
//! // Create a sandbox; this returns once it is running.
//! let sandbox = sandboxes
//!     .create()
//!     .name("preview")
//!     .port(3000)
//!     .execution_time_limit(Duration::from_secs(600))
//!     .await?;
//! println!("{} at {:?}", sandbox.name(), sandbox.info().url(3000));
//!
//! // Stop its session. The sandbox stays and can be resumed by name.
//! sandbox.stop().await?;
//! let sandbox = sandboxes.resume("preview").await?;
//!
//! // Change its configuration for the next session, then remove it.
//! sandbox.update().vcpus(4).tag("env", "preview").await?;
//! sandbox.stop().await?;
//! sandbox.delete().await?;
//! # Ok(()) }
//! ```
//!
//! # Index
//!
//! Everything is at the crate root except the request builders, which are
//! in [`ops`].
//!
//! | | |
//! |---|---|
//! | Client | [`SandboxClient`], configured with [`SandboxClientBuilder`] |
//! | Handles | [`Sandbox`] and [`Session`]: what operations are called on |
//! | State as last fetched | [`SandboxInfo`] and [`SessionInfo`], with [`Status`], [`StopReason`], [`Route`] and [`Mount`]; [`SnapshotInfo`] |
//! | Inputs | [`Source`] and [`GitSource`] for a new sandbox; [`SortBy`] and [`SortOrder`] for listings |
//! | Results | [`GetOrCreateSandbox`]; one page of a listing, [`ListPage`] or [`SessionPage`] |
//! | Streams | [`ListSandboxes`] and [`ListSessions`] over every item; [`ListPages`] and [`SessionPages`] over pages |
//! | Commands | [`Command`], [`Child`], [`Output`], [`ExitStatus`], [`Signal`], [`CommandInfo`] |
//! | Command input and output | [`Stdio`], [`ChildStdin`], [`ChildStdout`], [`ChildStderr`], [`OutputStream`] |
//! | Files | [`Fs`], [`File`], [`WriteFiles`]; [`Metadata`], [`FileType`], [`Permissions`], [`ReadDir`], [`DirEntry`] |
//! | Errors | [`enum@Error`] and the [`Result`] alias |
//! | Request builders | [`ops`]: one per operation, finished with `.send().await` or just `.await` |
//!
//! # Sandboxes and sessions
//!
//! A sandbox is a named configuration that persists; each time it runs is a
//! session. A [`Sandbox`] handle follows the sandbox: an operation that
//! needs a running session resumes a stopped sandbox and tries once more. A
//! [`Session`] handle ([`Sandbox::session`]) stays with one session and
//! fails once it has stopped ([`Error::is_session_gone`]).
//!
//! Nothing stops or deletes a sandbox when a handle is dropped. A session
//! ends at its execution time limit, or with [`Sandbox::stop`].
//!
//! # Commands
//!
//! [`Sandbox::command`] and [`Session::command`] return a [`Command`],
//! shaped like `tokio::process::Command`:
//!
//! ```no_run
//! # async fn run(sandbox: vercel_sandbox::Sandbox) -> vercel_sandbox::Result<()> {
//! use std::time::Duration;
//!
//! use vercel_sandbox::Signal;
//!
//! // Run to completion, collecting output byte for byte.
//! let output = sandbox.command("sh").args(["-c", "uname -a; exit 3"]).output().await?;
//! println!("{} {:?}", output.status, String::from_utf8_lossy(&output.stdout));
//!
//! // Start in the background; the sandbox kills it after a minute anyway.
//! let mut child = sandbox
//!     .command("sleep")
//!     .arg("600")
//!     .kill_after(Duration::from_secs(60))
//!     .spawn()
//!     .await?;
//! assert!(child.try_wait().await?.is_none());
//! child.signal(Signal::Term).await?;
//! assert_eq!(child.wait().await?.code(), 143);
//!
//! // Reattach to commands started elsewhere.
//! for child in sandbox.children().await? {
//!     println!("{} {:?}", child.id(), child.info().exit_code);
//! }
//! # Ok(()) }
//! ```
//!
//! Commands are remote processes: a [`Child`] is a handle to one, and
//! dropping it leaves the command running. A run whose output stream
//! breaks after the command started is never started again: it continues
//! from the command's logs and waits for its exit. Only if that fails too
//! is it [`Error::Interrupted`], naming the command so it can be followed
//! with [`Sandbox::child`].
//!
//! # Command output
//!
//! A spawned command's output is read while it runs from
//! [`Child::stdout`] and [`Child::stderr`], which implement tokio's
//! `AsyncRead` and `AsyncBufRead`:
//!
//! ```no_run
//! # async fn run(sandbox: vercel_sandbox::Sandbox) -> vercel_sandbox::Result<()> {
//! use vercel_sandbox::Stdio;
//!
//! let mut child = sandbox
//!     .command("npm")
//!     .args(["run", "dev"])
//!     .stderr(Stdio::null())
//!     .spawn()
//!     .await?;
//! let mut stdout = child.stdout.take().expect("stdout is piped");
//! while let Some(chunk) = stdout.chunk().await? {
//!     print!("{}", String::from_utf8_lossy(&chunk));
//! }
//! # Ok(()) }
//! ```
//!
//! Both streams arrive over one connection, opened by the first read: the
//! output is replayed from its start, so it can be read after the command
//! has exited, or from a [`Child`] found with [`Sandbox::child`]. Reading
//! only one stream keeps the other's output in memory until it is read or
//! dropped; set a stream that is not wanted to [`Stdio::null`].
//!
//! A command spawned with [`Stdio::piped`] stdin is written to through
//! [`Child::stdin`], which implements tokio's `AsyncWrite`; `shutdown`
//! closes it, and so does [`Child::wait`] if it was dropped or never taken:
//!
//! ```no_run
//! # async fn run(sandbox: vercel_sandbox::Sandbox) -> Result<(), Box<dyn std::error::Error>> {
//! use tokio::io::AsyncWriteExt;
//! use vercel_sandbox::Stdio;
//!
//! let mut child = sandbox
//!     .command("wc")
//!     .arg("-l")
//!     .stdin(Stdio::piped())
//!     .spawn()
//!     .await?;
//! let mut stdin = child.stdin.take().expect("stdin is piped");
//! stdin.write_all(b"one\ntwo\n").await?;
//! drop(stdin);
//! let output = child.wait_with_output().await?;
//! assert_eq!(output.stdout, b"2\n");
//! # Ok(()) }
//! ```
//!
//! # Files
//!
//! [`Sandbox::fs`] and [`Session::fs`] return an [`Fs`], whose methods are
//! named and shaped like `tokio::fs` functions, on POSIX paths in the
//! sandbox. Relative paths resolve against the session's working directory.
//! Reads, writes and `mkdir` are native requests; the other calls each run
//! one command, and [`Error::io_error_kind`] tells their failures apart as
//! `std::fs` would.
//!
//! ```no_run
//! # async fn run(sandbox: vercel_sandbox::Sandbox) -> Result<(), Box<dyn std::error::Error>> {
//! use tokio::io::AsyncBufReadExt;
//!
//! let fs = sandbox.fs();
//! fs.write("notes.txt", "one\ntwo\n").await?;
//! let mut lines = fs.open("notes.txt").await?.lines();
//! while let Some(line) = lines.next_line().await? {
//!     println!("{line}");
//! }
//!
//! // Stream a file of known size from any `AsyncRead`.
//! let local = tokio::fs::File::open("data.bin").await?;
//! let len = local.metadata().await?.len();
//! fs.write_from("data.bin", len, local).await?;
//!
//! let mut entries = fs.read_dir(".").await?;
//! while let Some(entry) = entries.next_entry().await? {
//!     if entry.file_type().is_file() {
//!         println!("{}: {} bytes", entry.path(), fs.metadata(entry.path()).await?.len());
//!     }
//! }
//! fs.remove_file("data.bin").await?;
//! # Ok(()) }
//! ```
//!
//! # Network policies
//!
//! A [`NetworkPolicy`] says what a sandbox may reach: everything, nothing,
//! or listed domains and subnets. Per-domain rules add headers to requests
//! (so credentials stay outside the sandbox), forward them, or answer them
//! from the proxy. The [`network_policy`] module has the details.
//!
//! ```no_run
//! # async fn run(sandboxes: vercel_sandbox::SandboxClient) -> vercel_sandbox::Result<()> {
//! use vercel_sandbox::NetworkPolicy;
//! use vercel_sandbox::network_policy::{CustomNetworkPolicy, NetworkRule};
//!
//! let github = CustomNetworkPolicy::new()
//!     .allow("registry.npmjs.org")
//!     .rule("api.github.com", NetworkRule::inject_headers([("authorization", "Bearer ghp_...")]));
//! let sandbox = sandboxes.create().network_policy(github).await?;
//! println!("{:?}", sandbox.info().network_policy); // header values are not reported
//!
//! // Saved for later sessions, and applied to the running one first.
//! sandbox.update().network_policy(NetworkPolicy::DenyAll).await?;
//! # Ok(()) }
//! ```
//!
//! # Snapshots
//!
//! [`Sandbox::snapshot`] saves the current session's filesystem and stops
//! the session; the sandbox's next session starts from the snapshot, and
//! [`Source::snapshot`] starts a new sandbox from it. Snapshots expire after
//! the [`snapshot_expiration`](ops::CreateRequest::snapshot_expiration) set
//! on their sandbox unless given their own, and
//! [`snapshot_retention`](ops::CreateRequest::snapshot_retention) keeps only
//! a sandbox's latest ones. List, look up and delete them with
//! [`SandboxClient::snapshots`], [`SandboxClient::snapshot`] and
//! [`SandboxClient::delete_snapshot`]. The [`snapshots`] module has the
//! rest of their types.
//!
//! ```no_run
//! # async fn run(sandbox: vercel_sandbox::Sandbox, sandboxes: vercel_sandbox::SandboxClient) -> vercel_sandbox::Result<()> {
//! use std::time::Duration;
//!
//! use vercel_sandbox::Source;
//!
//! let snapshot = sandbox
//!     .snapshot()
//!     .expiration(Duration::from_secs(7 * 86_400))
//!     .await?;
//! let copy = sandboxes
//!     .create()
//!     .source(Source::snapshot(&snapshot.id))
//!     .await?;
//! # drop(copy);
//! # Ok(()) }
//! ```
//!
//! # Credentials
//!
//! Requests use the context's Vercel OIDC token, for the project and team it
//! names, or `VERCEL_TOKEN` with `VERCEL_PROJECT_ID` and `VERCEL_TEAM_ID`;
//! see [`vercel_core::credentials`]. In a request handler, use the request's
//! context with [`SandboxClient::with_context`] so its `x-vercel-oidc-token`
//! is sent.
//!
//! # Drives
//!
//! A sandbox mounts [Drives](vercel_drives) by name:
//! `create().mount("/data", "cache")`. Manage them with
//! [`vercel_drives::DriveClient`]; a [`Drive`](vercel_drives::Drive) or
//! [`DriveMount`](vercel_drives::DriveMount) can be mounted directly. Both
//! crates take vercel-core's [`Region`].
//!
//! # Features
//!
//! TLS, compression and protocol features (`rustls-aws-lc-rs`, `rustls-ring`,
//! `native-roots`, `webpki-roots`, `compression`, `http2`, `hickory-dns`,
//! `system-proxy`) are forwarded to `vercel-core` and `vercel-drives`.
//!
//! Turning off default features also turns off TLS: enable `rustls-aws-lc-rs`
//! or `rustls-ring`, plus `native-roots` and/or `webpki-roots` for trusted
//! roots, or pass your own TLS-capable client to
//! [`ContextBuilder::http_client`](vercel_core::context::ContextBuilder::http_client).
#![cfg_attr(docsrs, feature(doc_cfg))]

mod client;
mod error;
mod fs;
mod handle;
mod mounts;
pub mod network_policy;
pub mod ops;
mod pages;
mod process;
mod request;
pub mod snapshots;
mod types;
mod user;

pub use client::{SandboxClient, SandboxClientBuilder};
pub use error::{Error, Result};
pub use fs::{DirEntry, File, FileType, Fs, Metadata, Permissions, ReadDir, WriteFiles};
pub use handle::{GetOrCreateSandbox, Sandbox, Session};
pub use network_policy::{NetworkPolicy, NetworkPolicyInfo};
pub use pages::{ListPage, ListPages, ListSandboxes, ListSessions, SessionPage, SessionPages};
pub use process::{
    Child, ChildStderr, ChildStdin, ChildStdout, Command, CommandInfo, ExitStatus, Output,
    OutputStream, Signal, Stdio,
};
pub use snapshots::SnapshotInfo;
pub use types::{
    GitSource, Mount, Route, SandboxInfo, SessionInfo, SortBy, SortOrder, Source, Status,
    StopReason,
};
pub use user::User;
pub use vercel_core::{self, Region};
pub use vercel_drives;

/// The README's examples compile.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
