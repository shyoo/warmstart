//! Entry point for Rust `orchestratord`.

use tracing_subscriber::EnvFilter;
use warmstart_daemon::{start_daemon, DaemonConfig, DaemonError};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let daemon = match start_daemon(DaemonConfig::default()).await {
        Ok(d) => d,
        Err(DaemonError::AlreadyRunning(reason)) => {
            tracing::error!("orchestratord failed to start: {reason}");
            std::process::exit(3);
        }
        Err(err) => {
            tracing::error!("orchestratord failed to start: {err}");
            std::process::exit(1);
        }
    };

    let shutdown_tx = daemon.rpc_state.shutdown_tx.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            tracing::info!("received Ctrl+C, shutting down gracefully");
            let _ = shutdown_tx.send(true);
        }
    });

    daemon.wait_for_shutdown().await;
}
