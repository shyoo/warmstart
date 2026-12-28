//! Live session execution, scoped `/agent` bearer auth, stall detection, and compaction guard.
//!
//! Modules:
//! - [`agent_auth`] — per-session `/agent` bearer tokens, allowlist, origin check, and rate limit.
//! - [`peephole`] — in-memory bounded `task.activity` ring buffer and closing-reply tracker.
//! - [`compaction`] — ask-with-evidence compaction anti-loop guard.
//! - [`stall`] — stall detector integrating `warmstart_os::stall`.
//! - [`events`] — structured `RunnerEvent` payloads (`session.*`, `task.activity`).
//! - [`session`] — live stream & PTY session registry separating worker from session.

pub mod agent_auth;
pub mod compaction;
pub mod events;
pub mod peephole;
pub mod session;
pub mod stall;
pub mod streamlog;

pub use agent_auth::{
    constant_time_eq, is_agent_method, is_allowed_ask_origin, AgentGateVerdict, AgentTokenStore,
    AGENT_ASK_ORIGINS, AGENT_CALLS_PER_MINUTE, AGENT_CLI_COMMAND, AGENT_METHODS,
    RATE_LIMIT_WINDOW_MS,
};
pub use compaction::{
    AskDecision, ClockMoveKind, CompactionGuard, MoveOutcome, PendingAsk, SessionEvidence,
    COMPACTION_GRACE_MS, COMPACT_SETTLE_MS, KEEPALIVE_SETTLE_MS, MAX_MOVE_ATTEMPTS,
};
pub use events::{RunnerEvent, SessionState};
pub use peephole::{
    prose_of, ActivityEntry, OutputFraming, PeepholeBuffer, TaskActivityEvent, DEFAULT_RUN_KEEP,
    DEFAULT_TASK_KEEP, MAX_LINE_CHARS, REPLY_KEEP_CHARS,
};
pub use session::{
    is_request_evidence, PtySpawnSpec, SessionRecord, SessionRegistry, StreamSpawnSpec,
    DIAGNOSTIC_CHARS, DIAGNOSTIC_LINES, FINISHED_SESSIONS_LIMIT, SCROLLBACK_BYTES,
};
pub use stall::{StallDetector, StallVerdict};
pub use streamlog::{
    describe_stream, init_line, SessionStreamLine, SpawnAsked, StreamLineDraft, StreamLineKind,
    StreamLineTone, STREAM_LOG_LINES,
};

#[derive(Debug, thiserror::Error)]
pub enum RunnerError {
    #[error("{0}")]
    Message(String),
    #[error("session '{0}' not found")]
    NotFound(String),
    #[error("PTY error: {0}")]
    Pty(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Adapter(#[from] warmstart_adapters::AdapterError),
    #[error(transparent)]
    Db(#[from] warmstart_db::DbError),
}
