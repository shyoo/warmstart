//! Per-session scoped `/agent` bearer token authentication and rate limiting.
//!
//! Mirrors `src/daemon/agentcli.ts`:
//! - Tokens are minted per live session and are strictly separate from the daemon bearer token.
//! - Constant-time byte comparison prevents timing side channels.
//! - Only methods in [`AGENT_METHODS`] are reachable; `question.ask` is narrowed to
//!   [`AGENT_ASK_ORIGINS`].
//! - Calls require an open run and are capped at [`AGENT_CALLS_PER_MINUTE`] per session.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use uuid::Uuid;

/// Shell helper command name.
pub const AGENT_CLI_COMMAND: &str = "warmstart-agent";

/// Maximum `/agent` calls permitted per session within a rolling 60-second window.
pub const AGENT_CALLS_PER_MINUTE: usize = 30;

/// Rolling rate-limit window duration in milliseconds.
pub const RATE_LIMIT_WINDOW_MS: i64 = 60_000;

/// Worker-tier RPC allowlist reachable with a per-session `/agent` token.
pub const AGENT_METHODS: &[&str] = &[
    "agent.taskRead",
    "agent.taskList",
    "agent.taskResume",
    "agent.taskModify",
    "agent.projectSettings",
    "agent.projectList",
    "agent.projectAdd",
    "agent.projectUpdateSettings",
    "agent.delegationStatus",
    "agent.subtaskBrief",
    "agent.subtaskBriefAlarm",
    "agent.complete",
    "agent.awaitHuman",
    "agent.turnComplete",
    "agent.waitWorkers",
    "agent.createTask",
    "agent.recurringList",
    "agent.recurringCreate",
    "agent.recurringUpdate",
    "agent.split",
    "agent.depend",
    "agent.handoff",
    "agent.land",
    "agent.debateRound",
    "agent.requestDirectory",
    "agent.addDirectory",
    "question.ask",
];

/// Closed set of `question.ask` origins permitted from an agent token.
pub const AGENT_ASK_ORIGINS: &[&str] = &["ask_human", "checkpoint"];

/// Constant-time byte equality check.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn is_agent_method(method: &str) -> bool {
    AGENT_METHODS.contains(&method)
}

pub fn is_allowed_ask_origin(origin: &str) -> bool {
    AGENT_ASK_ORIGINS.contains(&origin)
}

/// Outcome of validating one incoming `/agent` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentGateVerdict {
    Authorized { session_id: String },
    Refused { status: u16, reason: String },
}

#[derive(Debug, Default)]
struct StoreInner {
    by_token: BTreeMap<String, String>,
    token_of: BTreeMap<String, String>,
    recent_calls: BTreeMap<String, VecDeque<i64>>,
}

/// Thread-safe per-session `/agent` bearer token store.
#[derive(Debug, Default)]
pub struct AgentTokenStore {
    daemon_token: Option<String>,
    inner: Mutex<StoreInner>,
}

