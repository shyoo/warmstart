//! Live session execution, scoped `/agent` bearer auth, stall detection, and compaction guard.
//!
//! Populated in Wave 3 (Phase 4).

#[derive(Debug, thiserror::Error)]
pub enum RunnerError {
    #[error("{0}")]
    Message(String),
}
