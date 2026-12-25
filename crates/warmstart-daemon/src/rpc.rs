//! Core RPC dispatch and pluggable `/agent` authentication trait.
//!
//! Handlers operate directly on `warmstart-db`, `warmstart-os`, `warmstart-vcs`, `warmstart-cost`,
//! `warmstart-adapters`, and `warmstart-core`. Every handler error returns HTTP 200 with
//! `{ id, ok: false, error: { message } }`, matching `src/daemon/server.ts`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::{broadcast, watch};
use uuid::Uuid;
use warmstart_adapters::AdapterRegistry;
use warmstart_cost::{stamp_quota_freshness, CostModelCatalog, PriceVerdict, RunUsage};
use warmstart_db::{Db, NewProject, NewTask, NewWorker, Project, Task, Worker};
use warmstart_protocol::{ObjectivePreset, QuotaSnapshot, RpcRequest, RpcResponse};
use warmstart_vcs::{GitBackend, VcsBackend};

use crate::performance::{now_ms, TimingMetrics};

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
    pub timings: Arc<TimingMetrics>,
    pub events_tx: broadcast::Sender<String>,
    pub version: String,
    pub started_at: i64,
    pub shutdown_tx: watch::Sender<bool>,
    pub data_dir: PathBuf,
}

impl RpcState {
    /// Broadcast a JSON event payload to all connected `/events` WebSocket clients.
    pub fn broadcast(&self, event: &Value) {
        let timer = self.timings.begin("event broadcast");
        if let Ok(payload) = serde_json::to_string(event) {
            let bytes = payload.len() as u64;
            let _ = self.events_tx.send(payload);
            timer.finish(false, Some(bytes));
        } else {
            timer.finish(true, None);
        }
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Dispatch one RPC request against `state`, returning `(http_status, RpcResponse)`.
pub fn dispatch_rpc(state: &RpcState, request: &RpcRequest) -> (u16, RpcResponse) {
    let method = request.method.as_str();
    let params = request.params.as_ref();

    let result = match method {
        // ---- health & daemon lifecycle
        "health" => Ok(json!({
            "ok": true,
            "version": state.version,
            "uptimeMs": (now_ms() - state.started_at).max(0),
        })),
        "daemon.stop" | "daemon.shutdown" => {
            state.request_shutdown();
            Ok(json!({ "stopping": true }))
        }
        "daemon.timings" => serde_json::to_value(state.timings.snapshot()).map_err(err_str),

        // ---- projects
        "project.list" => rpc_project_list(state),
        "project.get" => rpc_project_get(state, params),
        "project.add" => rpc_project_add(state, params),
        "project.rename" => rpc_project_rename(state, params),
        "project.archive" => rpc_project_set_archived(state, params, true),
        "project.unarchive" => rpc_project_set_archived(state, params, false),
        "project.delete" => rpc_project_delete(state, params),

        // ---- tasks
        "task.list" => rpc_task_list(state, params),
        "task.get" => rpc_task_get(state, params),
        "task.create" => rpc_task_create(state, params),
        "task.update" => rpc_task_update(state, params),
        "task.cancel" => rpc_task_cancel(state, params),
        "task.delete" => rpc_task_delete(state, params),

        // ---- workers
        "worker.list" => rpc_worker_list(state, params),
        "worker.get" => rpc_worker_get(state, params),
        "worker.create" => rpc_worker_create(state, params),
        "worker.update" => rpc_worker_update(state, params),
        "worker.retire" => rpc_worker_retire(state, params),

        // ---- quota
        "quota.record" => rpc_quota_record(state, params),
        "quota.latest" => rpc_quota_latest(state, params),

        // ---- settings
        "settings.get" => rpc_settings_get(state, params),
        "settings.set" | "settings.update" => rpc_settings_set(state, params),
        "settings.delete" => rpc_settings_delete(state, params),

        // ---- cost
        "cost.models" => rpc_cost_models(state),
        "cost.lookup" => rpc_cost_lookup(state, params),
        "cost.priceWindow" => rpc_cost_price_window(state, params),
        "cost.listPrice" => rpc_cost_list_price(state, params),
        "cost.objectives" => rpc_cost_objectives(),

        // ---- vcs / adapters
        "vcs.status" => rpc_vcs_status(params),
        "vcs.cowProbe" => rpc_vcs_cow_probe(params),
        "vcs.adapters" => rpc_vcs_adapters(state),

        _ => {
            return (
                404,
                RpcResponse::err(
                    request.id.clone(),
                    format!("unknown method '{method}'"),
                    None,
                ),
            );
        }
    };

    match result {
        Ok(value) => (200, RpcResponse::ok(request.id.clone(), value)),
        Err(message) => (200, RpcResponse::err(request.id.clone(), message, None)),
    }
}

// --------------------------------------------------------------------------- projects

fn rpc_project_list(state: &RpcState) -> Result<Value, String> {
    let ids = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from projects where deleted_at is null and archived_at is null order by sort_order asc, created_at asc",
            )?;
            let mut rows = Vec::new();
            let mut iter = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for item in &mut iter {
                rows.push(item?);
            }
            Ok(rows)
        })
        .map_err(err_str)?;

    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(p) = state.db.get_project(&id).map_err(err_str)? {
            out.push(project_to_json(&p));
        }
    }
    Ok(Value::Array(out))
}

