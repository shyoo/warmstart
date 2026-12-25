//! Environment variable lookup matching `src/shared/env.ts` (plus legacy `AGENTYARD_*` fallback).
//!
//! Security boundary: reads ONLY `WARMSTART_AGENT_URL` / `WARMSTART_AGENT_TOKEN` (and deprecated
//! legacy prefixes). NEVER reads `orchestratord.json` or any daemon token.

const PREFIX: &str = "WARMSTART_";
const LEGACY_PREFIXES: &[&str] = &["MULTI_AGENT_CONTROLLER_", "AGENTYARD_"];

pub const MISSING_ENV_MESSAGE: &str =
    "warmstart-agent only works inside an agent session Warmstart started: this shell has no \
WARMSTART_AGENT_URL / WARMSTART_AGENT_TOKEN. Use the TASK COMPLETE: / NEEDS DECISION: lines instead.";

/// Read `WARMSTART_<name>`, falling back to deprecated legacy prefixes.
/// Empty strings count as unset so an empty override never shadows a working legacy value.
pub fn app_env(name: &str) -> Option<String> {
    app_env_with(name, |key| std::env::var(key).ok())
}

/// Pure helper accepting an env reader so tests never mutate process-wide state.
pub fn app_env_with<F>(name: &str, get: F) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    let current = format!("{PREFIX}{name}");
    if let Some(val) = get(&current) {
        if !val.is_empty() {
            return Some(val);
        }
    }
    for prefix in LEGACY_PREFIXES {
        let key = format!("{prefix}{name}");
        if let Some(val) = get(&key) {
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

/// Read `(AGENT_URL, AGENT_TOKEN)` from the environment, or return the canonical refusal message.
pub fn agent_endpoint() -> Result<(String, String), String> {
    agent_endpoint_with(|key| std::env::var(key).ok())
}

pub fn agent_endpoint_with<F>(get: F) -> Result<(String, String), String>
where
    F: Fn(&str) -> Option<String>,
{
    let url = app_env_with("AGENT_URL", &get);
    let token = app_env_with("AGENT_TOKEN", &get);
    match (url, token) {
        (Some(u), Some(t)) => Ok((u, t)),
        _ => Err(MISSING_ENV_MESSAGE.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn map_getter<'a>(map: &'a HashMap<&'a str, &'a str>) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| map.get(k).map(|v| (*v).to_string())
    }

    #[test]
    fn prefers_warmstart_over_legacy_prefixes() {
        let mut m = HashMap::new();
        m.insert("WARMSTART_AGENT_URL", "http://127.0.0.1:1/agent");
        m.insert("MULTI_AGENT_CONTROLLER_AGENT_URL", "http://127.0.0.1:2/agent");
        m.insert("AGENTYARD_AGENT_URL", "http://127.0.0.1:3/agent");
        assert_eq!(
            app_env_with("AGENT_URL", map_getter(&m)).as_deref(),
            Some("http://127.0.0.1:1/agent")
        );
    }

    #[test]
    fn empty_string_counts_as_unset_and_falls_back() {
        let mut m = HashMap::new();
        m.insert("WARMSTART_AGENT_URL", "");
        m.insert("MULTI_AGENT_CONTROLLER_AGENT_URL", "");
        m.insert("AGENTYARD_AGENT_URL", "http://127.0.0.1:3/agent");
        assert_eq!(
            app_env_with("AGENT_URL", map_getter(&m)).as_deref(),
            Some("http://127.0.0.1:3/agent")
        );
    }

    #[test]
    fn multi_agent_controller_beats_agentyard() {
        let mut m = HashMap::new();
        m.insert("MULTI_AGENT_CONTROLLER_AGENT_TOKEN", "mac-tok");
        m.insert("AGENTYARD_AGENT_TOKEN", "ay-tok");
        assert_eq!(
            app_env_with("AGENT_TOKEN", map_getter(&m)).as_deref(),
            Some("mac-tok")
        );
    }

    #[test]
    fn endpoint_errors_when_either_var_is_missing() {
        let mut only_url = HashMap::new();
        only_url.insert("WARMSTART_AGENT_URL", "http://127.0.0.1:1/agent");
        assert_eq!(
            agent_endpoint_with(map_getter(&only_url)),
            Err(MISSING_ENV_MESSAGE.to_string())
        );

        let mut only_tok = HashMap::new();
        only_tok.insert("WARMSTART_AGENT_TOKEN", "tok");
        assert_eq!(
            agent_endpoint_with(map_getter(&only_tok)),
            Err(MISSING_ENV_MESSAGE.to_string())
        );
    }
}
