//! Detects coding agents driving the current process.
//!
//! Mirrors the environment-variable rules of `@vercel/detect-agent`. The result
//! is appended to the `User-Agent` so Vercel can attribute agent traffic.

/// Variables whose *values* detection needs. Every other variable is only
/// checked for presence, because some hold credentials (`COPILOT_GITHUB_TOKEN`).
const VALUE_VARS: [&str; 2] = ["AI_AGENT", "CURSOR_EXTENSION_HOST_ROLE"];

/// Returns the agent driving this process, if the environment identifies one.
///
/// Only the non-secret variables in `VALUE_VARS` are read as values; all others
/// go through [`crate::env::is_set`], so credential values are never copied.
pub fn detect_agent_name() -> Option<String> {
    // The allowlist is enforced here, not just documented: any other name
    // yields `None` without touching the environment.
    let value = |name: &str| {
        VALUE_VARS
            .contains(&name)
            .then(|| std::env::var(name).ok())
            .flatten()
    };
    detect(value, crate::env::is_set)
}

/// Like [`detect_agent_name`], reading variables through `get`.
pub fn detect_agent_name_from(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    detect(&get, |name| get(name).is_some_and(|v| !v.is_empty()))
}

fn detect(get: impl Fn(&str) -> Option<String>, set: impl Fn(&str) -> bool) -> Option<String> {
    if let Some(declared) = get("AI_AGENT") {
        let declared = declared.trim();
        if !declared.is_empty() {
            return Some(match declared {
                "github-copilot" | "github-copilot-cli" => "github-copilot".to_owned(),
                other => other.to_owned(),
            });
        }
    }

    let name = if set("CURSOR_TRACE_ID") {
        "cursor"
    } else if set("CURSOR_AGENT")
        || get("CURSOR_EXTENSION_HOST_ROLE").as_deref() == Some("agent-exec")
    {
        "cursor-cli"
    } else if set("GEMINI_CLI") {
        "gemini"
    } else if ["CODEX_SANDBOX", "CODEX_CI", "CODEX_THREAD_ID"]
        .iter()
        .any(|v| set(v))
    {
        "codex"
    } else if set("ANTIGRAVITY_AGENT") {
        "antigravity"
    } else if set("AUGMENT_AGENT") {
        "augment-cli"
    } else if set("OPENCODE_CLIENT") {
        "opencode"
    } else if set("CLAUDECODE") || set("CLAUDE_CODE") {
        if set("CLAUDE_CODE_IS_COWORK") {
            "cowork"
        } else {
            "claude"
        }
    } else if set("REPL_ID") {
        "replit"
    } else if ["COPILOT_MODEL", "COPILOT_ALLOW_ALL", "COPILOT_GITHUB_TOKEN"]
        .iter()
        .any(|v| set(v))
    {
        "github-copilot"
    } else {
        return None;
    };
    Some(name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn detect_with(vars: &[(&str, &str)]) -> Option<String> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        detect_agent_name_from(|k| map.get(k).cloned())
    }

    // @lat: [[tests#vercel-core#Agent detection never reads credential values]]
    #[test]
    fn credential_values_are_never_read() {
        let value = |name: &str| {
            assert!(VALUE_VARS.contains(&name), "read the value of {name}");
            None
        };
        let set = |name: &str| name == "COPILOT_GITHUB_TOKEN";
        assert_eq!(detect(value, set).as_deref(), Some("github-copilot"));
    }

    #[test]
    fn detects_agents() {
        assert_eq!(detect_with(&[]), None);
        assert_eq!(
            detect_with(&[("AI_AGENT", "github-copilot-cli")]).as_deref(),
            Some("github-copilot")
        );
        assert_eq!(detect_with(&[("AI_AGENT", "  ")]), None);
        assert_eq!(
            detect_with(&[("CLAUDECODE", "1")]).as_deref(),
            Some("claude")
        );
        assert_eq!(
            detect_with(&[("CLAUDECODE", "1"), ("CLAUDE_CODE_IS_COWORK", "1")]).as_deref(),
            Some("cowork")
        );
        assert_eq!(detect_with(&[("CODEX_CI", "1")]).as_deref(), Some("codex"));
        assert_eq!(
            detect_with(&[("CURSOR_EXTENSION_HOST_ROLE", "agent-exec")]).as_deref(),
            Some("cursor-cli")
        );
    }
}
