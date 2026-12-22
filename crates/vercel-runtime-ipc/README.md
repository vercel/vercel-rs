# vercel-runtime-ipc

A client for the IPC socket Vercel gives a function's process (`VERCEL_IPC_PATH`): the channel a function uses to tell the platform that its server has started, that a request has no more work, and what it logged.

> **Experimental alpha.** This crate is in early development and is not published yet. Its API may change incompatibly at any time.

`Rt` owns the connection. The platform accepts one connection from each process, so create one `Rt` at startup and clone it wherever it is needed.

```rust,no_run
use vercel_runtime_ipc::{Level, Rt};

fn main() -> std::io::Result<()> {
    // `None` when the process is not running under Vercel's function runtime.
    let Some(rt) = Rt::from_env()? else { return Ok(()) };

    // Per request, with the ids from the request's
    // `x-vercel-internal-invocation-id` and `x-vercel-internal-request-id` headers.
    let request = rt.request("inv_1", 7);
    request.log(Level::Info, "handled")?;
    request.end()?;
    Ok(())
}
```

Requests themselves do not arrive here: they are plain HTTP on a local port. `vercel_runtime` uses this crate for its own messages.
