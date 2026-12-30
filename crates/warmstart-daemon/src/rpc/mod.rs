//! Core + L2 RPC dispatch and pluggable `/agent` authentication trait.
//!
//! Handlers operate directly on `warmstart-db`, `warmstart-os`, `warmstart-vcs`, `warmstart-cost`,
//! `warmstart-adapters`, `warmstart-scheduler`, `warmstart-workflow`, `warmstart-runner`, and
//! `warmstart-remote`. Every handler error returns HTTP 200 with
//! `{ id, ok: false, error: { message } }`, matching `src/daemon/server.ts`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::{broadcast, oneshot, watch, Notify};
use warmstart_adapters::AdapterRegistry;
use warmstart_cost::CostModelCatalog;
use warmstart_db::Db;
use warmstart_protocol::{RpcRequest, RpcResponse};
use warmstart_runner::SessionRegistry;

use crate::performance::TimingMetrics;

pub mod agent;
pub mod active_time;
pub mod analytics_ext;
pub mod chat_controller;
mod conversations;
pub mod ops_ext;
pub mod projects;
pub mod projects_ext;
pub mod recurring;
pub mod remote_rpc;
pub mod sessions;
pub mod system;
pub mod tasks;
pub mod tasks_ext;
pub mod workers;
pub mod workflow;

/// Pending async question waiters keyed by question id (used by `agent.split` approval).
pub type PendingQuestionWaiters = Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>;

/// Boxed future returned by [`AgentAuthHandler::handle_agent_rpc_async`].
pub type AgentRpcFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, (u16, String)>> + Send + 'a>>;

/// Pluggable per-session `/agent` authentication & dispatch hook.
///
/// The HTTP layer calls this **before** checking the daemon bearer token, and never accepts the
/// daemon bearer token on `/agent`.
pub trait AgentAuthHandler: Send + Sync {
    /// Validate a bearer token presented on `POST /agent`, returning the owning session id.
    fn authorize_token(&self, bearer_token: &str) -> Option<String>;

    /// Handle an authorized `POST /agent` RPC call for `session_id`.
    fn handle_agent_rpc(
        &self,
        session_id: &str,
        request: &RpcRequest,
        rpc_state: &RpcState,
    ) -> Result<Value, (u16, String)>;

    /// Async variant enabling awaiting handlers (such as `agent.split`) over `POST /agent`.
    fn handle_agent_rpc_async<'a>(
        &'a self,
        session_id: String,
        request: RpcRequest,
        rpc_state: RpcState,
    ) -> AgentRpcFuture<'a> {
        Box::pin(async move { self.handle_agent_rpc(&session_id, &request, &rpc_state) })
    }
}

/// Default `/agent` handler that denies every token (fail-closed when no runner is attached).
#[derive(Debug, Default)]
pub struct DenyAllAgentAuth;

impl AgentAuthHandler for DenyAllAgentAuth {
    fn authorize_token(&self, _bearer_token: &str) -> Option<String> {
        None
    }

    fn handle_agent_rpc(
        &self,
        _session_id: &str,
        _request: &RpcRequest,
        _rpc_state: &RpcState,
    ) -> Result<Value, (u16, String)> {
        Err((401, "unauthorized".to_string()))
    }
}

/// Shared state passed to RPC handlers.
#[derive(Clone)]
pub struct RpcState {
    pub db: Arc<Db>,
    pub cost_models: Arc<CostModelCatalog>,
    pub adapters: Arc<AdapterRegistry>,
    pub sessions: Arc<SessionRegistry>,
    pub timings: Arc<TimingMetrics>,
    pub events_tx: broadcast::Sender<Arc<str>>,
    pub version: String,
    pub started_at: i64,
    pub shutdown_tx: watch::Sender<bool>,
    pub scheduler_notify: Arc<Notify>,
    pub controller_notify: Arc<Notify>,
    pub question_waiters: PendingQuestionWaiters,
    pub remote_state: Arc<remote_rpc::RemoteRpcState>,
    pub agent_url: Arc<Mutex<Option<String>>>,
    pub data_dir: PathBuf,
    pub runtime_tracker: crate::runtime::RuntimeTracker,
    pub check_cache: crate::runtime::auto_land::CheckPassCache,
    pub dispatch_override: Arc<Mutex<Option<crate::runtime::prompt_dispatch::DispatchOptions>>>,
    pub quota_poller: crate::runtime::quota_poller::QuotaPoller,
    pub transcript_tailer: crate::runtime::transcript_tailer::TranscriptTailer,
    pub pricing_cache: crate::pricing::PricingCache,
    /// Cached `(pricing_epoch, cached_at_ms, median_tokens)` for `scheduler_loop`.
    pub hist_median_cache: Arc<Mutex<Option<(u64, i64, i64)>>>,
}

