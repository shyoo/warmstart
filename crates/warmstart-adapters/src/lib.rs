//! CLI adapter engine, verified capabilities, command builders, and stream JSONL parsers.
//!
//! Ports `src/daemon/adapters/{types,index,claude-code,openai-compatible,antigravity-cli,muse-code}.ts`
//! and `src/daemon/stream.ts` at baseline `v0.3.18`.
//!
//! ⛔ Invariants this crate holds (AGENTS.md / `docs/architecture.md` §4):
//! - **Never branch on an adapter or mode name** outside a concrete adapter in [`adapters`]. The
//!   scheduler reads [`capabilities::AdapterCapabilities`] and [`spec::AdapterPolicy`].
//! - **Every capability carries its evidence** ([`capabilities::Verification`]); the default table
//!   is the conservative one.
//! - **A spawned CLI gets the scrubbed `warmstart_os::spawn_env()`**, never a copy of `process.env`.
//! - **`--print` never runs under a PTY**; [`registry::plan`] refuses such a plan.
//! - **The transcript is for the machine**: stream decoding reads each CLI's declared JSONL, and the
//!   only screen reading here ([`trust`]) may answer nothing but "a dialog is in the way".

pub mod adapters;
pub mod capabilities;
pub mod registry;
pub mod spawn;
pub mod spec;
pub mod stream;
pub mod trust;

pub use capabilities::{AdapterCapabilities, Transport, Verification, VerificationLevel, Verified};
pub use registry::{plan, stream_parser, Adapter, AdapterRegistry, SessionContextReading};
pub use spawn::{
    parse_mcp_config, Attachment, AttachmentKind, InlineImage, McpServerSpec, OrchestratorPreset, PlanContext, SpawnPlan,
    SpawnRequest,
};
pub use spec::{
    AdapterFirstRun, AdapterInfo, AdapterLogin, AdapterPolicy, HeadlessAuthority, UsageRefresh,
    UsageRefreshAnswer, WrapUpProtocol,
};
pub use stream::{turn_reply, DecodeOptions, StreamDecoder, StreamEvent, StreamParser, StreamUsage, TurnReply};
pub use trust::{detect_for, detect_trust_prompt, TrustPrompt};

#[derive(Debug, thiserror::Error)]
pub enum AdapterError {
    #[error("{0}")]
    Message(String),
    #[error("'{0}' is not on PATH")]
    NotOnPath(String),
    #[error("unknown adapter '{0}'")]
    Unknown(String),
    #[error("an adapter with id '{0}' is already registered")]
    Duplicate(String),
    #[error("adapter '{adapter}' does not declare the {transport:?} transport")]
    UnsupportedTransport { adapter: String, transport: Transport },
    #[error("adapter '{adapter}' built a PTY plan carrying headless flag '{flag}', which will not start under a PTY")]
    HeadlessFlagUnderPty { adapter: String, flag: String },
}

#[cfg(test)]
mod tests;
