//! Startup and graceful shutdown lifecycle for Rust `orchestratord`.
//!
//! Sequence mirrors `src/daemon/index.ts`:
//! 1. Resolve data directory (and adopt legacy directory when not overridden).
//! 2. Acquire single-instance lockfile via `warmstart_os::lock` (never kill any process).
//! 3. Open SQLite WAL store (`warmstart-db`) and repoint legacy worker isolation roots.
//! 4. Load versioned cost models, built-in adapters, and `warmstart-runner` session registry.
//! 5. Bind loopback HTTP/WS server on `127.0.0.1:<port>` with `/agent` auth separated,
//!    then restore the configured remote HTTP listener.
//! 6. Start runner event bridge + zero-token scheduler loop (`Notify` + interval).
//! 7. Atomically publish `<dataDir>/orchestratord.json` (mode `0600` on Unix).
//! 8. On shutdown, drain both listeners, stop scheduler and event bridge, close sessions, remove
//!    `orchestratord.json` only if owned, and drop the lockfile.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;
use warmstart_adapters::AdapterRegistry;
use warmstart_cost::{CostModelCatalog, CostModelSource};
use warmstart_db::Db;
use warmstart_os::lock::{acquire_lock, LockAttempt, LockGuard};
use warmstart_protocol::DaemonEndpoint;
use warmstart_runner::{AgentTokenStore, SessionRegistry};

use crate::agent_bridge::RunnerAgentAuth;
use crate::paths::{
    adopt_legacy_data_dir, clear_endpoint_if_owned, legacy_data_dirs, publish_endpoint,
    resolve_data_dir, DaemonPaths,
};
use crate::performance::{now_ms, TimingMetrics};
use crate::rpc::{AgentAuthHandler, RpcState};
use crate::scheduler_loop::{SchedulerLoop, DEFAULT_SCHEDULER_INTERVAL_MS};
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
    pub rpc_state: Arc<RpcState>,
    server: DaemonServer,
    scheduler: Option<SchedulerLoop>,
    event_bridge: Option<JoinHandle<()>>,
    lock: Option<LockGuard>,
}

