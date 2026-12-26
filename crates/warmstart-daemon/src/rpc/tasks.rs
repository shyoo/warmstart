//! Task lifecycle, thread, diff, file-read, estimate, and landing RPC handlers (`task.*`).

use std::path::Path;

use serde_json::{json, Value};
use warmstart_db::{Task, Worker};
use warmstart_protocol::TaskStatus;
use warmstart_vcs::{commits_only_on, git, landed_ref, GitBackend};
use warmstart_workflow::approvals::open_approvals;
use warmstart_workflow::lifecycle::{
    add_dependency, admit, append_task_message, cancel_task, create_task, delete_blockers,
    delete_task, resume_task, set_status, CallerKind, CancelOptions, DeleteOptions,
    DependencyRequirement, StatusExtra, TaskCreateInput,
};
use warmstart_workflow::questions::open_questions;
use warmstart_workflow::{parse_status, status_to_str};

use super::{err_str, opt_bool, opt_i64, opt_str, req_str, RpcState};
use crate::performance::now_ms;

const MAX_FILE_READ_BYTES: usize = 1024 * 1024;

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        "task.list" => rpc_task_list(state, params),
        "task.get" => rpc_task_get(state, params),
        "task.create" => rpc_task_create(state, params, "work"),
        "task.plan" => rpc_task_create(state, params, "plan"),
        "task.update" => rpc_task_update(state, params),
        "task.cancel" => rpc_task_cancel(state, params),
        "task.resume" => rpc_task_resume(state, params),
        "task.deleteCheck" => rpc_task_delete_check(state, params),
        "task.delete" => rpc_task_delete(state, params),
        "task.message" => rpc_task_message(state, params),
        "task.resolve" => rpc_task_resolve(state, params),
        "task.estimate" => rpc_task_estimate(state, params),
        "task.diffSummary" => rpc_task_diff_summary(state, params),
        "task.diffFile" => rpc_task_diff_file(state, params),
        "task.fileContent" => rpc_task_file_content(state, params),
        "task.landConversation" => rpc_task_land_conversation(state, params),
        other => Err(format!("unknown task method '{other}'")),
    }
}

fn resolve_task_id(state: &RpcState, id_or_seq: &str) -> Result<Task, String> {
    if let Some(t) = state.db.get_task(id_or_seq).map_err(err_str)? {
        return Ok(t);
    }
    let stripped = id_or_seq.strip_prefix('t').unwrap_or(id_or_seq);
    if let Ok(seq) = stripped.parse::<i64>() {
        let id_opt: Option<String> = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare("select id from tasks where seq = ? limit 1")?;
                let mut rows = stmt.query((seq,))?;
                match rows.next()? {
                    Some(row) => Ok(Some(row.get::<_, String>(0)?)),
                    None => Ok(None),
                }
            })
            .map_err(err_str)?;
        if let Some(id) = id_opt {
            if let Some(t) = state.db.get_task(&id).map_err(err_str)? {
                return Ok(t);
            }
        }
    }
    Err(format!("task '{id_or_seq}' not found"))
}

fn rpc_task_list(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = opt_str(params, "projectId").map(ToOwned::to_owned);
    let include_deleted = opt_bool(params, "includeDeleted").unwrap_or(false);

    let ids = state
        .db
        .read(|conn| {
            let mut sql = String::from("select id from tasks where 1=1");
            if !include_deleted {
                sql.push_str(" and deleted_at is null");
            }
            if project_id.is_some() {
                sql.push_str(" and project_id = ?");
            }
            sql.push_str(" order by seq asc");
            let mut stmt = conn.prepare(&sql)?;
            let mut mapped = Vec::new();
            if let Some(pid) = &project_id {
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
            out.push(task_to_json(state, &t));
        }
    }
    Ok(Value::Array(out))
}

fn rpc_task_get(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task_id(state, id)?;

    let messages = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, task_id, role, text, run_id, ts, delivered_at, event, detail, queued
                   from task_messages
                  where task_id = ?
                  order by ts asc, id asc",
            )?;
            let mut rows = stmt.query((&task.id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(json!({
                    "id": r.get::<_, i64>(0)?,
                    "taskId": r.get::<_, String>(1)?,
                    "role": r.get::<_, String>(2)?,
                    "text": r.get::<_, String>(3)?,
                    "runId": r.get::<_, Option<String>>(4)?,
                    "ts": r.get::<_, i64>(5)?,
                    "deliveredAt": r.get::<_, Option<i64>>(6)?,
                    "event": r.get::<_, Option<String>>(7)?,
                    "detail": r.get::<_, Option<String>>(8)?,
                    "queued": r.get::<_, i64>(9)? != 0,
                }));
            }
            Ok(out)
        })
        .map_err(err_str)?;

    let runs = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, worker_id, session_id, adapter_id, model, started_at, ended_at, outcome, note, kind
                   from runs
                  where task_id = ?
                  order by started_at desc",
            )?;
            let mut rows = stmt.query((&task.id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(json!({
                    "id": r.get::<_, String>(0)?,
                    "workerId": r.get::<_, String>(1)?,
                    "sessionId": r.get::<_, Option<String>>(2)?,
                    "adapterId": r.get::<_, Option<String>>(3)?,
                    "model": r.get::<_, Option<String>>(4)?,
                    "startedAt": r.get::<_, i64>(5)?,
                    "endedAt": r.get::<_, Option<i64>>(6)?,
                    "outcome": r.get::<_, Option<String>>(7)?,
                    "note": r.get::<_, Option<String>>(8)?,
                    "kind": r.get::<_, String>(9)?,
                }));
            }
            Ok(out)
        })
        .map_err(err_str)?;

    let deps = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select depends_on, require from task_deps where task_id = ? order by depends_on asc",
            )?;
            let mut rows = stmt.query((&task.id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(json!({
                    "dependsOn": r.get::<_, String>(0)?,
                    "require": r.get::<_, String>(1)?,
                }));
            }
            Ok(out)
        })
        .map_err(err_str)?;

    let questions = open_questions(&state.db, Some(&task.id)).unwrap_or_default();
    let approvals = open_approvals(&state.db, Some(&task.id)).unwrap_or_default();

    Ok(json!({
        "task": task_to_json(state, &task),
        "messages": messages,
        "runs": runs,
        "deps": deps,
        "questions": questions,
        "approvals": approvals,
    }))
}

