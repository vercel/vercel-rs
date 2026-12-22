//! The messages a function sends, as NUL-delimited JSON.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Serialize;

/// The severity of a log line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Finer than debugging output.
    Trace,
    /// Debugging output.
    Debug,
    /// Ordinary output.
    Info,
    /// Something unexpected that the function recovered from.
    Warn,
    /// A failure.
    Error,
}

#[derive(Serialize)]
#[serde(tag = "type", content = "payload", rename_all = "kebab-case")]
pub(crate) enum Message<'a> {
    #[serde(rename_all = "camelCase")]
    ServerStarted { init_duration: u64, http_port: u16 },
    End {
        context: Context<'a>,
        error: Option<()>,
    },
    Log {
        context: Context<'a>,
        message: String,
        level: Level,
    },
}

/// Which request a message is about.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Context<'a> {
    pub(crate) invocation_id: &'a str,
    pub(crate) request_id: u64,
}

impl Message<'_> {
    pub(crate) fn log<'a>(context: Context<'a>, level: Level, text: &str) -> Message<'a> {
        Message::Log {
            context,
            message: STANDARD.encode(text),
            level,
        }
    }

    /// The message's JSON followed by the NUL that ends it. JSON escapes a
    /// NUL inside a string, so the terminator is unambiguous.
    pub(crate) fn encode(&self) -> std::io::Result<Vec<u8>> {
        let mut frame = serde_json::to_vec(self)?;
        frame.push(0);
        Ok(frame)
    }
}