impl RpcState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: Arc<Db>,
        cost_models: Arc<CostModelCatalog>,
        adapters: Arc<AdapterRegistry>,
        sessions: Arc<SessionRegistry>,
        timings: Arc<TimingMetrics>,
        events_tx: broadcast::Sender<Arc<str>>,
        version: String,
        started_at: i64,
        shutdown_tx: watch::Sender<bool>,
        data_dir: PathBuf,
    ) -> Self {
        Self {
            remote_state: Arc::new(remote_rpc::RemoteRpcState::new(Arc::clone(&db))),
            db,
            cost_models,
            adapters,
            sessions,
            timings,
            events_tx,
            version,
            started_at,
            shutdown_tx,
            scheduler_notify: Arc::new(Notify::new()),
            controller_notify: Arc::new(Notify::new()),
            question_waiters: Arc::new(Mutex::new(HashMap::new())),
            agent_url: Arc::new(Mutex::new(None)),
            data_dir,
            runtime_tracker: crate::runtime::RuntimeTracker::new(),
            check_cache: crate::runtime::auto_land::CheckPassCache::default(),
            dispatch_override: Arc::new(Mutex::new(None)),
            quota_poller: crate::runtime::quota_poller::QuotaPoller::default(),
            transcript_tailer: crate::runtime::transcript_tailer::TranscriptTailer::default(),
            pricing_cache: crate::pricing::PricingCache::default(),
            hist_median_cache: Arc::new(Mutex::new(None)),
        }
    }

    /// Broadcast a JSON event payload to all connected `/events` WebSocket clients.
    pub fn broadcast(&self, event: &Value) {
        let timer = self.timings.begin("event broadcast");
        if let Ok(payload) = serde_json::to_string(event) {
            let bytes = payload.len() as u64;
            let _ = self.events_tx.send(Arc::from(payload));
            timer.finish(false, Some(bytes));
        } else {
            timer.finish(true, None);
        }
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    pub fn nudge_scheduler(&self) {
        self.scheduler_notify.notify_one();
    }

    pub fn nudge_controller(&self) {
        self.controller_notify.notify_one();
    }

    pub fn set_agent_url(&self, url: String) {
        if let Ok(mut guard) = self.agent_url.lock() {
            *guard = Some(url);
        }
    }

    pub fn agent_url(&self) -> Option<String> {
        self.agent_url.lock().ok().and_then(|g| g.clone())
    }
}

type RpcHandler = fn(&RpcState, &str, Option<&Value>) -> Result<Value, String>;