fn rpc_project_get(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let p = state
        .db
        .get_project(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("project '{id}' not found"))?;
    Ok(project_to_json(&p))
}

fn rpc_project_add(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let raw_root = req_str(params, "root")?;
    let canonical = warmstart_os::canonical_path(raw_root);
    let root_str = canonical.to_string_lossy().into_owned();

    let existing_roots = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select id, root from projects where deleted_at is null")?;
            let mut rows = Vec::new();
            let mut iter = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for item in &mut iter {
                rows.push(item?);
            }
            Ok(rows)
        })
        .map_err(err_str)?;

    for (eid, eroot) in existing_roots {
        if warmstart_os::same_path(&eroot, &root_str) {
            return Err(format!("project already exists at '{eroot}' ({eid})"));
        }
    }

    let name = opt_str(params, "name")
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            canonical
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| root_str.clone())
        });

    let vcs = opt_str(params, "vcs")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| detect_vcs(&canonical));

    let id = opt_str(params, "id")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    let project = state
        .db
        .insert_project(&NewProject {
            id,
            name,
            root: root_str,
            vcs,
            created_at: now_ms(),
        })
        .map_err(err_str)?;

    let json_project = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": json_project }));
    Ok(json_project)
}

fn rpc_project_rename(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let name = req_str(params, "name")?.trim();
    if name.is_empty() {
        return Err("project name cannot be empty".to_string());
    }
    let mut project = state
        .db
        .get_project(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("project '{id}' not found"))?;
    project.name = name.to_string();
    state.db.update_project(&project).map_err(err_str)?;
    let out = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(out)
}

fn rpc_project_set_archived(
    state: &RpcState,
    params: Option<&Value>,
    archived: bool,
) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut project = state
        .db
        .get_project(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("project '{id}' not found"))?;
    project.archived_at = archived.then(now_ms);
    state.db.update_project(&project).map_err(err_str)?;
    let out = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(out)
}

fn rpc_project_delete(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut project = state
        .db
        .get_project(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("project '{id}' not found"))?;
    project.deleted_at = Some(now_ms());
    state.db.update_project(&project).map_err(err_str)?;
    state.broadcast(&json!({ "type": "project.deleted", "id": id }));
    Ok(json!({ "ok": true }))
}

fn detect_vcs(path: &Path) -> String {
    if path.join(".jj").exists() {
        "jj".to_string()
    } else if path.join(".git").exists() {
        "git".to_string()
    } else {
        "none".to_string()
    }
}

fn project_to_json(p: &Project) -> Value {
    let config: Value = serde_json::from_str(&p.config_json).unwrap_or_else(|_| json!({}));
    json!({
        "id": p.id,
        "name": p.name,
        "root": p.root,
        "vcs": p.vcs,
        "config": config,
        "configPath": p.config_path,
        "createdAt": p.created_at,
        "archivedAt": p.archived_at,
        "sortOrder": p.sort_order,
        "deletedAt": p.deleted_at,
    })
}

// --------------------------------------------------------------------------- tasks

