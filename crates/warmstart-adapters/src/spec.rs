//! Adapter policy and the static description every adapter publishes.
//!
//! Mirrors `AdapterPolicy` / `AdapterInfo` in `src/shared/protocol.ts` (v0.3.18). Login, usage
//! refresh and first-run descriptors are out of scope for this crate's first cut and are omitted.

use serde::{Deserialize, Serialize};

use crate::capabilities::{AdapterCapabilities, Verification};

/// How much authority unattended work on this adapter has. A capability, never inferred from a
/// permission-mode string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HeadlessAuthority {
    Sandboxed,
    /// The conservative reading: assume no boundary unless the adapter proves one.
    #[default]
    FullUser,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WrapUpProtocol {
    Handoff,
    Compact,
    #[default]
    None,
}

/// Preferences and facts about how an adapter runs. `finishPolicy`-style preference never widens
/// authority; these are the CLI's own defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdapterPolicy {
    pub default_permission_mode: String,
    /// The mode unattended (`work` + `stream`) sessions run in when the default does not survive
    /// headless. `None` keeps `default_permission_mode`.
    pub headless_permission_mode: Option<String>,
    /// The mode that removes a sandbox, offered only to a worker that opted into full-user authority.
    pub bypass_permission_mode: Option<String>,
    pub headless_authority: HeadlessAuthority,
    /// "Stop what you are doing", as bytes.
    pub interrupt_sequence: String,
    pub cost_model_id: String,
    pub wrap_up_protocol: WrapUpProtocol,
    pub needs_explicit_budget: bool,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
}

impl Default for AdapterPolicy {
    fn default() -> Self {
        Self {
            default_permission_mode: "default".to_string(),
            headless_permission_mode: None,
            bypass_permission_mode: None,
            headless_authority: HeadlessAuthority::FullUser,
            interrupt_sequence: "\x1b".to_string(),
            cost_model_id: String::new(),
            wrap_up_protocol: WrapUpProtocol::None,
            needs_explicit_budget: true,
            default_model: None,
            default_effort: None,
        }
    }
}

/// How an operator signs into this adapter's CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum AdapterLogin {
    Cli { argv: Vec<String> },
    External { reason: String },
}

/// Declarative specification for opening a bare interactive session to finish CLI onboarding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdapterFirstRun {
    pub argv: Vec<String>,
    pub completed_key: String,
    pub reason: String,
}

/// How a CLI publishes the answer to its interactive usage refresh command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageRefreshAnswer {
    #[default]
    File,
    Screen,
}

/// Declarative specification for driving an interactive usage refresh command in a PTY.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRefresh {
    pub command: String,
    pub ready_ms: u64,
    pub settle_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<UsageRefreshAnswer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit_delay_ms: Option<u64>,
}

/// One adapter's static description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdapterInfo {
    pub id: String,
    pub label: String,
    /// The executable looked for on PATH.
    pub command: String,
    /// The variable pointing this CLI at one account's credential directory; `None` where the vendor
    /// offers none (which is what caps `max_accounts`).
    pub isolation_env_var: Option<String>,
    pub capabilities: AdapterCapabilities,
    pub policy: AdapterPolicy,
    /// The adapter-level summary of how its table was established.
    pub verification: Verification,
    /// Declarative sign-in instructions (CLI argv or external app explanation).
    pub login: AdapterLogin,
    /// Free interactive command to refresh usage figures (`None` if the CLI offers none).
    pub usage_refresh: Option<UsageRefresh>,
    /// Phrases (lower case) this CLI's own folder-trust dialog prints. Read only by
    /// [`crate::trust::detect_trust_prompt`], whose sole use is refusing to type into a dialog.
    pub trust_prompt_markers: Vec<String>,
    /// argv tokens (or `--flag=` prefixes) that switch this CLI into headless print/exec mode.
    /// ⛔ A PTY plan must contain none of them: `--print` will not start under a PTY.
    pub headless_markers: Vec<String>,
}

impl AdapterInfo {
    /// Is `token` one of this adapter's headless-mode markers?
    pub fn is_headless_token(&self, token: &str) -> bool {
        self.headless_markers.iter().any(|m| {
            if let Some(prefix) = m.strip_suffix('=') {
                token == prefix || token.starts_with(m.as_str())
            } else {
                token == m
            }
        })
    }
}
