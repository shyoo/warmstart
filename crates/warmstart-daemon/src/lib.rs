//! Rust `orchestratord` HTTP/WebSocket daemon server, lifecycle manager, and core RPC handlers.
//!
//! Populated in Wave 3 (Phase 4).

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("{0}")]
    Message(String),
}