/// Every model this task could actually be dispatched on when it pins none of its own.
fn inherited_models(worker: Option<&Worker>) -> Vec<String> {
    let Some(worker) = worker else {
        return Vec::new();
    };
    let mut models = Vec::new();
    if let Some(raw) = worker.default_models_json.as_deref() {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) {
            for val in map.values() {
                if let Some(m) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if !models.iter().any(|existing| existing == m) {
                        models.push(m.to_string());
                    }
                }
            }
        }
    }
    if let Some(m) = worker
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !models.iter().any(|existing| existing == m) {
            models.push(m.to_string());
        }
    }
    models
}

/// Settle pending consults that have been overtaken by a task status transition.
/// Mirrors `questionStillStands` in `src/daemon/judgment.ts`.
fn settle_overtaken_consults(
    state: &RpcState,
    task_id: &str,
    kinds: &[&str],
    reason: &str,
    now: i64,
) {
    let outcome = format!("Dropped: {reason}");
    let _ = state.db.write(|tx| {
        for kind in kinds {
            tx.execute(
                "update consults set status = 'failed', outcome = ?, ended_at = ?
                  where subject_id = ? and status = 'pending' and kind = ?",
                (&outcome, now, task_id, *kind),
            )?;
        }
        Ok(())
    });
}

fn validate_and_normalize_constraints(
    state: &RpcState,
    raw: Option<&Value>,
) -> Result<String, String> {
    let Some(Value::Object(map)) = raw else {
        return Ok("{}".to_string());
    };
    let mut normalized = map.clone();

    if let Some(Value::Object(models_by_worker)) = map.get("modelsByWorker") {
        for (w_id, val) in models_by_worker {
            let Some(model) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let w = state
                .db
                .get_worker(w_id)
                .map_err(err_str)?
                .ok_or_else(|| format!("unknown worker '{w_id}'"))?;
            let ad = state
                .adapters
                .get(&w.adapter_id)
                .map_err(|e| format!("unknown adapter '{}': {e}", w.adapter_id))?;
            let info = ad.info();
            let cm = state
                .cost_models
                .get(&info.policy.cost_model_id)
                .ok_or_else(|| format!("'{model}' is not a model known to {}", info.label))?;
            if cm.model_spec(model).is_none() {
                return Err(format!(
                    "'{model}' is not a model {} can be priced for",
                    info.label
                ));
            }
        }
    }

    if let Some(Value::Object(efforts_by_worker)) = map.get("effortsByWorker") {
        let models_map = map.get("modelsByWorker").and_then(Value::as_object);
        for (w_id, val) in efforts_by_worker {
            let Some(effort) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let w = state
                .db
                .get_worker(w_id)
                .map_err(err_str)?
                .ok_or_else(|| format!("unknown worker '{w_id}'"))?;
            let ad = state
                .adapters
                .get(&w.adapter_id)
                .map_err(|e| format!("unknown adapter '{}': {e}", w.adapter_id))?;
            let info = ad.info();
            if !info.capabilities.selectable_effort.value {
                return Err(format!(
                    "{} takes no effort flag — effort is set inside the session",
                    info.label
                ));
            }
            if let Some(model) = models_map
                .and_then(|m| m.get(w_id))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let cm = state
                    .cost_models
                    .get(&info.policy.cost_model_id)
                    .ok_or_else(|| format!("'{model}' is not a model known to {}", info.label))?;
                let spec = cm.model_spec(model).ok_or_else(|| {
                    format!("'{model}' is not a model {} can be priced for", info.label)
                })?;
                if spec.effort_levels.is_empty() || !spec.effort_levels.iter().any(|e| e == effort)
                {
                    return Err(format!("'{model}' has no effort level '{effort}'"));
                }
            }
        }
    }

    if let Some(pc @ Value::Object(_)) = map.get("pieceConstraints") {
        let pc_json = validate_and_normalize_constraints(state, Some(pc))?;
        let pc_val: Value = serde_json::from_str(&pc_json).map_err(err_str)?;
        normalized.insert("pieceConstraints".to_string(), pc_val);
    }

    let mut resolved_adapter_id = map
        .get("adapterId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let mut resolved_worker: Option<Worker> = None;

    if let Some(worker_id) = map.get("workerId").and_then(Value::as_str) {
        let worker = state
            .db
            .get_worker(worker_id)
            .map_err(err_str)?
            .ok_or_else(|| format!("unknown worker '{worker_id}'"))?;
        if worker.retired_at.is_some() {
            return Err(format!("worker '{worker_id}' is retired"));
        }
        // Adapter comes from the account rather than being taken on trust.
        normalized.insert(
            "adapterId".to_string(),
            Value::String(worker.adapter_id.clone()),
        );
        resolved_adapter_id = Some(worker.adapter_id.clone());
        resolved_worker = Some(worker);
    }

    let model_opt = map
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let effort_opt = map
        .get("effort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if model_opt.is_some() || effort_opt.is_some() {
        let adapter_id = resolved_adapter_id.as_deref().ok_or_else(|| {
            "choose a worker before choosing a model — the model list belongs to its CLI"
                .to_string()
        })?;
        let ad = state
            .adapters
            .get(adapter_id)
            .map_err(|e| format!("unknown adapter '{adapter_id}': {e}"))?;
        let info = ad.info();

        if effort_opt.is_some() && !info.capabilities.selectable_effort.value {
            return Err(format!(
                "{} takes no effort flag — effort is set inside the session",
                info.label
            ));
        }

        if let Some(model_id) = model_opt {
            let cm = state
                .cost_models
                .get(&info.policy.cost_model_id)
                .ok_or_else(|| format!("'{model_id}' is not a model known to {}", info.label))?;
            let spec = cm.model_spec(model_id).ok_or_else(|| {
                format!("'{model_id}' is not a model priced for {}", info.label)
            })?;
            if let Some(effort) = effort_opt {
                if spec.effort_levels.is_empty() || !spec.effort_levels.iter().any(|e| e == effort)
                {
                    return Err(format!("'{model_id}' has no effort level '{effort}'"));
                }
            }
        } else if let Some(effort) = effort_opt {
            let inherited = inherited_models(resolved_worker.as_ref());
            if inherited.is_empty() {
                return Err(
                    "an effort level means nothing without a model to apply it to".to_string(),
                );
            }
            let cm = state
                .cost_models
                .get(&info.policy.cost_model_id)
                .ok_or_else(|| {
                    format!("'{}' is not a model known to {}", inherited[0], info.label)
                })?;
            let mut takes_effort = false;
            for m in &inherited {
                let spec = cm.model_spec(m).ok_or_else(|| {
                    format!("'{m}' is not a model {} can be priced for", info.label)
                })?;
                if spec.effort_levels.is_empty() {
                    continue;
                }
                if !spec.effort_levels.iter().any(|e| e == effort) {
                    return Err(format!("'{m}' has no effort level '{effort}'"));
                }
                takes_effort = true;
            }
            if !takes_effort {
                return Err(format!(
                    "'{}' has no effort level '{effort}'",
                    inherited.join("', '")
                ));
            }
        }
    }

    serde_json::to_string(&Value::Object(normalized)).map_err(err_str)
}

