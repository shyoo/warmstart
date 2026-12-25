//! Startup and graceful shutdown lifecycle for Rust `orchestratord`.
//!
//! Sequence mirrors `src/daemon/index.ts`:
//! 1. Resolve data directory (and adopt legacy directory when not overridden).
//! 2. Acquire single-instance lockfile via `warmstart_os::lock` (never kill any process).
//! 3. Open SQLite WAL store (`warmstart-db`) and repoint legacy worker isolation roots.
//! 4. Load versioned cost models and built-in adapters.
//! 5. Bind loopback HTTP/WS server on `127.0.0.1:<port>`.
//! 6. Atomically publish `<dataDir>/orchestratord.json` (mode `0600` on Unix).
//! 7. On shutdown, drain HTTP/WS server, remove `orchestratord.json` only if owned, and drop lock.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{broadcast, watch};
use uuid::Uuid;
use warmstart_adapters::AdapterRegistry;
use warmstart_cost::{CostModelCatalog, CostModelSource};
use warmstart_db::Db;
use warmstart_os::lock::{acquire_lock, LockAttempt, LockGuard};
use warmstart_protocol::DaemonEndpoint;

use crate::paths::{
    adopt_legacy_data_dir, clear_endpoint_if_owned, legacy_data_dirs, publish_endpoint,
    resolve_data_dir, DaemonPaths,
};
use crate::performance::{now_ms, TimingMetrics};
use crate::rpc::{AgentAuthHandler, RpcState};
use crate::server::DaemonServer;
use crate::DaemonError;

const EVENTS_CHANNEL_CAPACITY: usize = 512;

/// Configuration for launching a Rust `orchestratord` instance.
#[derive(Clone)]
pub struct DaemonConfig {
    pub data_dir: Option<PathBuf>,
    pub port: u16,
    pub token: Option<String>,
    pub version: String,
    pub cost_models_dirs: Vec<PathBuf>,
    pub agent_auth: Option<Arc<dyn AgentAuthHandler>>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            data_dir: None,
            port: 0,
            token: None,
            version: env!("CARGO_PKG_VERSION").to_string(),
            cost_models_dirs: Vec::new(),
            agent_auth: None,
        }
    }
}

/// Live handle owning a running `orchestratord` instance, its lockfile, and its endpoint file.
pub struct RunningDaemon {
    pub paths: DaemonPaths,
    pub addr: SocketAddr,
    pub port: u16,
    pub token: String,
    pub version: String,
    pub started_at: i64,
    pub db: Arc<Db>,
    pub rpc_state: RpcState,
    server: DaemonServer,
    lock: Option<LockGuard>,
}

/// Start a daemon instance on `127.0.0.1:<config.port>`.
pub async fn start_daemon(config: DaemonConfig) -> Result<RunningDaemon, DaemonError> {
    let (root, is_override) = resolve_data_dir(config.data_dir.as_deref());
    let paths = DaemonPaths::new(root);
    let legacy_dirs = if is_override {
        Vec::new()
    } else {
        legacy_data_dirs()
    };

    if !is_override {
        let report = adopt_legacy_data_dir(&paths.root, &legacy_dirs);
        if let Some(from) = report.adopted_from {
            tracing::info!(
                "adopted legacy data dir {} -> {} ({} moved)",
                from.display(),
                paths.root.display(),
                report.moved_entries.len()
            );
        }
    }

    std::fs::create_dir_all(&paths.root)?;

    let lock = match acquire_lock(paths.lock()) {
        LockAttempt::Acquired(guard) => guard,
        LockAttempt::Contended { reason, .. } => {
            return Err(DaemonError::AlreadyRunning(reason));
        }
    };

    let started_at = now_ms();
    let db = Arc::new(Db::open(paths.db())?);
    if !legacy_dirs.is_empty() {
        let repointed = db.repoint_isolation_roots(&paths.root, &legacy_dirs)?;
        if repointed > 0 {
            tracing::info!("repointed {repointed} worker isolation root(s) after migration");
        }
    }

    let mut cost_dirs = vec![(paths.cost_models(), CostModelSource::User)];
    for dir in &config.cost_models_dirs {
        cost_dirs.push((dir.clone(), CostModelSource::Bundled));
    }
    let cost_models = Arc::new(
        CostModelCatalog::load_from_dirs(cost_dirs)
            .map_err(|e| DaemonError::Message(e.to_string()))?,
    );
    let adapters = Arc::new(AdapterRegistry::builtin());
    let timings = Arc::new(TimingMetrics::default());
    let (events_tx, _) = broadcast::channel(EVENTS_CHANNEL_CAPACITY);
    let (shutdown_tx, _) = watch::channel(false);

    let token = config
        .token
        .unwrap_or_else(|| format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()));

    let rpc_state = RpcState {
        db: Arc::clone(&db),
        cost_models,
        adapters,
        timings,
        events_tx,
        version: config.version.clone(),
        started_at,
        shutdown_tx: shutdown_tx.clone(),
        data_dir: paths.root.clone(),
    };

    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), config.port);
    let server = DaemonServer::bind(
        bind_addr,
        Arc::<str>::from(token.as_str()),
        rpc_state.clone(),
        config.agent_auth,
        shutdown_tx,
    )
    .await?;

    let endpoint = DaemonEndpoint {
        pid: std::process::id(),
        port: server.port,
        token: token.clone(),
        version: config.version.clone(),
        started_at,
    };
    if let Err(err) = publish_endpoint(&paths.endpoint(), &endpoint) {
        server.shutdown().await;
        drop(lock);
        return Err(err);
    }

    tracing::info!(
        "orchestratord {} ready (pid {}, port {}, data {})",
        config.version,
        std::process::id(),
        endpoint.port,
        paths.root.display()
    );

    Ok(RunningDaemon {
        paths,
        addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), endpoint.port),
        port: endpoint.port,
        token,
        version: config.version,
        started_at,
        db,
        rpc_state,
        server,
        lock: Some(lock),
    })
}

impl RunningDaemon {
    /// Request graceful shutdown and clean up owned endpoint + lockfile.
    pub async fn shutdown(mut self) {
        let endpoint_path = self.paths.endpoint();
        let pid = std::process::id();
        let token = self.token.clone();
        self.server.shutdown().await;
        let _ = clear_endpoint_if_owned(&endpoint_path, pid, &token);
        drop(self.lock.take());
    }

    /// Wait until shutdown is triggered (e.g. via `daemon.stop`), then clean up.
    pub async fn wait_for_shutdown(mut self) {
        let endpoint_path = self.paths.endpoint();
        let pid = std::process::id();
        let token = self.token.clone();
        self.server.wait_for_shutdown().await;
        let _ = clear_endpoint_if_owned(&endpoint_path, pid, &token);
        drop(self.lock.take());
    }
}
