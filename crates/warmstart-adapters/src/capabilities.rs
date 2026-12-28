//! Adapter capabilities, each carrying the evidence it rests on.
//!
//! Mirrors `AdapterCapabilities` / `AdapterVerification` in `src/shared/protocol.ts` (v0.3.18), with
//! one deliberate tightening: the TypeScript table carries a single verification block per adapter,
//! while here **every capability carries its own** [`Verification`]. A capability is a fact about
//! *this adapter*, not the vendor's CLI (`docs/adapters.md`), and a measured flag sitting beside a
//! documented one must not be read with the same confidence.
//!
//! ⛔ The scheduler reads these values; it never asks which adapter it holds. A missing feature is a
//! missing capability, never an `if` on an adapter id.
//!
//! ⚠️ [`AdapterCapabilities::default`] is the conservative table — every boolean `false`, every
//! channel `none`, every claim [`VerificationLevel::Unverified`]. Conservative is the cheap
//! direction: claiming something absent stalls a session, omitting something present costs only a
//! missed optimisation.

use serde::{Deserialize, Serialize};

/// How a claim was established.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VerificationLevel {
    /// Exercised against the real CLI on a real machine, with a date.
    Measured,
    /// Taken from the vendor's documentation, unrun. Believed, not verified.
    Documented,
    /// Nobody has established it either way. The value is the conservative default.
    Unverified,
}

/// The evidence behind one capability value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Verification {
    pub level: VerificationLevel,
    /// ISO date the claim was last established, or `None` for an unverified default.
    pub as_of: Option<String>,
    /// Where it came from and — for anything short of `measured` — what has to be run to promote it.
    pub note: String,
}

impl Verification {
    pub fn measured(as_of: &str, note: &str) -> Self {
        Self {
            level: VerificationLevel::Measured,
            as_of: Some(as_of.to_string()),
            note: note.to_string(),
        }
    }

    pub fn documented(as_of: &str, note: &str) -> Self {
        Self {
            level: VerificationLevel::Documented,
            as_of: Some(as_of.to_string()),
            note: note.to_string(),
        }
    }

    pub fn unverified(note: &str) -> Self {
        Self {
            level: VerificationLevel::Unverified,
            as_of: None,
            note: note.to_string(),
        }
    }

    /// `true` only for a claim exercised against a running binary.
    pub fn is_measured(&self) -> bool {
        self.level == VerificationLevel::Measured
    }
}

impl Default for Verification {
    fn default() -> Self {
        Self::unverified("conservative default; nothing has been measured")
    }
}

/// A capability value together with the evidence for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verified<T> {
    pub value: T,
    pub verification: Verification,
}

impl<T> Verified<T> {
    pub fn measured(value: T, as_of: &str, note: &str) -> Self {
        Self {
            value,
            verification: Verification::measured(as_of, note),
        }
    }

    pub fn documented(value: T, as_of: &str, note: &str) -> Self {
        Self {
            value,
            verification: Verification::documented(as_of, note),
        }
    }

    pub fn unverified(value: T, note: &str) -> Self {
        Self {
            value,
            verification: Verification::unverified(note),
        }
    }
}

impl<T: Default> Default for Verified<T> {
    fn default() -> Self {
        Self {
            value: T::default(),
            verification: Verification::default(),
        }
    }
}

