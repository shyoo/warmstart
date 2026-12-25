//! Native cross-platform OS primitives replacing shell/PowerShell probes.
//!
//! Populated in Wave 1 (`fspath`, `which`, `spawn_env`, `cow`, `lock`, `stall`).

#[derive(Debug, thiserror::Error)]
pub enum OsError {
    #[error("{0}")]
    Message(String),
}