fn rpc_task_list(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = opt_str(params, "projectId").map(ToOwned::to_owned);
    let include_deleted = opt_bool(params, "includeDeleted").unwrap_or(false);

    let ids = state
        .db
        .read(|conn| {
            let mut sql = String::from("select id from tasks where 1=1");
            let mut args: Vec<String> = Vec::new();
            if !include_deleted {
                sql.push_str(" and deleted_at is null");
            }
            if let Some(pid) = &project_id {
                sql.push_str(" and project_id = ?");
                args.push(pid.clone());
            }
            sql.push_str(" order by seq asc");
            let mut stmt = conn.prepare(&sql)?;
            let mut mapped = Vec::new();
            if let Some(pid) = args.first() {
                let mut iter = stmt.query_map([pid], |r| r.get::<_, String>(0))?;
                for item in &mut iter {
                    mapped.push(item?);
                }
            } else {
                let mut iter = stmt.query_map([], |r| r.get::<_, String>(0))?;
                for item in &mut iter {
                    mapped.push(item?);
                }
            }
            Ok(mapped)
        })
        .map_err(err_str)?;

    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(t) = state.db.get_task(&id).map_err(err_str)? {
            out.push(task_to_json(&t));
        }
    }
    Ok(Value::Array(out))
}

fn rpc_task_get(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let t = state
        .db
        .get_task(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{id}' not found"))?;
    Ok(task_to_json(&t))
}

fn rpc_task_create(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let title = req_str(params, "title")?.trim().to_string();
    if title.is_empty() {
        return Err("task title cannot be empty".to_string());
    }
    let project_id = opt_str(params, "projectId").map(ToOwned::to_owned);
    let parent_task_id = opt_str(params, "parentTaskId").map(ToOwned::to_owned);
    let status = opt_str(params, "status").unwrap_or("ready").to_string();
    let not_before = opt_i64(params, "notBefore");
    let deadline = opt_i64(params, "deadline");
    let created_by_json = params
        .and_then(|p| p.get("createdBy"))
        .map(|v| v.to_string())
        .unwrap_or_else(|| r#"{"kind":"human"}"#.to_string());
    let mandate_json = params
        .and_then(|p| p.get("mandate"))
        .map(|v| v.to_string())
        .unwrap_or_else(|| "{}".to_string());
    let budget_json = params
        .and_then(|p| p.get("budget"))
        .map(|v| v.to_string())
        .unwrap_or_else(|| "{}".to_string());

    let now = now_ms();
    let next_seq = state
        .db
        .read(|conn| {
            let max: Option<i64> = conn.query_row("select max(seq) from tasks", [], |r| r.get(0))?;
            Ok(max.unwrap_or(0) + 1)
        })
        .map_err(err_str)?;

    let id = opt_str(params, "id")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    let task = state
        .db
        .insert_task(&NewTask {
            id,
            seq: next_seq,
            title,
            status,
            created_by_json,
            mandate_json,
            budget_json,
            created_at: now,
            updated_at: now,
            project_id,
            parent_task_id,
            not_before,
            deadline,
        })
        .map_err(err_str)?;

    let out = task_to_json(&task);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    Ok(out)
}

fn rpc_task_update(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut task = state
        .db
        .get_task(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{id}' not found"))?;

    if let Some(title) = opt_str(params, "title") {
        task.title = title.to_string();
    }
    if let Some(status) = opt_str(params, "status") {
        task.status = status.to_string();
    }
    if let Some(priority) = opt_str(params, "priority") {
        task.priority = priority.to_string();
    }
    if let Some(v) = params.and_then(|p| p.get("notBefore")) {
        task.not_before = v.as_i64();
    }
    if let Some(v) = params.and_then(|p| p.get("deadline")) {
        task.deadline = v.as_i64();
    }
    if let Some(v) = params.and_then(|p| p.get("assignee")) {
        task.assignee = v.as_str().map(ToOwned::to_owned);
    }
    if let Some(note) = params.and_then(|p| p.get("handoffNote")) {
        task.handoff_note = note.as_str().map(ToOwned::to_owned);
    }
    task.updated_at = now_ms();

    state.db.update_task(&task).map_err(err_str)?;
    let out = task_to_json(&task);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    Ok(out)
}

/// Cancel winds down to a resting state and destroys nothing (AGENTS.md invariant).
fn rpc_task_cancel(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut task = state
        .db
        .get_task(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{id}' not found"))?;
    let now = now_ms();
    task.status = "cancelled".to_string();
    task.cancel_json = Some(
        json!({
            "requestedAt": now,
            "reason": opt_str(params, "reason"),
        })
        .to_string(),
    );
    task.updated_at = now;
    state.db.update_task(&task).map_err(err_str)?;
    let out = task_to_json(&task);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    Ok(out)
}

/// Soft delete only; never removes runs (AGENTS.md invariant).
fn rpc_task_delete(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut task = state
        .db
        .get_task(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{id}' not found"))?;
    let now = now_ms();
    task.deleted_at = Some(now);
    task.updated_at = now;
    state.db.update_task(&task).map_err(err_str)?;
    let out = task_to_json(&task);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    Ok(out)
}

fn task_to_json(t: &Task) -> Value {
    json!({
        "id": t.id,
        "seq": t.seq,
        "title": t.title,
        "status": t.status,
        "priority": t.priority,
        "projectId": t.project_id,
        "parentTaskId": t.parent_task_id,
        "assignee": t.assignee,
        "notBefore": t.not_before,
        "deadline": t.deadline,
        "handoffNote": t.handoff_note,
        "branch": t.branch,
        "finishPolicy": t.finish_policy,
        "workspaceMode": t.workspace_mode,
        "createdAt": t.created_at,
        "updatedAt": t.updated_at,
        "deletedAt": t.deleted_at,
    })
}

// --------------------------------------------------------------------------- workers

fn rpc_worker_list(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let include_retired = opt_bool(params, "includeRetired").unwrap_or(false);
    let ids = state
        .db
        .read(|conn| {
            let sql = if include_retired {
                "select id from workers order by sort_order asc, created_at asc"
            } else {
                "select id from workers where retired_at is null order by sort_order asc, created_at asc"
            };
            let mut stmt = conn.prepare(sql)?;
            let mut rows = Vec::new();
            let mut iter = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for item in &mut iter {
                rows.push(item?);
            }
            Ok(rows)
        })
        .map_err(err_str)?;

    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(w) = state.db.get_worker(&id).map_err(err_str)? {
            out.push(worker_to_json(&w));
        }
    }
    Ok(Value::Array(out))
}

fn rpc_worker_get(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let w = state
        .db
        .get_worker(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("worker '{id}' not found"))?;
    Ok(worker_to_json(&w))
}

fn rpc_worker_create(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let adapter_id = req_str(params, "adapterId")?.to_string();
    let label = req_str(params, "label")?.to_string();
    let id = opt_str(params, "id")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let isolation_root = opt_str(params, "isolationRoot")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            state
                .data_dir
                .join("workers")
                .join(&id)
                .to_string_lossy()
                .into_owned()
        });

    let worker = state
        .db
        .insert_worker(&NewWorker {
            id,
            adapter_id,
            label,
            isolation_root,
            created_at: now_ms(),
        })
        .map_err(err_str)?;

    let out = worker_to_json(&worker);
    state.broadcast(&json!({ "type": "worker.changed", "worker": out }));
    Ok(out)
}

fn rpc_worker_update(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut worker = state
        .db
        .get_worker(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("worker '{id}' not found"))?;

    if let Some(label) = opt_str(params, "label") {
        worker.label = label.to_string();
    }
    if let Some(enabled) = opt_bool(params, "enabled") {
        worker.enabled = enabled;
    }
    if let Some(max_c) = opt_i64(params, "maxConcurrent") {
        worker.max_concurrent = max_c.max(1);
    }
    if let Some(v) = params.and_then(|p| p.get("defaultModel")) {
        worker.default_model = v.as_str().map(ToOwned::to_owned);
    }
    if let Some(v) = params.and_then(|p| p.get("defaultEffort")) {
        worker.default_effort = v.as_str().map(ToOwned::to_owned);
    }
    state.db.update_worker(&worker).map_err(err_str)?;
    let out = worker_to_json(&worker);
    state.broadcast(&json!({ "type": "worker.changed", "worker": out }));
    Ok(out)
}

fn rpc_worker_retire(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut worker = state
        .db
        .get_worker(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("worker '{id}' not found"))?;
    worker.retired_at = Some(now_ms());
    worker.enabled = false;
    state.db.update_worker(&worker).map_err(err_str)?;
    let out = worker_to_json(&worker);
    state.broadcast(&json!({ "type": "worker.changed", "worker": out }));
    Ok(out)
}

fn worker_to_json(w: &Worker) -> Value {
    json!({
        "id": w.id,
        "adapterId": w.adapter_id,
        "label": w.label,
        "isolationRoot": w.isolation_root,
        "enabled": w.enabled,
        "humanOccupied": w.human_occupied,
        "maxConcurrent": w.max_concurrent,
        "defaultModel": w.default_model,
        "defaultEffort": w.default_effort,
        "role": w.role,
        "createdAt": w.created_at,
        "retiredAt": w.retired_at,
        "sortOrder": w.sort_order,
    })
}

// --------------------------------------------------------------------------- quota

fn rpc_quota_record(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let raw = params.ok_or_else(|| "missing quota snapshot params".to_string())?;
    let snapshot: QuotaSnapshot = serde_json::from_value(raw.clone()).map_err(err_str)?;
    state.db.put_quota_snapshot(&snapshot).map_err(err_str)?;
    let dated = stamp_quota_freshness(snapshot, false, now_ms());
    let out = serde_json::to_value(&dated).map_err(err_str)?;
    state.broadcast(&json!({ "type": "quota.changed", "quota": out }));
    Ok(out)
}

fn rpc_quota_latest(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let worker_id = req_str(params, "workerId")?;
    let snap = state
        .db
        .latest_quota_snapshot(worker_id)
        .map_err(err_str)?;
    let Some(snapshot) = snap else {
        return Ok(Value::Null);
    };
    let now = now_ms();
    let verdict = warmstart_cost::pool_verdict(&snapshot.windows, now);
    let dated = stamp_quota_freshness(snapshot, false, now);
    Ok(json!({
        "quota": dated,
        "verdict": verdict,
    }))
}

// --------------------------------------------------------------------------- settings

fn rpc_settings_get(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    if let Some(key) = opt_str(params, "key") {
        let entry: Option<(Value, i64)> = state.db.get_setting(key).map_err(err_str)?;
        return Ok(match entry {
            Some((value, updated_at)) => json!({ "key": key, "value": value, "updatedAt": updated_at }),
            None => json!({ "key": key, "value": Value::Null, "updatedAt": Value::Null }),
        });
    }
    let rows = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select key, value from settings order by key asc")?;
            let mut list = Vec::new();
            let mut iter = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for item in &mut iter {
                list.push(item?);
            }
            Ok(list)
        })
        .map_err(err_str)?;
    let mut map: BTreeMap<String, Value> = BTreeMap::new();
    for (k, raw) in rows {
        let val = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
        map.insert(k, val);
    }
    serde_json::to_value(map).map_err(err_str)
}

