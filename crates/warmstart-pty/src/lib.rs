//! Cross-platform PTY / ConPTY wrapper and terminal query responder.
//!
//! Populated in Wave 1 (Gate 0 Spike A + `termquery` responder + bounded backscroll buffer).

#[derive(Debug, thiserror::Error)]
pub enum PtyError {
    #[error("{0}")]
    Message(String),
}