pub(crate) fn rpc_handler(method: &str) -> Option<RpcHandler> {
    let handler = match method {
        // ---- health, daemon lifecycle, settings, adapters, cost, resources, doctor, vcs, scheduler
        "health"
        | "daemon.stop"
        | "daemon.shutdown"
        | "daemon.timings"
        | "settings.get"
        | "settings.set"
        | "settings.update"
        | "settings.delete"
        | "adapter.list"
        | "adapter.detect"
        | "fleet.list"
        | "model.options"
        | "costmodel.list"
        | "cost.models"
        | "cost.lookup"
        | "cost.priceWindow"
        | "cost.listPrice"
        | "cost.objectives"
        | "cost.report"
        | "resource.list"
        | "doctor.run"
        | "vcs.status"
        | "vcs.cowProbe"
        | "vcs.adapters"
        | "scheduler.tick" => system::dispatch,

        // ---- projects
        "project.list"
        | "project.get"
        | "project.add"
        | "project.rename"
        | "project.archive"
        | "project.unarchive"
        | "project.delete"
        | "project.setPolicy"
        | "project.reload"
        | "project.migrateVcs" => projects::dispatch,

        // ---- tasks
        "task.list"
        | "task.get"
        | "task.create"
        | "task.plan"
        | "task.update"
        | "task.cancel"
        | "task.resume"
        | "task.deleteCheck"
        | "task.delete"
        | "task.message"
        | "task.resolve"
        | "task.estimate"
        | "task.diffSummary"
        | "task.diffFile"
        | "task.fileContent"
        | "task.landConversation" => tasks::dispatch,

        // ---- workers & quota
        "worker.list"
        | "worker.get"
        | "worker.create"
        | "worker.update"
        | "worker.retire"
        | "worker.probe"
        | "worker.warmUsage"
        | "quota.record"
        | "quota.latest"
        | "quota.resetSummary"
        | "quota.history" => workers::dispatch,

        // ---- sessions
        "session.list" | "session.spawn" | "session.backscroll" | "session.close" => {
            sessions::dispatch
        }

        // ---- questions & approvals
        "question.ask"
        | "question.list"
        | "question.answer"
        | "approval.list"
        | "approval.listRules"
        | "approval.addRule"
        | "approval.answer" => workflow::dispatch,

        // ---- agent.* surface
        "agent.complete"
        | "agent.awaitHuman"
        | "agent.turnComplete"
        | "agent.waitWorkers"
        | "agent.createTask"
        | "agent.split"
        | "agent.depend"
        | "agent.handoff"
        | "agent.projectList"
        | "agent.taskRead"
        | "agent.taskList"
        | "agent.taskResume"
        | "agent.taskModify"
        | "agent.projectSettings"
        | "agent.delegationStatus" => agent::dispatch,

        // ---- recurring tasks
        "recurring.list"
        | "recurring.get"
        | "recurring.create"
        | "recurring.update"
        | "recurring.pause"
        | "recurring.resume"
        | "recurring.runNow"
        | "recurring.delete"
        | "agent.recurringList"
        | "agent.recurringCreate"
        | "agent.recurringUpdate" => recurring::dispatch,

        // ---- chat & controller
        "chat.history" | "chat.send" | "controller.report" | "controller.drain" => {
            chat_controller::dispatch
        }

        // ---- Wave 6 extended task.* (30 methods)
        "task.page"
        | "task.pendingWork"
        | "task.commitDiff"
        | "task.commitFile"
        | "task.commitConversation"
        | "task.overrideQuota"
        | "task.restore"
        | "task.startNow"
        | "task.addDependency"
        | "task.removeDependency"
        | "task.setFinishPolicy"
        | "task.setModel"
        | "task.setWorker"
        | "task.setPriority"
        | "task.setSessionSharing"
        | "task.setAutoCompact"
        | "task.setEpochPolicy"
        | "task.rolloutEpoch"
        | "task.setStatsExcluded"
        | "task.setWorkspaceMode"
        | "task.setCompletionMode"
        | "task.setObjective"
        | "task.land"
        | "task.upstreamPreview"
        | "task.proposeUpstream"
        | "task.resolveConflict"
        | "task.resolveRetry"
        | "task.resolveChecks"
        | "task.resolveCommit"
        | "task.debate"
        | "task.debateState"
        | "task.estimatePreview" => tasks_ext::dispatch,

        // ---- Wave 6 extended project.*, looseend.*, scratchpad.*, attachment.* (33 methods)
        "project.reorder"
        | "project.relocate"
        | "project.inspect"
        | "project.workspaceRoot"
        | "project.docTemplates"
        | "project.create"
        | "project.cloneReadiness"
        | "project.clone"
        | "project.makeForkHome"
        | "project.syncUpstream"
        | "project.listArchived"
        | "project.writeConfig"
        | "project.flow"
        | "project.poolSizes"
        | "project.poolStorage"
        | "project.activity"
        | "project.proposeChecks"
        | "project.setChecks"
        | "project.setPostLanding"
        | "project.pruneWorktrees"
        | "looseend.list"
        | "looseend.dismiss"
        | "looseend.reclaim"
        | "looseend.delegateAll"
        | "looseend.retire"
        | "looseend.cleanup"
        | "looseend.delete"
        | "looseend.checkMerged"
        | "scratchpad.get"
        | "scratchpad.save"
        | "scratchpad.setPath"
        | "attachment.create"
        | "attachment.folder"
        | "attachment.read" => projects_ext::dispatch,

        // ---- Wave 6 extended agent.*, session.*, approval.*, worker.*, log.* & misc (23 methods)
        "agent.requestDirectory"
        | "agent.addDirectory"
        | "agent.projectAdd"
        | "agent.projectUpdateSettings"
        | "agent.subtaskBrief"
        | "agent.subtaskBriefAlarm"
        | "agent.debateRound"
        | "agent.land"
        | "session.write"
        | "session.resize"
        | "session.streamlog"
        | "session.attach"
        | "approval.request"
        | "approval.rules"
        | "approval.removeRule"
        | "worker.setCreditsIntent"
        | "worker.reorder"
        | "log.tail"
        | "log.files"
        | "question.forTask"
        | "tool.detect"
        | "conversation.list"
        | "delivery.pending" => ops_ext::dispatch,

        // ---- Wave 6 extended review.*, quality.*, routing.*, remote.*, statistics, diagnostics & chat (23 methods)
        "review.eligibility"
        | "review.request"
        | "review.cancel"
        | "review.delete"
        | "review.manual.create"
        | "review.manual.update"
        | "review.manual.delete"
        | "quality.report"
        | "quality.ungraded"
        | "quality.queue"
        | "quality.coverage"
        | "quality.batch.start"
        | "quality.batch"
        | "quality.batch.cancel"
        | "routing.decisions"
        | "routing.velocity"
        | "routing.models"
        | "remote.pushKey"
        | "remote.subscribe"
        | "remote.unsubscribe"
        | "statistics.report"
        | "diagnostics.performance"
        | "chat.clear" => analytics_ext::dispatch,

        _ => return None,
    };
    Some(handler)
}

