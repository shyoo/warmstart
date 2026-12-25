//! Git, Jujutsu (`jj`), and worktree pool engine.
//!
//! Populated in Wave 2 (Phase 2).

#[derive(Debug, thiserror::Error)]
pub enum VcsError {
    #[error("{0}")]
    Message(String),
}