impl AgentTokenStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Construct a store configured to explicitly refuse `daemon_token` on `/agent`.
    pub fn with_daemon_token(daemon_token: impl Into<String>) -> Self {
        Self {
            daemon_token: Some(daemon_token.into()),
            inner: Mutex::new(StoreInner::default()),
        }
    }

    /// Mint a bearer token for `session_id` (idempotent while the session stays active).
    pub fn issue_agent_token(&self, session_id: &str) -> String {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = inner.token_of.get(session_id) {
            return existing.clone();
        }
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        inner.by_token.insert(token.clone(), session_id.to_string());
        inner.token_of.insert(session_id.to_string(), token.clone());
        token
    }

    /// Revoke the token and clear rate-limit history for `session_id`.
    pub fn revoke_agent_token(&self, session_id: &str) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.recent_calls.remove(session_id);
        if let Some(token) = inner.token_of.remove(session_id) {
            inner.by_token.remove(&token);
            true
        } else {
            false
        }
    }

    /// Resolve the owning `session_id` for `presented`, or `None` if invalid, revoked,
    /// empty, or equal to the daemon bearer token.
    pub fn session_for_agent_token(&self, presented: &str) -> Option<String> {
        if presented.is_empty() {
            return None;
        }
        if let Some(daemon_tok) = &self.daemon_token {
            if constant_time_eq(presented.as_bytes(), daemon_tok.as_bytes()) {
                return None;
            }
        }
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let session_id = inner.by_token.get(presented)?;
        let expected = inner.token_of.get(session_id)?;
        constant_time_eq(presented.as_bytes(), expected.as_bytes()).then(|| session_id.clone())
    }

    /// Record one call against `session_id`'s rolling 60-second budget.
    ///
    /// Returns `Some(refusal_message)` when the limit has been reached, `None` when allowed.
    pub fn rate_limit_refusal(&self, session_id: &str, now_ms: i64) -> Option<String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let calls = inner
            .recent_calls
            .entry(session_id.to_string())
            .or_default();
        while calls
            .front()
            .is_some_and(|&at| now_ms.saturating_sub(at) >= RATE_LIMIT_WINDOW_MS)
        {
            calls.pop_front();
        }
        if calls.len() >= AGENT_CALLS_PER_MINUTE {
            return Some(format!(
                "Refused: this session has made {} {AGENT_CLI_COMMAND} calls in the last minute, and the limit is {AGENT_CALLS_PER_MINUTE}. Do not retry in a loop — read what the last call said and act on it.",
                calls.len()
            ));
        }
        calls.push_back(now_ms);
        None
    }

    /// Enforce all `/agent` gates in order:
    /// token -> method allowlist -> open run -> `question.ask` origin -> rate limit.
    pub fn authorize_request(
        &self,
        presented_token: &str,
        method: &str,
        ask_origin: Option<&str>,
        has_open_run: bool,
        now_ms: i64,
    ) -> AgentGateVerdict {
        let Some(session_id) = self.session_for_agent_token(presented_token) else {
            return AgentGateVerdict::Refused {
                status: 401,
                reason: format!(
                    "{AGENT_CLI_COMMAND} is not authorised here: its token belongs to no live Warmstart session. It works only inside the session Warmstart started it in."
                ),
            };
        };
        if !is_agent_method(method) {
            return AgentGateVerdict::Refused {
                status: 200,
                reason: format!(
                    "{method} is not a worker tool and is not reachable from {AGENT_CLI_COMMAND}."
                ),
            };
        }
        if !has_open_run {
            return AgentGateVerdict::Refused {
                status: 200,
                reason: "This session has no open run, so there is nothing to act for: the run already ended — by task_complete, await_human, or a question filed for a person. STOP HERE; you will be started again if there is more to do.".to_string(),
            };
        }
        if method == "question.ask" {
            let origin = ask_origin.unwrap_or("");
            if !is_allowed_ask_origin(origin) {
                return AgentGateVerdict::Refused {
                    status: 200,
                    reason: format!(
                        "A question from {AGENT_CLI_COMMAND} may only be an ask_human or a checkpoint."
                    ),
                };
            }
        }
        if let Some(reason) = self.rate_limit_refusal(&session_id, now_ms) {
            return AgentGateVerdict::Refused {
                status: 200,
                reason,
            };
        }
        AgentGateVerdict::Authorized { session_id }
    }

    pub fn active_count(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).token_of.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issues_resolves_revokes_and_rejects_daemon_token() {
        let store = AgentTokenStore::with_daemon_token("daemon-master-secret");
        let t1 = store.issue_agent_token("sess-1");
        let t1_again = store.issue_agent_token("sess-1");
        let t2 = store.issue_agent_token("sess-2");

        assert_eq!(t1, t1_again, "minting must be idempotent per session");
        assert_ne!(t1, t2);
        assert_eq!(store.session_for_agent_token(&t1).as_deref(), Some("sess-1"));
        assert_eq!(store.session_for_agent_token(&t2).as_deref(), Some("sess-2"));
        assert_eq!(store.session_for_agent_token("daemon-master-secret"), None);
        assert_eq!(store.session_for_agent_token(""), None);
        assert_eq!(store.session_for_agent_token("wrong-token"), None);

        assert!(store.revoke_agent_token("sess-1"));
        assert_eq!(store.session_for_agent_token(&t1), None);
        assert!(!store.revoke_agent_token("sess-1"));
        assert_eq!(store.active_count(), 1);
    }

    #[test]
    fn enforces_allowlist_open_run_origin_and_rate_limit() {
        let store = AgentTokenStore::with_daemon_token("daemon-secret");
        let tok = store.issue_agent_token("sess-1");
        let now = 1_000_000;

        // Disallowed method refused.
        assert!(matches!(
            store.authorize_request(&tok, "daemon.stop", None, true, now),
            AgentGateVerdict::Refused { status: 200, .. }
        ));

        // Closed run refused.
        assert!(matches!(
            store.authorize_request(&tok, "agent.taskRead", None, false, now),
            AgentGateVerdict::Refused { status: 200, .. }
        ));

        // Disallowed question origin refused; allowed origin accepted.
        assert!(matches!(
            store.authorize_request(&tok, "question.ask", Some("request_directory"), true, now),
            AgentGateVerdict::Refused { status: 200, .. }
        ));
        assert!(matches!(
            store.authorize_request(&tok, "question.ask", Some("ask_human"), true, now),
            AgentGateVerdict::Authorized { ref session_id } if session_id == "sess-1"
        ));

        // Already consumed 1 call above; next 29 succeed, 31st is rate-limited.
        for i in 1..AGENT_CALLS_PER_MINUTE {
            let v = store.authorize_request(&tok, "agent.taskRead", None, true, now + i as i64);
            assert!(matches!(v, AgentGateVerdict::Authorized { .. }));
        }
        let limited = store.authorize_request(&tok, "agent.taskRead", None, true, now + 5_000);
        assert!(matches!(
            limited,
            AgentGateVerdict::Refused { status: 200, ref reason } if reason.contains("30")
        ));

        // After the 60s window expires, calls succeed again.
        let after_window = store.authorize_request(
            &tok,
            "agent.taskRead",
            None,
            true,
            now + RATE_LIMIT_WINDOW_MS + 1,
        );
        assert!(matches!(after_window, AgentGateVerdict::Authorized { .. }));
    }
}