/// Dispatch one synchronous RPC request against `state`, returning `(http_status, RpcResponse)`.
pub fn dispatch_rpc(state: &RpcState, request: &RpcRequest) -> (u16, RpcResponse) {
    let method = request.method.as_str();
    let Some(handler) = rpc_handler(method) else {
        return (
            404,
            RpcResponse::err(
                request.id.clone(),
                format!("unknown method '{method}'"),
                None,
            ),
        );
    };
    rpc_response(request, handler(state, method, request.params.as_ref()))
}

fn rpc_response(request: &RpcRequest, result: Result<Value, String>) -> (u16, RpcResponse) {
    match result {
        Ok(value) => (200, RpcResponse::ok(request.id.clone(), value)),
        Err(message) => (200, RpcResponse::err(request.id.clone(), message, None)),
    }
}

/// Async RPC entry point enabling waiting handlers (such as `agent.split` awaiting human approval).
pub async fn dispatch_rpc_async(state: &RpcState, request: &RpcRequest) -> (u16, RpcResponse) {
    let params = request.params.as_ref();
    let method = request.method.as_str();
    let result = match method {
        "agent.split" => agent::rpc_agent_split_async(state, params).await,
        "session.close" => sessions::rpc_session_close_async(state, params).await,
        "controller.drain" => chat_controller::rpc_controller_drain_async(state).await,
        "remote.status"
        | "remote.setEnabled"
        | "remote.setBind"
        | "remote.setDesktopsEnabled"
        | "remote.setProject"
        | "remote.pairingCode"
        | "remote.revokeDevice"
        | "remote.recheck" => remote_rpc::dispatch(state, method, params).await,
        _ => {
            let state = state.clone();
            let req_id = request.id.clone();
            let request = request.clone();
            return match tokio::task::spawn_blocking(move || dispatch_rpc(&state, &request)).await
            {
                Ok(out) => out,
                Err(err) => (
                    500,
                    RpcResponse::err(
                        req_id,
                        format!("internal rpc worker error: {err}"),
                        None,
                    ),
                ),
            };
        }
    };
    rpc_response(request, result)
}

// --------------------------------------------------------------------------- shared param helpers

pub(crate) fn err_str(e: impl std::fmt::Display) -> String {
    e.to_string()
}

pub(crate) fn req_str<'a>(params: Option<&'a Value>, key: &str) -> Result<&'a str, String> {
    opt_str(params, key).ok_or_else(|| format!("missing string '{key}' param"))
}

pub(crate) fn opt_str<'a>(params: Option<&'a Value>, key: &str) -> Option<&'a str> {
    params.and_then(|p| p.get(key)).and_then(Value::as_str)
}

pub(crate) fn opt_bool(params: Option<&Value>, key: &str) -> Option<bool> {
    params.and_then(|p| p.get(key)).and_then(Value::as_bool)
}

pub(crate) fn opt_i64(params: Option<&Value>, key: &str) -> Option<i64> {
    params.and_then(|p| p.get(key)).and_then(Value::as_i64)
}

pub(crate) fn opt_u64(params: Option<&Value>, key: &str) -> Option<u64> {
    params.and_then(|p| p.get(key)).and_then(Value::as_u64)
}