fn rpc_settings_set(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let key = req_str(params, "key")?;
    let value = params
        .and_then(|p| p.get("value"))
        .ok_or_else(|| "missing 'value' param".to_string())?;
    let now = now_ms();
    state.db.put_setting(key, value, now).map_err(err_str)?;
    let out = json!({ "key": key, "value": value, "updatedAt": now });
    state.broadcast(&json!({ "type": "settings.changed", "key": key, "value": value }));
    Ok(out)
}

fn rpc_settings_delete(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let key = req_str(params, "key")?;
    let deleted = state.db.delete_setting(key).map_err(err_str)?;
    if deleted {
        state.broadcast(&json!({ "type": "settings.changed", "key": key, "value": Value::Null }));
    }
    Ok(json!({ "deleted": deleted }))
}

// --------------------------------------------------------------------------- cost

fn rpc_cost_models(state: &RpcState) -> Result<Value, String> {
    let summaries: Vec<_> = state
        .cost_models
        .all()
        .into_iter()
        .map(|m| m.summary())
        .collect();
    serde_json::to_value(summaries).map_err(err_str)
}

fn rpc_cost_lookup(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let cost_model_id = req_str(params, "costModelId")?;
    let model_id = req_str(params, "modelId")?;
    let verdict: PriceVerdict<_> = state.cost_models.lookup_model(cost_model_id, model_id);
    serde_json::to_value(verdict).map_err(err_str)
}