fn rpc_task_create(
    state: &RpcState,
    params: Option<&Value>,
    default_kind: &str,
) -> Result<Value, String> {
    let title = req_str(params, "title")?.trim().to_string();
    if title.is_empty() {
        return Err("task title cannot be empty".to_string());
    }
    let project_id = opt_str(params, "projectId").map(ToOwned::to_owned);
    let parent_task_id = opt_str(params, "parentTaskId").map(ToOwned::to_owned);
    let kind = opt_str(params, "kind").unwrap_or(default_kind).to_string();
    let priority = opt_str(params, "priority").unwrap_or("P2").to_string();
    let not_before = opt_i64(params, "notBefore");
    let deadline = opt_i64(params, "deadline");
    let status = opt_str(params, "status")
        .map(parse_status)
        .transpose()
        .map_err(err_str)?;

    let constraints_json =
        validate_and_normalize_constraints(state, params.and_then(|p| p.get("constraints")))?;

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
    let requires_json = params
        .and_then(|p| p.get("requires"))
        .map(|v| v.to_string())
        .unwrap_or_else(|| "[]".to_string());

    let now = now_ms();
    let task = create_task(
        &state.db,
        TaskCreateInput {
            id: opt_str(params, "id").map(ToOwned::to_owned),
            title,
            project_id,
            parent_task_id,
            kind,
            priority,
            lineage_depth: 0,
            mandate_json,
            budget_json,
            created_by_json,
            requires_json,
            constraints_json,
            finish_policy: opt_str(params, "finishPolicy")
                .unwrap_or("inherit")
                .to_string(),
            landing_target: opt_str(params, "landingTarget").map(ToOwned::to_owned),
            child_defaults_json: None,
            not_before,
            deadline,
            branch: opt_str(params, "branch").map(ToOwned::to_owned),
            status,
        },
        now,
    )
    .map_err(err_str)?;

    if let Some(prompt) = opt_str(params, "prompt").filter(|s| !s.trim().is_empty()) {
        append_task_message(&state.db, &task.id, "human", prompt, None, None, None, now)
            .map_err(err_str)?;
    }

    if let Some(dep_arr) = params
        .and_then(|p| p.get("dependsOn"))
        .and_then(Value::as_array)
    {
        for dep_val in dep_arr {
            if let Some(dep_id) = dep_val.as_str() {
                if let Err(err) =
                    add_dependency(&state.db, &task.id, dep_id, DependencyRequirement::Completed)
                {
                    let _ = delete_task(
                        &state.db,
                        &task.id,
                        &CallerKind::System,
                        DeleteOptions {
                            force: true,
                            hard: true,
                        },
                        now,
                    );
                    return Err(err.to_string());
                }
            }
        }
        admit(&state.db, &task.id, now).map_err(err_str)?;
    }

    let fresh = state
        .db
        .get_task(&task.id)
        .map_err(err_str)?
        .unwrap_or(task);
    let out = task_to_json(state, &fresh);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    state.nudge_scheduler();
    Ok(out)
}

