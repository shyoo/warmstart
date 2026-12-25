//! CLI adapter engine, verified capabilities, command builders, and stream JSONL parsers.
//!
//! Populated in Wave 2 (Phase 3).

#[derive(Debug, thiserror::Error)]
pub enum AdapterError {
    #[error("{0}")]
    Message(String),
}