/// `pty` (a TUI for humans) or `stream` (pipes carrying the CLI's own JSONL).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Pty,
    Stream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalChannel {
    PermissionPromptTool,
    SettingsRules,
    #[default]
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompactTransport {
    #[default]
    Stream,
    Print,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImageInput {
    Inline,
    SpawnFlag,
    #[default]
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuotaProbe {
    Cli,
    Api,
    #[default]
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SpendProbe {
    #[default]
    None,
    Cli,
    ConfigCache,
    Stream,
}

/// Does the stream transport hold a conversation on stdin, or read one prompt and stop?
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamPrompts {
    Conversation,
    /// Conservative: `once` never writes a second prompt into a pipe that may be closed.
    #[default]
    Once,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptDuringTurn {
    Steers,
    Queued,
    #[default]
    Unmeasured,
}

/// Whether one assistant-text event is a whole message or a fragment of one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFraming {
    /// The safe default: a wrongly-`message` stream shows extra rows; a wrongly-`delta` one destroys text.
    #[default]
    Message,
    Delta,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Metering {
    Transcript,
    Stream,
    /// `unknown` downstream, never zero.
    #[default]
    None,
}

/// Every capability the scheduler reads, each with its own evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdapterCapabilities {
    pub transports: Verified<Vec<Transport>>,
    pub permission_modes: Verified<Vec<String>>,
    /// `None` is a real answer: such an adapter is never offered a quality review.
    pub read_only_permission_mode: Verified<Option<String>>,
    pub classifier_backed_auto: Verified<bool>,
    pub approval_channel: Verified<ApprovalChannel>,
    pub manual_compact: Verified<bool>,
    pub compact_transport: Verified<CompactTransport>,
    /// Whether the CLI exposes flags to raise/set its vendor auto-compact ceiling.
    pub autocompact_ceiling: Verified<bool>,
    pub resume_session: Verified<bool>,
    pub fork_session: Verified<bool>,
    pub native_worktree: Verified<bool>,
    pub image_input: Verified<ImageInput>,
    pub mcp: Verified<bool>,
    pub agent_cli: Verified<bool>,
    pub selectable_effort: Verified<bool>,
    pub custom_orchestrator: Verified<bool>,
    pub quota_probe: Verified<QuotaProbe>,
    pub spend_probe: Verified<SpendProbe>,
    pub stream_prompts: Verified<StreamPrompts>,
    pub prompt_during_turn: Verified<PromptDuringTurn>,
    pub output_framing: Verified<OutputFraming>,
    pub streams_partial_output: Verified<bool>,
    pub mints_session_id: Verified<bool>,
    pub metering: Verified<Metering>,
    /// `None` means no limit.
    pub max_accounts: Verified<Option<u32>>,
}

impl Default for AdapterCapabilities {
    fn default() -> Self {
        Self {
            // ⚠️ PTY only: a stream transport needs a decoder, and none is assumed.
            transports: Verified::unverified(vec![Transport::Pty], "conservative default"),
            permission_modes: Verified::unverified(vec!["default".to_string()], "conservative default"),
            read_only_permission_mode: Verified::default(),
            classifier_backed_auto: Verified::default(),
            approval_channel: Verified::default(),
            manual_compact: Verified::default(),
            compact_transport: Verified::default(),
            autocompact_ceiling: Verified::default(),
            resume_session: Verified::default(),
            fork_session: Verified::default(),
            native_worktree: Verified::default(),
            image_input: Verified::default(),
            mcp: Verified::default(),
            agent_cli: Verified::default(),
            selectable_effort: Verified::default(),
            custom_orchestrator: Verified::default(),
            quota_probe: Verified::default(),
            spend_probe: Verified::default(),
            stream_prompts: Verified::default(),
            prompt_during_turn: Verified::default(),
            output_framing: Verified::default(),
            streams_partial_output: Verified::default(),
            mints_session_id: Verified::default(),
            metering: Verified::default(),
            // ⚠️ One account: claiming a fleet where the vendor keeps one keyring identity would
            // quietly share one account's quota between two workers.
            max_accounts: Verified::unverified(Some(1), "conservative default"),
        }
    }
}

impl AdapterCapabilities {
    pub fn supports(&self, transport: Transport) -> bool {
        self.transports.value.contains(&transport)
    }

    pub fn has_permission_mode(&self, mode: &str) -> bool {
        self.permission_modes.value.iter().any(|m| m == mode)
    }

    /// Every `(name, verification)` pair, so Doctor can list exactly what is measured and what is not.
    pub fn verifications(&self) -> Vec<(&'static str, &Verification)> {
        vec![
            ("transports", &self.transports.verification),
            ("permissionModes", &self.permission_modes.verification),
            ("readOnlyPermissionMode", &self.read_only_permission_mode.verification),
            ("classifierBackedAuto", &self.classifier_backed_auto.verification),
            ("approvalChannel", &self.approval_channel.verification),
            ("manualCompact", &self.manual_compact.verification),
            ("compactTransport", &self.compact_transport.verification),
            ("autocompactCeiling", &self.autocompact_ceiling.verification),
            ("resumeSession", &self.resume_session.verification),
            ("forkSession", &self.fork_session.verification),
            ("nativeWorktree", &self.native_worktree.verification),
            ("imageInput", &self.image_input.verification),
            ("mcp", &self.mcp.verification),
            ("agentCli", &self.agent_cli.verification),
            ("selectableEffort", &self.selectable_effort.verification),
            ("customOrchestrator", &self.custom_orchestrator.verification),
            ("quotaProbe", &self.quota_probe.verification),
            ("spendProbe", &self.spend_probe.verification),
            ("streamPrompts", &self.stream_prompts.verification),
            ("promptDuringTurn", &self.prompt_during_turn.verification),
            ("outputFraming", &self.output_framing.verification),
            ("streamsPartialOutput", &self.streams_partial_output.verification),
            ("mintsSessionId", &self.mints_session_id.verification),
            ("metering", &self.metering.verification),
            ("maxAccounts", &self.max_accounts.verification),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_table_is_conservative_and_unverified() {
        let caps = AdapterCapabilities::default();
        assert_eq!(caps.transports.value, vec![Transport::Pty]);
        assert!(!caps.supports(Transport::Stream));
        assert!(!caps.mcp.value);
        assert!(!caps.agent_cli.value);
        assert!(!caps.resume_session.value);
        assert!(!caps.fork_session.value);
        assert!(!caps.selectable_effort.value);
        assert!(!caps.manual_compact.value);
        assert!(!caps.autocompact_ceiling.value);
        assert!(!caps.streams_partial_output.value);
        assert!(!caps.mints_session_id.value);
        assert!(!caps.classifier_backed_auto.value);
        assert_eq!(caps.read_only_permission_mode.value, None);
        assert_eq!(caps.image_input.value, ImageInput::None);
        assert_eq!(caps.approval_channel.value, ApprovalChannel::None);
        assert_eq!(caps.metering.value, Metering::None);
        assert_eq!(caps.stream_prompts.value, StreamPrompts::Once);
        assert_eq!(caps.output_framing.value, OutputFraming::Message);
        assert_eq!(caps.prompt_during_turn.value, PromptDuringTurn::Unmeasured);
        assert_eq!(caps.max_accounts.value, Some(1));
        let all = caps.verifications();
        assert_eq!(all.len(), 25);
        for (name, v) in all {
            assert_eq!(v.level, VerificationLevel::Unverified, "{name}");
            assert!(v.as_of.is_none(), "{name}");
            assert!(!v.is_measured());
        }
    }

    #[test]
    fn serializes_with_wire_spellings() {
        assert_eq!(serde_json::to_value(ImageInput::SpawnFlag).unwrap(), "spawn-flag");
        assert_eq!(serde_json::to_value(SpendProbe::ConfigCache).unwrap(), "config-cache");
        assert_eq!(
            serde_json::to_value(ApprovalChannel::PermissionPromptTool).unwrap(),
            "permission_prompt_tool"
        );
        let v = serde_json::to_value(Verified::measured(true, "2026-08-25", "ran it")).unwrap();
        assert_eq!(v["value"], true);
        assert_eq!(v["verification"]["level"], "measured");
        assert_eq!(v["verification"]["asOf"], "2026-08-25");
    }
}