fn rpc_task_update(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut task = resolve_task_id(state, id)?;
    let now = now_ms();

    if let Some(dep_arr) = params
        .and_then(|p| p.get("dependsOn"))
        .and_then(Value::as_array)
    {
        for dep_val in dep_arr {
            if let Some(dep_id) = dep_val.as_str() {
                add_dependency(&state.db, &task.id, dep_id, DependencyRequirement::Completed)
                    .map_err(err_str)?;
            }
        }
    }

    if let Some(title) = opt_str(params, "title") {
        task.title = title.to_string();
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
    if let Some(constraints) = params.and_then(|p| p.get("constraints")) {
        task.constraints_json = validate_and_normalize_constraints(state, Some(constraints))?;
    }
    task.updated_at = now;
    state.db.update_task(&task).map_err(err_str)?;

    if let Some(status_raw) = opt_str(params, "status") {
        let target = parse_status(status_raw).map_err(err_str)?;
        // Always route status transitions through `set_status` so `admit_dependents` runs inside it.
        task = set_status(&state.db, &task.id, target, StatusExtra::default(), now)
            .map_err(err_str)?;
        let reason = format!("the task is {}", status_to_str(target));
        match target {
            TaskStatus::Completed | TaskStatus::Cancelled => {
                settle_overtaken_consults(
                    state,
                    &task.id,
                    &["decompose", "route", "gate", "title", "triage"],
                    &reason,
                    now,
                );
            }
            TaskStatus::Failed => {
                settle_overtaken_consults(
                    state,
                    &task.id,
                    &["decompose", "route", "gate", "title"],
                    &reason,
                    now,
                );
            }
            TaskStatus::AwaitingHuman => {
                settle_overtaken_consults(
                    state,
                    &task.id,
                    &["decompose", "route", "gate"],
                    &reason,
                    now,
                );
            }
            TaskStatus::Blocked | TaskStatus::Running | TaskStatus::Scheduled => {
                settle_overtaken_consults(
                    state,
                    &task.id,
                    &["decompose", "route", "gate", "triage"],
                    &reason,
                    now,
                );
            }
            _ => {}
        }
    } else if params.and_then(|p| p.get("dependsOn")).is_some() {
        admit(&state.db, &task.id, now).map_err(err_str)?;
        task = state.db.get_task(&task.id).map_err(err_str)?.unwrap_or(task);
    }

    let out = task_to_json(state, &task);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    state.nudge_scheduler();
    Ok(out)
}

/// Cancel winds down to a resting state and destroys nothing (AGENTS.md invariant).
fn rpc_task_cancel(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task_id(state, id)?;
    let reason = opt_str(params, "reason").map(ToOwned::to_owned);
    let by = opt_str(params, "by").unwrap_or("human").to_string();
    let target_status = match opt_str(params, "restingState") {
        Some("cancelled") => Some(TaskStatus::Cancelled),
        Some("paused_user") => Some(TaskStatus::PausedUser),
        Some(other) => {
            return Err(format!(
                "invalid restingState '{other}'; expected 'paused_user' or 'cancelled'"
            ))
        }
        None => None,
    };

    let now = now_ms();
    let res = cancel_task(
        &state.db,
        &task.id,
        CancelOptions {
            reason: reason.clone(),
            by,
            target_status,
        },
        now,
    )
    .map_err(err_str)?;

    match res.status {
        TaskStatus::Cancelled => settle_overtaken_consults(
            state,
            &task.id,
            &["decompose", "route", "gate", "title", "triage"],
            "the task is cancelled",
            now,
        ),
        TaskStatus::PausedUser => settle_overtaken_consults(
            state,
            &task.id,
            &["decompose", "route", "triage"],
            "the task is paused_user",
            now,
        ),
        _ => {}
    }

    let text = match res.status {
        TaskStatus::Cancelled => "Task cancelled",
        _ => "Task paused",
    };
    let _ = append_task_message(
        &state.db,
        &task.id,
        "system",
        text,
        None,
        Some("cancelled"),
        reason.as_deref(),
        now,
    );

    let updated = state
        .db
        .get_task(&task.id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{}' disappeared", task.id))?;
    let out = task_to_json(state, &updated);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    Ok(out)
}

fn rpc_task_resume(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task_id(state, id)?;
    let updated = resume_task(&state.db, &task.id, now_ms()).map_err(err_str)?;
    let out = task_to_json(state, &updated);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    state.nudge_scheduler();
    Ok(out)
}

fn rpc_task_delete_check(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task_id(state, id)?;
    let blockers = delete_blockers(&state.db, &task.id).map_err(err_str)?;
    let reasons: Vec<String> = blockers.iter().map(|b| b.detail.clone()).collect();
    Ok(json!({
        "ok": blockers.is_empty(),
        "blockers": blockers,
        "reasons": reasons,
    }))
}

/// Soft delete by default; never removes runs (AGENTS.md invariant).
fn rpc_task_delete(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task_id(state, id)?;
    let force = opt_bool(params, "force").unwrap_or(false);
    let hard = opt_bool(params, "hard").unwrap_or(false);
    let now = now_ms();

    let result = delete_task(
        &state.db,
        &task.id,
        &CallerKind::Human,
        DeleteOptions { force, hard },
        now,
    )
    .map_err(err_str)?;

    settle_overtaken_consults(
        state,
        &task.id,
        &["decompose", "route", "gate", "title", "triage"],
        "the task was deleted",
        now,
    );

    if hard {
        state.broadcast(&json!({ "type": "task.deleted", "id": task.id }));
        return serde_json::to_value(result).map_err(err_str);
    }

    let updated = state
        .db
        .get_task(&task.id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{}' disappeared", task.id))?;
    let out = task_to_json(state, &updated);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    Ok(out)
}

fn rpc_task_message(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let text = req_str(params, "text")?;
    if text.trim().is_empty() {
        return Err("message text cannot be empty".to_string());
    }
    let task = resolve_task_id(state, id)?;
    let now = now_ms();

    // Record the person's own message verbatim (never add a restating system line).
    append_task_message(&state.db, &task.id, "human", text, None, None, None, now)
        .map_err(err_str)?;

    let current = parse_status(&task.status).map_err(err_str)?;
    let (outcome, updated) = match current {
        TaskStatus::PausedUser
        | TaskStatus::Cancelled
        | TaskStatus::PausedQuota
        | TaskStatus::Failed
        | TaskStatus::AwaitingHuman => {
            let next = resume_task(&state.db, &task.id, now).map_err(err_str)?;
            state.nudge_scheduler();
            ("requeued", next)
        }
        TaskStatus::Completed => {
            let next = set_status(
                &state.db,
                &task.id,
                TaskStatus::Ready,
                StatusExtra {
                    hold_reason: Some(None),
                    hold_until: Some(None),
                    ..Default::default()
                },
                now,
            )
            .map_err(err_str)?;
            state.nudge_scheduler();
            ("requeued", next)
        }
        _ => ("queued", task),
    };

    let out = task_to_json(state, &updated);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    Ok(json!({
        "ok": true,
        "outcome": outcome,
        "task": out,
    }))
}

fn rpc_task_resolve(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let note = opt_str(params, "note");
    let task = resolve_task_id(state, id)?;
    let now = now_ms();

    // Written down as human judgment, never as agent task_complete verification.
    append_task_message(
        &state.db,
        &task.id,
        "system",
        "Marked done by you",
        None,
        Some("resolved"),
        note,
        now,
    )
    .map_err(err_str)?;

    // Do not set assignee = "human"; `set_status` admits dependents from inside.
    let updated = set_status(
        &state.db,
        &task.id,
        TaskStatus::Completed,
        StatusExtra {
            hold_reason: Some(None),
            hold_until: Some(None),
            ..Default::default()
        },
        now,
    )
    .map_err(err_str)?;

    settle_overtaken_consults(
        state,
        &task.id,
        &["decompose", "route", "gate", "title", "triage"],
        "the task is completed",
        now,
    );

    let out = task_to_json(state, &updated);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    state.nudge_scheduler();
    Ok(out)
}

fn rpc_task_estimate(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task_id(state, id)?;

    let hist_tokens: Vec<i64> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select input_tokens + output_tokens from runs where outcome = 'completed' and (input_tokens + output_tokens) > 0",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, i64>(0)?);
            }
            Ok(out)
        })
        .unwrap_or_default();

    let (tokens, confidence, basis) = if hist_tokens.len() >= 3 {
        let mut sorted = hist_tokens;
        sorted.sort_unstable();
        let med = sorted[sorted.len() / 2];
        (
            med,
            "medium",
            format!("median of {} completed fleet run(s)", sorted.len()),
        )
    } else {
        let base = if task.kind == "plan" { 12_000 } else { 25_000 };
        let title_bonus = (task.title.len() as i64).min(200) * 10;
        (
            base + title_bonus,
            "low",
            format!(
                "default {} heuristic (only {} completed metered run(s) recorded)",
                task.kind,
                hist_tokens.len()
            ),
        )
    };

    Ok(json!({
        "taskId": task.id,
        "tokens": tokens,
        "confidence": confidence,
        "basis": basis,
    }))
}