/// Discover bundled `costmodels/` directories when callers do not pass explicit paths.
///
/// Checks `WARMSTART_COSTMODELS_DIR`, walks up to 4 parent levels from `current_exe()`
/// (covering `target/debug/warmstart-daemon` -> repo root and packaged `resources/costmodels`),
/// and checks `<cwd>/costmodels`. Deduplicates via `warmstart_os::fspath::same_path`.
fn discover_bundled_cost_models_dirs() -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut push_unique = |candidate: PathBuf| {
        if candidate.is_dir()
            && !found
                .iter()
                .any(|existing| warmstart_os::fspath::same_path(existing, &candidate))
        {
            found.push(candidate);
        }
    };

    if let Some(env_dir) = std::env::var_os("WARMSTART_COSTMODELS_DIR") {
        let s = env_dir.to_string_lossy();
        if !s.trim().is_empty() {
            push_unique(PathBuf::from(env_dir));
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        let mut cursor = exe.parent();
        for _ in 0..4 {
            let Some(dir) = cursor else { break };
            push_unique(dir.join("costmodels"));
            push_unique(dir.join("resources").join("costmodels"));
            cursor = dir.parent();
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        push_unique(cwd.join("costmodels"));
    }

    found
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
    let bundled_dirs = if config.cost_models_dirs.is_empty() {
        discover_bundled_cost_models_dirs()
    } else {
        config.cost_models_dirs.clone()
    };
    for dir in bundled_dirs {
        cost_dirs.push((dir, CostModelSource::Bundled));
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

    let agent_tokens = Arc::new(AgentTokenStore::with_daemon_token(token.clone()));
    let sessions = Arc::new(SessionRegistry::new(agent_tokens, Some(Arc::clone(&db))));

    let rpc_state = Arc::new(RpcState::new(
        Arc::clone(&db),
        cost_models,
        adapters,
        Arc::clone(&sessions),
        timings,
        events_tx,
        config.version.clone(),
        started_at,
        shutdown_tx.clone(),
        paths.root.clone(),
    ));

    let agent_auth: Arc<dyn AgentAuthHandler> = config
        .agent_auth
        .unwrap_or_else(|| Arc::new(RunnerAgentAuth::new(Arc::clone(&sessions), Arc::clone(&db))));

    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), config.port);
    let server = DaemonServer::bind(
        bind_addr,
        Arc::<str>::from(token.as_str()),
        rpc_state.as_ref().clone(),
        Some(agent_auth),
        shutdown_tx.clone(),
    )
    .await?;

    rpc_state.set_agent_url(format!("http://127.0.0.1:{}/agent", server.port));

    let endpoint = DaemonEndpoint {
        pid: std::process::id(),
        port: server.port,
        token: token.clone(),
        version: config.version.clone(),
        started_at,
    };
    if rpc_state.remote_state.start(&rpc_state).await.is_err() {
        tracing::warn!("could not start the configured remote HTTP listener");
    }
    if let Err(err) = publish_endpoint(&paths.endpoint(), &endpoint) {
        server.shutdown().await;
        rpc_state.remote_state.shutdown().await;
        drop(lock);
        return Err(err);
    }

    // Bridge RunnerEvent broadcasts onto the daemon WebSocket `/events` hub.
    let mut runner_rx = sessions.subscribe();
    let mut bridge_shutdown = shutdown_tx.subscribe();
    let bridge_state = rpc_state.clone();
    let event_bridge = tokio::spawn(async move {
        loop {
            tokio::select! {
                ev = runner_rx.recv() => {
                    match ev {
                        Ok(event) => {
                            if let Ok(value) = serde_json::to_value(&event) {
                                bridge_state.broadcast(&value);
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                changed = bridge_shutdown.changed() => {
                    if changed.is_err() || *bridge_shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });

    // Zero-token background scheduler loop.
    let scheduler = SchedulerLoop::spawn(
        rpc_state.as_ref().clone(),
        Duration::from_millis(DEFAULT_SCHEDULER_INTERVAL_MS),
        shutdown_tx.subscribe(),
    );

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
        scheduler: Some(scheduler),
        event_bridge: Some(event_bridge),
        lock: Some(lock),
    })
}

impl RunningDaemon {
    /// Request graceful shutdown and clean up background loops, live sessions, endpoint, and lockfile.
    pub async fn shutdown(self) {
        let Self {
            paths,
            token,
            rpc_state,
            server,
            scheduler,
            event_bridge,
            lock,
            ..
        } = self;
        server.shutdown().await;
        finish_teardown(paths, token, &rpc_state, scheduler, event_bridge, lock).await;
    }

    /// Wait until shutdown is triggered (e.g. via `daemon.stop`), then clean up.
    pub async fn wait_for_shutdown(self) {
        let Self {
            paths,
            token,
            rpc_state,
            server,
            scheduler,
            event_bridge,
            lock,
            ..
        } = self;
        server.wait_for_shutdown().await;
        finish_teardown(paths, token, &rpc_state, scheduler, event_bridge, lock).await;
    }
}

async fn finish_teardown(
    paths: DaemonPaths,
    token: String,
    rpc_state: &RpcState,
    scheduler: Option<SchedulerLoop>,
    event_bridge: Option<JoinHandle<()>>,
    lock: Option<LockGuard>,
) {
    rpc_state.remote_state.shutdown().await;
    for s in rpc_state.sessions.list_live() {
        rpc_state.sessions.close_session(&s.session_id);
    }
    if let Some(sched) = scheduler {
        sched.stop().await;
    }
    if let Some(bridge) = event_bridge {
        let _ = bridge.await;
    }
    let endpoint_path = paths.endpoint();
    let pid = std::process::id();
    let _ = clear_endpoint_if_owned(&endpoint_path, pid, &token);
    drop(lock);
}
