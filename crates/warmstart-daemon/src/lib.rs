//! Rust `orchestratord` HTTP/WebSocket daemon server, lifecycle manager, and core RPC handlers.

use std::net::SocketAddr;

pub mod lifecycle;
pub mod paths;
pub mod performance;
pub mod rpc;
pub mod server;

pub use lifecycle::{start_daemon, DaemonConfig, RunningDaemon};
pub use paths::{
    adopt_legacy_data_dir, clear_endpoint_if_owned, legacy_data_dirs, publish_endpoint,
    read_endpoint, resolve_data_dir, AdoptReport, DaemonPaths, APP_DIR, LEGACY_APP_DIRS,
};
pub use performance::{PerformanceSnapshot, TimingGuard, TimingMetrics, TimingRow};
pub use rpc::{dispatch_rpc, AgentAuthHandler, DenyAllAgentAuth, RpcState};
pub use server::{constant_time_eq, DaemonServer, MAX_BODY_BYTES};

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("{0}")]
    Message(String),
    #[error("orchestratord is already running: {0}")]
    AlreadyRunning(String),
    #[error("refusing to bind daemon server to non-loopback address {0}")]
    NonLoopbackBind(SocketAddr),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Db(#[from] warmstart_db::DbError),
}