fn task_project_root(state: &RpcState, task: &Task) -> Result<String, String> {
    let pid = task
        .project_id
        .as_deref()
        .ok_or_else(|| format!("task t{} has no project", task.seq))?;
    let proj = state
        .db
        .get_project(pid)
        .map_err(err_str)?
        .ok_or_else(|| format!("project '{pid}' not found"))?;
    Ok(proj.root)
}

fn is_internal_vcs_path(rel_path: &str) -> bool {
    rel_path
        .split(['/', '\\'])
        .any(|part| part == ".jj" || part == ".git")
}

fn task_project_vcs(state: &RpcState, task: &Task) -> String {
    task.project_id
        .as_deref()
        .and_then(|pid| state.db.get_project(pid).ok().flatten())
        .map(|p| p.vcs)
        .unwrap_or_else(|| "none".to_string())
}

fn ensure_jj_exported(state: &RpcState, task: &Task, root_path: &Path) {
    if task_project_vcs(state, task) == "jj" && warmstart_os::which("jj").is_some() {
        let root_str = root_path.to_string_lossy().into_owned();
        let _ = super::projects::run_jj(
            root_path,
            &["--ignore-working-copy", "-R", &root_str, "git", "export"],
        );
    }
}

fn next_branch_name(task: &Task, current_branch: &str, next_unit: i64) -> String {
    let prefix_plain = format!("warmstart/t{}-", task.seq);
    let prefix_unit = format!("warmstart/t{}.", task.seq);
    let slug = if let Some(rest) = current_branch.strip_prefix(&prefix_unit) {
        rest.split_once('-').map(|(_, s)| s).unwrap_or(rest)
    } else if let Some(rest) = current_branch.strip_prefix(&prefix_plain) {
        rest
    } else {
        current_branch
    };
    let clean_slug = if slug.trim().is_empty() {
        "task"
    } else {
        slug
    };
    format!("warmstart/t{}.{next_unit}-{clean_slug}", task.seq)
}

