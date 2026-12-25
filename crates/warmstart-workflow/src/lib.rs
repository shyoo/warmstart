//! Task lifecycle, atomic split/delegation, cross-adapter peer quality review, and landing coordinator.
//!
//! Populated in Wave 3 (Phase 4).

#[derive(Debug, thiserror::Error)]
pub enum WorkflowError {
    #[error("{0}")]
    Message(String),
}