fn rpc_cost_price_window(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let cost_model_id = req_str(params, "costModelId")?;
    let plan_id = req_str(params, "planId")?;
    let percent = params
        .and_then(|p| p.get("percent"))
        .and_then(Value::as_f64)
        .ok_or_else(|| "missing numeric 'percent' param".to_string())?;
    let pool = opt_str(params, "pool");
    let Some(cm) = state.cost_models.get(cost_model_id) else {
        return serde_json::to_value(PriceVerdict::<f64>::unpriced(
            warmstart_cost::UnpricedReason::UnknownAdapter,
            format!("no cost model '{cost_model_id}' is loaded"),
        ))
        .map_err(err_str);
    };
    serde_json::to_value(cm.price_of_window_percent(plan_id, percent, pool)).map_err(err_str)
}

fn rpc_cost_list_price(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let cost_model_id = req_str(params, "costModelId")?;
    let model_id = req_str(params, "modelId")?;
    let usage = RunUsage {
        input_tokens: opt_u64(params, "inputTokens").unwrap_or(0),
        output_tokens: opt_u64(params, "outputTokens").unwrap_or(0),
        cache_read_tokens: opt_u64(params, "cacheReadTokens").unwrap_or(0),
        cache_write_tokens: opt_u64(params, "cacheWriteTokens").unwrap_or(0),
    };
    let Some(cm) = state.cost_models.get(cost_model_id) else {
        return serde_json::to_value(PriceVerdict::<f64>::unpriced(
            warmstart_cost::UnpricedReason::UnknownAdapter,
            format!("no cost model '{cost_model_id}' is loaded"),
        ))
        .map_err(err_str);
    };
    serde_json::to_value(cm.list_price_usd(model_id, usage)).map_err(err_str)
}

