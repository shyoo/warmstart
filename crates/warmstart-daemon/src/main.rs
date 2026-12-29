//! Entry point for Rust `orchestratord`.

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;
use warmstart_daemon::{DaemonConfig, DaemonError};

fn main() {
    let worker_threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 4))
        .unwrap_or(2);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .max_blocking_threads(32)
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");
    rt.block_on(async_main());
}

async fn async_main() {
    let (data_root, _) = warmstart_daemon::paths::resolve_data_dir(None);
    let logs_dir = warmstart_daemon::paths::DaemonPaths::new(data_root).logs();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let file_layer = warmstart_daemon::lifecycle::DailyFileLogLayer::new(logs_dir);
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(file_layer)
        .init();

    let daemon = match warmstart_daemon::lifecycle::start_daemon(DaemonConfig::default()).await {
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
