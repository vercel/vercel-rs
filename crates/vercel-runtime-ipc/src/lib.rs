//! A client for the IPC socket Vercel gives a function's process
//! (`VERCEL_IPC_PATH`).
//!
//! <div class="warning">
//!
//! **Experimental alpha.** This crate is in early development and is not
//! published yet. Its API may change incompatibly at any time.
//!
//! </div>
//!
//! A function serves plain HTTP on a local port; the socket is a side channel
//! on which it tells the platform that its server has started, that a request
//! has no more work, and what it logged. Messages only go one way, from the
//! function to the platform.
//!
//! [`Rt`] owns the connection. The platform accepts one connection from each
//! process, so create one `Rt` at startup and clone it wherever it is needed.
//!
//! ```no_run
//! use vercel_runtime_ipc::{Level, Rt};
//!
//! # fn main() -> std::io::Result<()> {
//! // `None` when the process is not running under Vercel's function runtime.
//! let Some(rt) = Rt::from_env()? else { return Ok(()) };
//!
//! // Per request, with the ids from the request's
//! // `x-vercel-internal-invocation-id` and `x-vercel-internal-request-id` headers.
//! let request = rt.request("inv_1", 7);
//! request.log(Level::Info, "handled")?;
//! request.end()?;
//! # Ok(()) }
//! ```
//!
//! # Writes
//!
//! A message is written with one blocking write, bounded by a one-second
//! timeout on a socket. Messages are small and the platform reads them as
//! they arrive, so a write does not wait in practice. The first write that
//! fails closes the connection: later calls return an error at once, and the
//! platform stops the instance when it sees the connection close.

mod message;
mod rt;

pub use message::Level;
pub use rt::{RequestHandle, Rt};