fn rpc_cost_objectives() -> Result<Value, String> {
    let presets = [
        ("economy", ObjectivePreset::Economy.weights()),
        ("balanced", ObjectivePreset::Balanced.weights()),
        ("velocity", ObjectivePreset::Velocity.weights()),
        ("quality", ObjectivePreset::Quality.weights()),
    ];
    let map: BTreeMap<&str, _> = presets.into_iter().collect();
    serde_json::to_value(map).map_err(err_str)
}

// --------------------------------------------------------------------------- vcs / adapters

fn rpc_vcs_status(params: Option<&Value>) -> Result<Value, String> {
    let path_str = req_str(params, "path")?;
    let path = Path::new(path_str);
    let backend = GitBackend;
    let branch = backend.current_branch(path).map_err(err_str)?;
    let changes = backend.changes(path).map_err(err_str)?;
    let dirty: Vec<String> = changes
        .dirty_files
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let untracked: Vec<String> = changes
        .untracked_files
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    Ok(json!({
        "branch": branch,
        "dirtyFiles": dirty,
        "untrackedFiles": untracked,
    }))
}

fn rpc_vcs_cow_probe(params: Option<&Value>) -> Result<Value, String> {
    let target = req_str(params, "targetDir")?;
    let source = opt_str(params, "sourceDir").map(Path::new);
    let capability = warmstart_os::probe_cow_support(target, source);
    serde_json::to_value(capability).map_err(err_str)
}

fn rpc_vcs_adapters(state: &RpcState) -> Result<Value, String> {
    let ids: Vec<&str> = state.adapters.ids();
    serde_json::to_value(ids).map_err(err_str)
}

// --------------------------------------------------------------------------- param helpers

fn err_str(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn req_str<'a>(params: Option<&'a Value>, key: &str) -> Result<&'a str, String> {
    opt_str(params, key).ok_or_else(|| format!("missing string '{key}' param"))
}

fn opt_str<'a>(params: Option<&'a Value>, key: &str) -> Option<&'a str> {
    params.and_then(|p| p.get(key)).and_then(Value::as_str)
}

fn opt_bool(params: Option<&Value>, key: &str) -> Option<bool> {
    params.and_then(|p| p.get(key)).and_then(Value::as_bool)
}

fn opt_i64(params: Option<&Value>, key: &str) -> Option<i64> {
    params.and_then(|p| p.get(key)).and_then(Value::as_i64)
}

fn opt_u64(params: Option<&Value>, key: &str) -> Option<u64> {
    params.and_then(|p| p.get(key)).and_then(Value::as_u64)
}
