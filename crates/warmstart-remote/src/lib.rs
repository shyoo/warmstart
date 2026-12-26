//! Remote and mobile PWA pairing, auth, RPC policy, and HTTP server.
//!
//! Ported from `src/daemon/remote/` and `src/daemon/api/remote.ts` at baseline `v0.3.18`.

pub mod config;
pub mod desktoppolicy;
pub mod devices;
pub mod pairing;
pub mod policy;
pub mod server;
pub mod state;

mod crypto;

use thiserror::Error;

pub use state::RemoteStatus;

/// Maximum request body size accepted on the remote HTTP surface (4 MB).
pub const MAX_REMOTE_BODY_BYTES: usize = 4 * 1024 * 1024;

pub type Result<T> = std::result::Result<T, RemoteError>;

#[derive(Debug, Error)]
pub enum RemoteError {
    #[error("{0}")]
    Message(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Db(#[from] warmstart_db::DbError),
}

/// Current wall-clock time in Unix milliseconds.
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
