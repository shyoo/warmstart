//! Native Rust `warmstart-mcp` stdio MCP server replacing `src/mcp/`.
//!
//! Drop-in replacement for `src/mcp/index.ts`, `src/mcp/payload.ts`, and `src/mcp/workertools.ts`
//! at baseline `v0.3.18`.

pub mod config;
pub mod payload;
pub mod rpc;
pub mod schedule;
pub mod server;
pub mod tools;

use std::io::{self, BufReader};
use std::sync::Arc;
use std::time::Duration;

use config::{app_env, Tier};
use rpc::DaemonRpcClient;
use server::{McpServer, ServerConfig};

/// Default heartbeat interval for held RPC calls when the caller provides `_meta.progressToken`.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

/// Run the MCP server over process stdin/stdout using daemon-assigned environment variables.
pub fn run_stdio() -> io::Result<()> {
    let config = ServerConfig {
        tier: Tier::from_env(),
        session_id: app_env("SESSION_ID").unwrap_or_default(),
        heartbeat_interval: HEARTBEAT_INTERVAL,
        server_version: env!("CARGO_PKG_VERSION").to_string(),
    };
    let rpc = Arc::new(DaemonRpcClient::from_env());
    let server = McpServer::new(config, rpc);
    let stdin = io::stdin();
    let stdout = io::stdout();
    server.serve(BufReader::new(stdin.lock()), stdout)
}