fn rpc_task_diff_summary(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task_id(state, id)?;
    let root = task_project_root(state, &task)?;
    let root_path = Path::new(&root);
    ensure_jj_exported(state, &task, root_path);

    let output = match task.branch.as_deref() {
        Some(branch) => {
            let base = task.landing_target.as_deref().unwrap_or("main");
            let range = format!("{base}...{branch}");
            git(root_path, &["diff", "--numstat", &range])
        }
        None => git(root_path, &["diff", "--numstat"]),
    }
    .map_err(err_str)?;

    let mut files = Vec::new();
    let mut total_ins = 0i64;
    let mut total_del = 0i64;
    let output = String::from_utf8_lossy(&output).into_owned();
    for line in output.lines() {
        let mut parts = line.split('\t');
        let (Some(ins_s), Some(del_s), Some(file_path)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let ins = ins_s.parse::<i64>().unwrap_or(0);
        let del = del_s.parse::<i64>().unwrap_or(0);
        total_ins += ins;
        total_del += del;
        files.push(json!({
            "path": file_path,
            "insertions": ins,
            "deletions": del,
        }));
    }

    Ok(json!({
        "ok": true,
        "taskId": task.id,
        "branch": task.branch,
        "base": task.landing_target.unwrap_or_else(|| "main".to_string()),
        "files": files,
        "totalInsertions": total_ins,
        "totalDeletions": total_del,
    }))
}

fn rpc_task_diff_file(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let rel_path = req_str(params, "path")?;
    let task = resolve_task_id(state, id)?;
    let root = task_project_root(state, &task)?;
    let root_path = Path::new(&root);
    let candidate = root_path.join(rel_path);
    if !warmstart_os::within_path(root_path, &candidate) {
        return Err(format!("path '{rel_path}' escapes the project root"));
    }
    if is_internal_vcs_path(rel_path) {
        return Ok(json!({ "ok": false, "reason": "invalid file path" }));
    }
    ensure_jj_exported(state, &task, root_path);

    let diff = match task.branch.as_deref() {
        Some(branch) => {
            let base = task.landing_target.as_deref().unwrap_or("main");
            let range = format!("{base}...{branch}");
            git(root_path, &["diff", &range, "--", rel_path])
        }
        None => git(root_path, &["diff", "--", rel_path]),
    }
    .map_err(err_str)?;

    let diff = String::from_utf8_lossy(&diff).into_owned();
    Ok(json!({
        "ok": true,
        "path": rel_path,
        "patch": diff,
        "diff": diff,
    }))
}

fn rpc_task_file_content(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let rel_path = req_str(params, "path")?;
    let task = resolve_task_id(state, id)?;
    let root = task_project_root(state, &task)?;
    let root_path = Path::new(&root);
    let candidate = root_path.join(rel_path);
    if !warmstart_os::within_path(root_path, &candidate) {
        return Err(format!("path '{rel_path}' escapes the project root"));
    }
    if is_internal_vcs_path(rel_path) {
        return Ok(json!({ "ok": false, "reason": "invalid file path" }));
    }
    ensure_jj_exported(state, &task, root_path);

    let bytes = if let Some(branch) = task.branch.as_deref() {
        let git_rel = rel_path.replace('\\', "/");
        match git(root_path, &["show", &format!("{branch}:{git_rel}")]) {
            Ok(b) => b,
            Err(show_err) => {
                if candidate.is_file() {
                    std::fs::read(&candidate)
                        .map_err(|e| format!("could not read '{rel_path}': {e}"))?
                } else {
                    return Err(format!(
                        "could not read '{rel_path}' on branch '{branch}': {show_err}"
                    ));
                }
            }
        }
    } else {
        std::fs::read(&candidate).map_err(|e| format!("could not read '{rel_path}': {e}"))?
    };

    let truncated = bytes.len() > MAX_FILE_READ_BYTES;
    let slice = if truncated {
        &bytes[..MAX_FILE_READ_BYTES]
    } else {
        &bytes[..]
    };
    let content = String::from_utf8_lossy(slice).into_owned();
    Ok(json!({
        "ok": true,
        "path": rel_path,
        "content": content,
        "truncated": truncated,
    }))
}

fn rpc_task_land_conversation(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task_id(state, id)?;
    let project = task
        .project_id
        .as_deref()
        .and_then(|pid| state.db.get_project(pid).ok().flatten());
    let proj_target = project.as_ref().and_then(|p| {
        let cfg: Value = serde_json::from_str(&p.config_json).unwrap_or_else(|_| json!({}));
        cfg.get("landing")
            .and_then(|l| l.get("target"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    });
    let target = opt_str(params, "target")
        .or(task.landing_target.as_deref())
        .or(proj_target.as_deref())
        .unwrap_or("main")
        .to_string();

    let Some(branch) = task.branch.as_deref() else {
        return Ok(json!({
            "ok": false,
            "taskId": task.id,
            "target": target,
            "commitsOnlyOn": 0,
            "landed": false,
            "reason": "task has no branch to land",
        }));
    };

    let root = task_project_root(state, &task)?;
    let root_path = Path::new(&root);
    ensure_jj_exported(state, &task, root_path);
    let backend = GitBackend;
    let ref_name = landed_ref(&backend, root_path, &target).map_err(err_str)?;
    let unique = commits_only_on(&backend, root_path, branch, &ref_name, &[]).map_err(err_str)?;

    if unique == 0 {
        return Ok(json!({
            "ok": false,
            "taskId": task.id,
            "branch": branch,
            "target": ref_name,
            "commitsOnlyOn": 0,
            "landed": false,
            "reason": format!("branch '{branch}' has no commits beyond '{ref_name}'"),
        }));
    }

    let vcs = project.as_ref().map(|p| p.vcs.as_str()).unwrap_or("git");
    if vcs == "jj" {
        let root_str = root_path.to_string_lossy().into_owned();
        super::projects::run_jj(
            root_path,
            &["-R", &root_str, "bookmark", "set", &target, "-r", branch],
        )?;
        let _ = super::projects::run_jj(root_path, &["-R", &root_str, "bookmark", "delete", branch]);
        super::projects::run_jj(root_path, &["-R", &root_str, "new", &target])?;
        let _ = super::projects::run_jj(root_path, &["-R", &root_str, "git", "export"]);
    } else {
        if git(root_path, &["merge", "--ff-only", branch]).is_err() {
            git(root_path, &["merge", "--no-edit", branch]).map_err(err_str)?;
        }
        let _ = git(root_path, &["branch", "-d", branch]);
    }

    let next_unit = task.branch_unit.unwrap_or(1) + 1;
    let next_branch = next_branch_name(&task, branch, next_unit);
    let now = now_ms();
    state
        .db
        .write(|tx| {
            tx.execute(
                "update tasks set branch_unit = ?, branch = ?, updated_at = ? where id = ?",
                (next_unit, &next_branch, now, &task.id),
            )?;
            Ok(())
        })
        .map_err(err_str)?;

    if let Ok(Some(updated)) = state.db.get_task(&task.id) {
        let out = task_to_json(state, &updated);
        state.broadcast(&json!({ "type": "task.changed", "task": out }));
    }

    Ok(json!({
        "ok": true,
        "taskId": task.id,
        "branch": next_branch,
        "branchUnit": next_unit,
        "target": ref_name,
        "commitsOnlyOn": unique,
        "landed": true,
        "reason": format!("landed {unique} commit(s) onto '{ref_name}'"),
    }))
}

pub(crate) fn task_to_json(state: &RpcState, t: &Task) -> Value {
    let constraints: Value =
        serde_json::from_str(&t.constraints_json).unwrap_or_else(|_| json!({}));
    let cancel: Value = t
        .cancel_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let ran_on: Option<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select worker_id from runs where task_id = ? order by started_at desc limit 1",
            )?;
            let mut rows = stmt.query((&t.id,))?;
            match rows.next()? {
                Some(row) => Ok(Some(row.get::<_, String>(0)?)),
                None => Ok(None),
            }
        })
        .ok()
        .flatten();
    let status_norm = parse_status(&t.status)
        .map(status_to_str)
        .unwrap_or(t.status.as_str());

    json!({
        "id": t.id,
        "seq": t.seq,
        "title": t.title,
        "status": status_norm,
        "kind": t.kind,
        "priority": t.priority,
        "projectId": t.project_id,
        "parentTaskId": t.parent_task_id,
        "assignee": t.assignee,
        "ranOn": ran_on,
        "notBefore": t.not_before,
        "deadline": t.deadline,
        "handoffNote": t.handoff_note,
        "holdReason": t.hold_reason,
        "holdUntil": t.hold_until,
        "cancel": cancel,
        "constraints": constraints,
        "branch": t.branch,
        "branchUnit": t.branch_unit,
        "finishPolicy": t.finish_policy,
        "landingTarget": t.landing_target,
        "workspaceMode": t.workspace_mode,
        "createdAt": t.created_at,
        "updatedAt": t.updated_at,
        "deletedAt": t.deleted_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tokio::sync::{broadcast, watch};
    use uuid::Uuid;
    use warmstart_adapters::AdapterRegistry;
    use warmstart_cost::CostModelCatalog;
    use warmstart_db::{Db, NewWorker};
    use warmstart_runner::{AgentTokenStore, SessionRegistry};

    use crate::performance::TimingMetrics;

    struct TestState {
        dir: PathBuf,
        state: RpcState,
    }

    impl TestState {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("warmstart-tasks-test-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            let db = Arc::new(Db::open(dir.join("warmstart.db")).expect("open db"));
            let cm_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels");
            let cost_models = Arc::new(CostModelCatalog::load_from_dir(&cm_dir).expect("load costmodels"));
            let adapters = Arc::new(AdapterRegistry::builtin());
            let tokens = Arc::new(AgentTokenStore::new());
            let sessions = Arc::new(SessionRegistry::new(tokens, Some(Arc::clone(&db))));
            let timings = Arc::new(TimingMetrics::default());
            let (events_tx, _) = broadcast::channel(32);
            let (shutdown_tx, _) = watch::channel(false);
            let state = RpcState::new(
                db,
                cost_models,
                adapters,
                sessions,
                timings,
                events_tx,
                "test".to_string(),
                now_ms(),
                shutdown_tx,
                dir.clone(),
            );
            Self { dir, state }
        }

        fn insert_worker(&self, id: &str, adapter_id: &str, default_model: Option<&str>) {
            let mut w = self
                .state
                .db
                .insert_worker(&NewWorker {
                    id: id.to_string(),
                    adapter_id: adapter_id.to_string(),
                    label: id.to_string(),
                    isolation_root: self.dir.join(id).to_string_lossy().into_owned(),
                    created_at: now_ms(),
                })
                .expect("insert worker");
            if default_model.is_some() {
                w.default_model = default_model.map(ToOwned::to_owned);
                self.state.db.update_worker(&w).expect("update worker");
            }
        }
    }

    impl Drop for TestState {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn effort_validation_accepts_supported_and_refuses_unsupported_and_empty() {
        let t = TestState::new();
        t.insert_worker("w-claude", "claude-code", None);

        let ok = validate_and_normalize_constraints(
            &t.state,
            Some(&json!({ "workerId": "w-claude", "model": "claude-opus-5-5", "effort": "max" })),
        );
        assert!(ok.is_ok(), "expected opus-5-5 max to pass, got {ok:?}");

        let haiku_err = validate_and_normalize_constraints(
            &t.state,
            Some(&json!({ "workerId": "w-claude", "model": "claude-haiku-4-5", "effort": "max" })),
        )
        .unwrap_err();
        assert!(
            haiku_err.contains("no effort level"),
            "unexpected haiku error: {haiku_err}"
        );

        let bad_level = validate_and_normalize_constraints(
            &t.state,
            Some(&json!({ "workerId": "w-claude", "model": "claude-opus-5-5", "effort": "ultra" })),
        )
        .unwrap_err();
        assert!(
            bad_level.contains("no effort level"),
            "unexpected bad level error: {bad_level}"
        );
    }

    #[test]
    fn effort_without_model_checks_inherited_and_refuses_missing_or_unsupported() {
        let t = TestState::new();
        t.insert_worker("w-none", "claude-code", None);
        t.insert_worker("w-haiku", "claude-code", Some("claude-haiku-4-5"));
        t.insert_worker("w-opus", "claude-code", Some("claude-opus-5-5"));
        t.insert_worker("w-agy", "antigravity-cli", None);

        let no_adapter = validate_and_normalize_constraints(
            &t.state,
            Some(&json!({ "effort": "max" })),
        )
        .unwrap_err();
        assert!(no_adapter.contains("choose a worker"));

        let no_model = validate_and_normalize_constraints(
            &t.state,
            Some(&json!({ "workerId": "w-none", "effort": "max" })),
        )
        .unwrap_err();
        assert!(
            no_model.contains("without a model"),
            "unexpected no-model error: {no_model}"
        );

        let haiku_default = validate_and_normalize_constraints(
            &t.state,
            Some(&json!({ "workerId": "w-haiku", "effort": "max" })),
        )
        .unwrap_err();
        assert!(
            haiku_default.contains("no effort level"),
            "unexpected haiku default error: {haiku_default}"
        );

        let opus_default = validate_and_normalize_constraints(
            &t.state,
            Some(&json!({ "workerId": "w-opus", "effort": "max" })),
        );
        assert!(
            opus_default.is_ok(),
            "expected inherited opus-5-5 max to pass, got {opus_default:?}"
        );

        let agy_effort = validate_and_normalize_constraints(
            &t.state,
            Some(&json!({ "workerId": "w-agy", "effort": "high" })),
        )
        .unwrap_err();
        assert!(
            agy_effort.contains("without a model"),
            "unexpected agy error: {agy_effort}"
        );

        let by_worker_err = validate_and_normalize_constraints(
            &t.state,
            Some(&json!({
                "modelsByWorker": { "w-none": "claude-haiku-4-5" },
                "effortsByWorker": { "w-none": "max" }
            })),
        )
        .unwrap_err();
        assert!(
            by_worker_err.contains("no effort level"),
            "unexpected effortsByWorker error: {by_worker_err}"
        );
    }

    #[test]
    fn cancel_to_cancelled_settles_pending_decompose_consult() {
        let t = TestState::new();
        let created = rpc_task_create(
            &t.state,
            Some(&json!({ "title": "plan to cancel" })),
            "plan",
        )
        .expect("create plan task");
        let task_id = created["id"].as_str().unwrap();

        t.state
            .db
            .write(|tx| {
                tx.execute(
                    "insert into consults (id, kind, subject_id, status, question, created_at)
                     values ('c-1', 'decompose', ?, 'pending', 'Decompose?', ?)",
                    (task_id, now_ms()),
                )?;
                Ok(())
            })
            .expect("insert consult");

        let cancelled = rpc_task_cancel(
            &t.state,
            Some(&json!({ "id": task_id, "restingState": "cancelled" })),
        )
        .expect("cancel task");
        assert_eq!(cancelled["status"], "cancelled");

        let (pending, status): (i64, String) = t
            .state
            .db
            .read(|conn| {
                let pending: i64 = conn.query_row(
                    "select count(*) from consults where status = 'pending'",
                    [],
                    |r| r.get(0),
                )?;
                let status: String = conn.query_row(
                    "select status from consults where id = 'c-1'",
                    [],
                    |r| r.get(0),
                )?;
                Ok((pending, status))
            })
            .expect("read consult");
        assert_eq!(pending, 0);
        assert_eq!(status, "failed");
    }
}
