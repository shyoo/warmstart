//! Remote and mobile PWA pairing, auth, RPC policy, and HTTP server (Wave 4 scaffold).

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum request body size accepted on the remote HTTP surface (4 MB).
pub const MAX_REMOTE_BODY_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum RemoteError {
    #[error("{0}")]
    Message(String),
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

/// Minimal remote server status snapshot (expanded in Wave 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteStatus {
    pub enabled: bool,
    pub running: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_status_serializes_camel_case() {
        let status = RemoteStatus {
            enabled: false,
            running: false,
        };
        let value = serde_json::to_value(&status).expect("serialize status");
        assert_eq!(value["enabled"], false);
        assert_eq!(value["running"], false);
        assert_eq!(MAX_REMOTE_BODY_BYTES, 4 * 1024 * 1024);
    }
}
