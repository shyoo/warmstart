//! Worker-tier `agent.*` RPC handlers.
//!
//! `agent.complete` is the **sole** signal that completes a task for an agent run; clean exits
//! never complete tasks (`AGENTS.md` invariant).

use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::oneshot;
use uuid::Uuid;
use warmstart_db::Task;
use warmstart_protocol::{ObjectivePreset, TaskStatus};
use warmstart_workflow::lifecycle::{
    add_dependency, admit, append_task_message, complete_by_signal, create_task, set_status,
    DependencyRequirement, StatusExtra, TaskCreateInput,
};
use warmstart_workflow::questions::{create_question, NewQuestionInput};
use warmstart_workflow::split::{
    apply_split, delegation_status_for, delegations_for, validate_split, verify_delegation_token,
    SplitPiece, SplitPlan,
};

use super::projects::project_to_json;
use super::tasks::task_to_json;
use super::{err_str, opt_bool, opt_i64, opt_str, req_str, RpcState};
use crate::performance::now_ms;

const SPLIT_APPROVAL_TIMEOUT: Duration = Duration::from_secs(25);
const DEFAULT_ESTIMATED_TOKENS: i64 = 12_250;

/// Settle pending consults that have been overtaken by a task lifecycle transition.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RiskGate {
    Auto,
    Controller,
    Human,
}

fn cost_weight_from_objective_json(raw: &str) -> Option<f64> {
    let val: Value = serde_json::from_str(raw).ok()?;
    val.get("cost").and_then(Value::as_f64)
}

fn resolve_cost_weight(state: &RpcState, child: &Task) -> f64 {
    if let Some(raw) = child.objective_json.as_deref() {
        if let Some(c) = cost_weight_from_objective_json(raw) {
            return c;
        }
    }
    if let Some(pid) = child.project_id.as_deref() {
        if let Ok(Some(proj)) = state.db.get_project(pid) {
            if let Ok(cfg) = serde_json::from_str::<Value>(&proj.config_json) {
                if let Some(c) = cfg
                    .get("objective")
                    .and_then(|o| o.get("cost"))
                    .and_then(Value::as_f64)
                {
                    return c;
                }
            }
        }
    }
    if let Ok(Some((val, _))) = state.db.get_setting::<Value>("objective") {
        if let Some(c) = val.get("cost").and_then(Value::as_f64) {
            return c;
        }
    }
    ObjectivePreset::Balanced.weights().cost
}

fn project_label(state: &RpcState, project_id: Option<&str>, fallback: &str) -> String {
    let Some(pid) = project_id else {
        return "no project".to_string();
    };
    state
        .db
        .get_project(pid)
        .ok()
        .flatten()
        .map(|p| p.name)
        .unwrap_or_else(|| fallback.to_string())
}

fn mandate_allowed(mandate_json: &str) -> Vec<String> {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(mandate_json) else {
        return Vec::new();
    };
    map.get("allowed")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn narrow_mandate_json(parent_mandate_json: &str) -> String {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(parent_mandate_json) else {
        return "{}".to_string();
    };
    if let Some(allowed) = map.get("allowed").and_then(Value::as_array) {
        return json!({ "allowed": allowed }).to_string();
    }
    "{}".to_string()
}

/// Risk gate mirroring `riskOf` in `src/daemon/judgment.ts` (including t1608/t1615 auto-admit rules).
fn risk_of(state: &RpcState, child: &Task, parent: &Task) -> (RiskGate, String) {
    let cost = resolve_cost_weight(state, child);
    let gate_above_depth = if cost > 0.5 { 1 } else { 2 };

    if child.lineage_depth > 2 {
        return (
            RiskGate::Human,
            "three agent generations from anything a person asked for".to_string(),
        );
    }

    // t1608: cross-project filings skip the controller gate and auto-admit.
    if parent.project_id != child.project_id {
        let from_name = project_label(state, parent.project_id.as_deref(), "another project");
        let to_name = project_label(state, child.project_id.as_deref(), "no project");
        return (
            RiskGate::Auto,
            format!(
                "targets another project ({to_name}, filed from t{} in {from_name})",
                parent.seq
            ),
        );
    }

    // Parent budget check.
    if let Ok(Value::Object(budget)) = serde_json::from_str::<Value>(&parent.budget_json) {
        let granted = budget
            .get("grantedTokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if granted > 0 {
            let spent = budget
                .get("spentTokens")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let remaining = (granted - spent).max(0);
            let estimate = child.est_tokens.unwrap_or(DEFAULT_ESTIMATED_TOKENS);
            if estimate > remaining {
                return (
                    RiskGate::Controller,
                    format!(
                        "estimated {estimate} tokens against {remaining} left in its parent's budget"
                    ),
                );
            }
        }
    }

    // t1615: follow-ups filed during an interactive conversation skip the controller gate.
    if parent.kind == "conversation" {
        return (
            RiskGate::Auto,
            format!("filed during interactive conversation t{}", parent.seq),
        );
    }

    let allowed = mandate_allowed(&child.mandate_json);
    let can_push = allowed.iter().any(|a| a == "push");
    let can_commit = allowed.iter().any(|a| a == "commit");
    if can_push && child.lineage_depth > gate_above_depth {
        return (
            RiskGate::Controller,
            "can push, and is more than one generation from a person".to_string(),
        );
    }
    if can_commit || can_push {
        return (RiskGate::Controller, "writes to a repository".to_string());
    }

    (
        RiskGate::Auto,
        "read-only or small, within its parent's budget".to_string(),
    )
}

/// Apply the risk gate outcome to a newly created `paused_user` child task.
/// Mirrors `admitAgentTask` in `src/daemon/api/support.ts`.
fn admit_agent_task(
    state: &RpcState,
    child: &Task,
    parent: &Task,
    now: i64,
) -> Result<(), String> {
    let (gate, why) = risk_of(state, child, parent);
    let detail = format!("{why}.");

    match gate {
        RiskGate::Auto => {
            append_task_message(
                &state.db,
                &child.id,
                "system",
                "Admitted automatically",
                None,
                Some("admitted"),
                Some(&detail),
                now,
            )
            .map_err(err_str)?;
            set_status(&state.db, &child.id, TaskStatus::Ready, StatusExtra::default(), now)
                .map_err(err_str)?;
            admit(&state.db, &child.id, now).map_err(err_str)?;
        }
        RiskGate::Human => {
            append_task_message(
                &state.db,
                &child.id,
                "system",
                "Held for you",
                None,
                None,
                Some(&detail),
                now,
            )
            .map_err(err_str)?;
            if let Some(mut fresh) = state.db.get_task(&child.id).map_err(err_str)? {
                fresh.assignee_hint = Some("human".to_string());
                fresh.updated_at = now;
                state.db.update_task(&fresh).map_err(err_str)?;
            }
            set_status(
                &state.db,
                &child.id,
                TaskStatus::AwaitingHuman,
                StatusExtra {
                    assignee: Some(Some("human".to_string())),
                    hold_reason: Some(Some(format!(
                        "an agent filed this and it needs your decision: {why}"
                    ))),
                    ..Default::default()
                },
                now,
            )
            .map_err(err_str)?;
        }
        RiskGate::Controller => {
            append_task_message(
                &state.db,
                &child.id,
                "system",
                "Held for the controller to review",
                None,
                None,
                Some(&detail),
                now,
            )
            .map_err(err_str)?;
            set_status(
                &state.db,
                &child.id,
                TaskStatus::PausedUser,
                StatusExtra {
                    hold_reason: Some(Some(format!("waiting for controller review: {why}"))),
                    ..Default::default()
                },
                now,
            )
            .map_err(err_str)?;
            let consult_id = format!("consult-{}", Uuid::new_v4().simple());
            let question = format!(
                "Gate review for agent-filed task t{}: {} ({why})",
                child.seq, child.title
            );
            state
                .db
                .write(|tx| {
                    tx.execute(
                        "insert into consults (id, kind, subject_id, status, question, created_at)
                         values (?, 'gate', ?, 'pending', ?, ?)",
                        (&consult_id, &child.id, &question, now),
                    )?;
                    Ok(())
                })
                .map_err(err_str)?;
        }
    }
    Ok(())
}

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        "agent.complete" => rpc_agent_complete(state, params),
        "agent.awaitHuman" => rpc_agent_await_human(state, params),
        "agent.createTask" => rpc_agent_create_task(state, params),
        "agent.split" => rpc_agent_split_sync(state, params),
        "agent.depend" => rpc_agent_depend(state, params),
        "agent.handoff" => rpc_agent_handoff(state, params),
        "agent.projectList" => rpc_agent_project_list(state, params),
        "agent.taskRead" => rpc_agent_task_read(state, params),
        "agent.projectSettings" => rpc_agent_project_settings(state, params),
        "agent.delegationStatus" => rpc_agent_delegation_status(state, params),
        other => Err(format!("unknown agent method '{other}'")),
    }
}

/// Look up the open run `(run_id, task_id, worker_id)` belonging to `session_id`.
fn open_run_for_session(
    state: &RpcState,
    session_id: &str,
) -> Result<Option<(String, String, String)>, String> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, task_id, worker_id
                   from runs
                  where session_id = ?
                    and ended_at is null
                    and task_id is not null
                  order by started_at desc
                  limit 1",
            )?;
            let mut rows = stmt.query((session_id,))?;
            match rows.next()? {
                Some(row) => {
                    let run_id: String = row.get(0)?;
                    let task_id: String = row.get(1)?;
                    let worker_id: String = row.get(2)?;
                    Ok(Some((run_id, task_id, worker_id)))
                }
                None => Ok(None),
            }
        })
        .map_err(err_str)
}

fn rpc_agent_complete(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let summary = opt_str(params, "summary")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Completed");

    let Some((run_id, task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({ "ok": true }));
    };

    let task = state
        .db
        .get_task(&task_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{task_id}' not found"))?;
    if task.status == "awaiting_human" {
        return Ok(json!({ "ok": true }));
    }

    let now = now_ms();
    let updated = complete_by_signal(&state.db, &task_id, Some(&run_id), summary, now)
        .map_err(err_str)?;
    super::workflow::void_open_questions_for_task(state, &task_id, "task completed", now);
    settle_overtaken_consults(
        state,
        &task_id,
        &["decompose", "route", "gate", "title", "triage"],
        "the task is completed",
        now,
    );
    let out = task_to_json(state, &updated);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    if updated.kind == "work"
        && updated.project_id.is_some()
        && updated.branch.is_some()
        && !state.runtime_tracker.is_task_landing(&updated.id)
    {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let land_state = state.clone();
            let land_task_id = updated.id.clone();
            handle.spawn_blocking(move || {
                if let Err(err) = crate::runtime::auto_land::land_completed_task(
                    &land_state,
                    &land_state.runtime_tracker,
                    &land_state.check_cache,
                    &land_task_id,
                    crate::scheduler_loop::DEFAULT_CHECK_TIMEOUT_MS,
                    now_ms(),
                ) {
                    tracing::warn!("auto-land failed for {land_task_id}: {err}");
                }
            });
        }
    }
    state.nudge_scheduler();
    Ok(json!({
        "ok": true,
        "taskId": updated.id,
        "status": updated.status,
    }))
}

fn rpc_agent_await_human(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let reason = opt_str(params, "reason")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Waiting for operator input");

    let Some((run_id, task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({
            "ok": false,
            "reply": "This session has no open run, so it cannot hand over to a person.",
        }));
    };

    let now = now_ms();
    state
        .db
        .write(|tx| {
            tx.execute(
                "update runs set ended_at = coalesce(ended_at, ?), outcome = 'blocked', note = ? where id = ?",
                (now, reason, &run_id),
            )?;
            Ok(())
        })
        .map_err(err_str)?;

    append_task_message(
        &state.db,
        &task_id,
        "agent",
        reason,
        Some(&run_id),
        Some("await_human"),
        None,
        now,
    )
    .map_err(err_str)?;

    let updated = set_status(
        &state.db,
        &task_id,
        TaskStatus::AwaitingHuman,
        StatusExtra {
            hold_reason: Some(Some(reason.to_string())),
            ..Default::default()
        },
        now,
    )
    .map_err(err_str)?;
    settle_overtaken_consults(
        state,
        &task_id,
        &["decompose", "route", "gate"],
        "the task is awaiting_human",
        now,
    );

    let out = task_to_json(state, &updated);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    Ok(json!({
        "ok": true,
        "taskId": updated.id,
        "status": updated.status,
    }))
}

fn rpc_agent_handoff(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let note = opt_str(params, "note").unwrap_or("").trim();

    let Some((run_id, task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({ "ok": true }));
    };

    let now = now_ms();
    if let Some(mut task) = state.db.get_task(&task_id).map_err(err_str)? {
        task.handoff_note = Some(note.to_string());
        task.updated_at = now;
        state.db.update_task(&task).map_err(err_str)?;
        append_task_message(
            &state.db,
            &task_id,
            "agent",
            &format!("Handoff recorded: {note}"),
            Some(&run_id),
            Some("handoff"),
            None,
            now,
        )
        .map_err(err_str)?;
        let out = task_to_json(state, &task);
        state.broadcast(&json!({ "type": "task.changed", "task": out }));
    }

    Ok(json!({ "ok": true }))
}

fn rpc_agent_project_list(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let current_project_id = opt_str(params, "sessionId")
        .and_then(|sid| open_run_for_session(state, sid).ok().flatten())
        .and_then(|(_, task_id, _)| state.db.get_task(&task_id).ok().flatten())
        .and_then(|t| t.project_id);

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
            let mut val = project_to_json(&p);
            val["current"] = Value::Bool(current_project_id.as_deref() == Some(p.id.as_str()));
            out.push(val);
        }
    }
    Ok(Value::Array(out))
}

fn resolve_target_project(state: &RpcState, query: &str) -> Result<Option<String>, String> {
    if let Some(p) = state.db.get_project(query).map_err(err_str)? {
        if p.deleted_at.is_none() {
            return Ok(Some(p.id));
        }
    }
    let rows = state
        .db
        .read(|conn| {
            let mut stmt =
                conn.prepare("select id, name, root from projects where deleted_at is null")?;
            let mut list = Vec::new();
            let mut iter = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for item in &mut iter {
                list.push(item?);
            }
            Ok(list)
        })
        .map_err(err_str)?;

    for (id, name, root) in rows {
        if name.eq_ignore_ascii_case(query) || warmstart_os::same_path(&root, query) {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

fn rpc_agent_create_task(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_run_id, parent_task_id, _worker_id)) = open_run_for_session(state, session_id)?
    else {
        return Ok(json!({
            "ok": false,
            "reason": "This session is not working on a task",
        }));
    };

    let title = opt_str(params, "title").unwrap_or("").trim();
    if title.is_empty() {
        return Ok(json!({
            "ok": false,
            "reason": "task title must not be empty",
        }));
    }

    let parent = state
        .db
        .get_task(&parent_task_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("parent task '{parent_task_id}' not found"))?;

    let target_project_id = match opt_str(params, "project").filter(|s| !s.trim().is_empty()) {
        Some(q) => match resolve_target_project(state, q)? {
            Some(pid) => Some(pid),
            None => {
                return Ok(json!({
                    "ok": false,
                    "reason": format!("project '{q}' not found"),
                }))
            }
        },
        None => parent.project_id.clone(),
    };

    let aggregate = opt_bool(params, "aggregate").unwrap_or(false);
    let landing_target = if aggregate {
        if target_project_id != parent.project_id {
            return Ok(json!({
                "ok": false,
                "reason": "cannot aggregate a task filed in another project",
            }));
        }
        match parent.branch.clone() {
            Some(branch) => Some(branch),
            None => {
                return Ok(json!({
                    "ok": false,
                    "reason": "this task has no branch to aggregate into, so file the follow-up normally instead",
                }))
            }
        }
    } else {
        None
    };

    let priority = opt_str(params, "priority").unwrap_or("P2").to_string();
    if !matches!(priority.as_str(), "P0" | "P1" | "P2" | "P3") {
        return Ok(json!({
            "ok": false,
            "reason": format!("priority must be one of P0, P1, P2, P3 (got \"{priority}\")"),
        }));
    }
    let not_before = opt_i64(params, "notBefore");
    let mandate_json = narrow_mandate_json(&parent.mandate_json);
    let now = now_ms();
    // Create held first, assess against inherited mandate/budget, then release or hold.
    let child = create_task(
        &state.db,
        TaskCreateInput {
            title: title.to_string(),
            project_id: target_project_id,
            parent_task_id: Some(parent_task_id),
            priority,
            lineage_depth: parent.lineage_depth + 1,
            mandate_json,
            created_by_json: json!({ "kind": "agent", "sessionId": session_id }).to_string(),
            landing_target,
            not_before,
            status: Some(TaskStatus::PausedUser),
            ..Default::default()
        },
        now,
    )
    .map_err(err_str)?;

    if let Some(prompt) = opt_str(params, "prompt").filter(|s| !s.trim().is_empty()) {
        append_task_message(&state.db, &child.id, "human", prompt, None, None, None, now)
            .map_err(err_str)?;
    }

    admit_agent_task(state, &child, &parent, now)?;

    let fresh = state
        .db
        .get_task(&child.id)
        .map_err(err_str)?
        .unwrap_or(child);
    let out = task_to_json(state, &fresh);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    state.nudge_scheduler();

    let mut resp = json!({
        "ok": true,
        "id": fresh.id,
        "seq": fresh.seq,
        "projectId": fresh.project_id,
        "status": fresh.status,
    });
    if let Some(nb) = fresh.not_before {
        resp["notBefore"] = json!(nb);
    }
    if let Some(ref lt) = fresh.landing_target {
        resp["landingTarget"] = json!(lt);
    }
    Ok(resp)
}

fn parse_split_plan(params: Option<&Value>) -> Result<SplitPlan, String> {
    let raw_pieces = params
        .and_then(|p| p.get("pieces"))
        .and_then(Value::as_array)
        .ok_or_else(|| "missing array 'pieces' param".to_string())?;

    let mut pieces = Vec::with_capacity(raw_pieces.len());
    for item in raw_pieces {
        let title = item.get("title").and_then(Value::as_str).map(ToOwned::to_owned);
        let instruction = item
            .get("instruction")
            .and_then(Value::as_str)
            .or_else(|| item.get("title").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        let depends_on = item
            .get("dependsOn")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_u64().map(|n| n as usize))
                    .collect()
            })
            .unwrap_or_default();
        pieces.push(SplitPiece {
            title,
            instruction,
            depends_on,
            worker: item.get("worker").and_then(Value::as_str).map(ToOwned::to_owned),
            adapter: item.get("adapter").and_then(Value::as_str).map(ToOwned::to_owned),
            model: item.get("model").and_then(Value::as_str).map(ToOwned::to_owned),
            effort: item.get("effort").and_then(Value::as_str).map(ToOwned::to_owned),
            class: None,
            priority: item.get("priority").and_then(Value::as_str).map(ToOwned::to_owned),
        });
    }

    Ok(SplitPlan {
        pieces,
        delegation: opt_bool(params, "delegation").unwrap_or(false),
        delegation_token: opt_str(params, "delegationToken").map(ToOwned::to_owned),
        requested: opt_bool(params, "requested").unwrap_or(false),
    })
}

struct ValidatedAgentSplit {
    session_id: String,
    task_id: String,
    plan: SplitPlan,
    validated: warmstart_workflow::split::ValidatedSplit,
}

fn validate_split_for_session(
    state: &RpcState,
    params: Option<&Value>,
) -> Result<Result<ValidatedAgentSplit, Value>, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_run_id, task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return Ok(Err(json!({
            "ok": false,
            "reply": "This session is not working on a task, so it cannot split one.",
        })));
    };
    let task = state
        .db
        .get_task(&task_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{task_id}' not found"))?;
    let plan = parse_split_plan(params)?;
    if plan.pieces.len() < 2 && !plan.delegation {
        return Ok(Err(json!({
            "ok": false,
            "reply": "A split requires at least 2 pieces.",
        })));
    }
    if task.branch.is_none() {
        return Ok(Err(json!({
            "ok": false,
            "reply": "This task has no branch yet; cannot split onto the trunk.",
        })));
    }
    match validate_split(&state.db, &task_id, &plan) {
        Ok(validated) => Ok(Ok(ValidatedAgentSplit {
            session_id: session_id.to_string(),
            task_id,
            plan,
            validated,
        })),
        Err(err) => Ok(Err(json!({
            "ok": false,
            "reply": err.to_string(),
        }))),
    }
}

fn rpc_agent_split_sync(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let ValidatedAgentSplit {
        session_id,
        task_id,
        plan,
        ..
    } = match validate_split_for_session(state, params)? {
        Ok(ok) => ok,
        Err(refusal) => return Ok(refusal),
    };

    let auto = opt_bool(params, "autoApprove").unwrap_or(false)
        || plan
            .delegation_token
            .as_deref()
            .is_some_and(|tok| verify_delegation_token(&state.db, &task_id, tok).unwrap_or(false));
    if !auto {
        return Ok(json!({
            "ok": false,
            "reply": "Split approval requires async question handling.",
        }));
    }

    let now = now_ms();
    let applied = apply_split(&state.db, &task_id, &plan, now).map_err(err_str)?;
    settle_overtaken_consults(
        state,
        &task_id,
        &["decompose", "route"],
        "the plan task was split",
        now,
    );
    state.broadcast(&json!({
        "type": "task.split",
        "sessionId": session_id,
        "parentTaskId": task_id,
        "seqs": applied.child_seqs,
    }));
    state.nudge_scheduler();
    Ok(json!({
        "ok": true,
        "seqs": applied.child_seqs,
        "childIds": applied.child_ids,
        "delegationId": applied.delegation_id,
    }))
}

pub(crate) async fn rpc_agent_split_async(
    state: &RpcState,
    params: Option<&Value>,
) -> Result<Value, String> {
    let ValidatedAgentSplit {
        session_id,
        task_id,
        plan,
        validated,
    } = match validate_split_for_session(state, params)? {
        Ok(ok) => ok,
        Err(refusal) => return Ok(refusal),
    };

    let auto = opt_bool(params, "autoApprove").unwrap_or(false)
        || plan
            .delegation_token
            .as_deref()
            .is_some_and(|tok| verify_delegation_token(&state.db, &task_id, tok).unwrap_or(false));

    if !auto {
        let now = now_ms();
        let split_run_id = open_run_for_session(state, &session_id)?
            .map(|(rid, _, _)| rid);
        let split_project_id = state
            .db
            .get_task(&task_id)
            .ok()
            .flatten()
            .and_then(|t| t.project_id);
        let options = json!([
            { "id": "approve", "label": "Approve" },
            { "id": "reject", "label": "Reject" }
        ]);
        let question = create_question(
            &state.db,
            NewQuestionInput {
                id: None,
                session_id: session_id.clone(),
                run_id: split_run_id,
                task_id: Some(task_id.clone()),
                project_id: split_project_id,
                origin: "task_split".to_string(),
                kind: "approval".to_string(),
                question: format!("Approve splitting into {} pieces?", validated.pieces.len()),
                header: Some("Task split".to_string()),
                options_json: Some(options.to_string()),
                wait_ms: Some(SPLIT_APPROVAL_TIMEOUT.as_millis() as i64),
                action_json: None,
            },
            now,
        )
        .map_err(err_str)?;

        let (tx, rx) = oneshot::channel::<Value>();
        if let Ok(mut waiters) = state.question_waiters.lock() {
            waiters.insert(question.id.clone(), tx);
        }
        state.broadcast(&json!({
            "type": "question.opened",
            "question": super::workflow::question_record_to_json(&question),
        }));

        let answer = match tokio::time::timeout(SPLIT_APPROVAL_TIMEOUT, rx).await {
            Ok(Ok(val)) => val,
            _ => {
                if let Ok(mut waiters) = state.question_waiters.lock() {
                    waiters.remove(&question.id);
                }
                return Ok(json!({
                    "ok": false,
                    "reply": "Split approval timed out without an answer.",
                }));
            }
        };

        let approved = answer
            .get("optionIds")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("approve")))
            || answer.as_str() == Some("approve");
        if !approved {
            return Ok(json!({
                "ok": false,
                "reply": "Split was declined.",
            }));
        }
    }

    let now = now_ms();
    let applied = apply_split(&state.db, &task_id, &plan, now).map_err(err_str)?;
    settle_overtaken_consults(
        state,
        &task_id,
        &["decompose", "route"],
        "the plan task was split",
        now,
    );
    state.broadcast(&json!({
        "type": "task.split",
        "sessionId": session_id,
        "parentTaskId": task_id,
        "seqs": applied.child_seqs,
    }));
    state.nudge_scheduler();
    Ok(json!({
        "ok": true,
        "seqs": applied.child_seqs,
        "childIds": applied.child_ids,
        "delegationId": applied.delegation_id,
    }))
}

fn find_task_by_seq(state: &RpcState, seq: i64) -> Result<Option<(String, Option<String>)>, String> {
    state
        .db
        .read(|conn| {
            let mut stmt =
                conn.prepare("select id, parent_task_id from tasks where seq = ? limit 1")?;
            let mut rows = stmt.query((seq,))?;
            match rows.next()? {
                Some(row) => Ok(Some((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))),
                None => Ok(None),
            }
        })
        .map_err(err_str)
}

fn rpc_agent_depend(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_run_id, parent_task_id, _worker_id)) = open_run_for_session(state, session_id)?
    else {
        return Ok(json!({
            "ok": false,
            "reason": "This session is not working on a task",
        }));
    };

    let task_seq = opt_i64(params, "taskSeq")
        .ok_or_else(|| "missing integer 'taskSeq' param".to_string())?;
    let depends_on_seq = opt_i64(params, "dependsOnSeq")
        .ok_or_else(|| "missing integer 'dependsOnSeq' param".to_string())?;

    let Some((child_id, child_parent)) = find_task_by_seq(state, task_seq)? else {
        return Ok(json!({
            "ok": false,
            "reason": format!("t{task_seq} is not one of this task's own pieces"),
        }));
    };
    if child_parent.as_deref() != Some(parent_task_id.as_str()) {
        return Ok(json!({
            "ok": false,
            "reason": format!("t{task_seq} is not one of this task's own pieces"),
        }));
    }

    let Some((dep_id, dep_parent)) = find_task_by_seq(state, depends_on_seq)? else {
        return Ok(json!({
            "ok": false,
            "reason": format!("t{depends_on_seq} is not one of this task's own pieces"),
        }));
    };
    if dep_parent.as_deref() != Some(parent_task_id.as_str()) {
        return Ok(json!({
            "ok": false,
            "reason": format!("t{depends_on_seq} is not one of this task's own pieces"),
        }));
    }

    add_dependency(&state.db, &child_id, &dep_id, DependencyRequirement::Completed)
        .map_err(err_str)?;
    admit(&state.db, &child_id, now_ms()).map_err(err_str)?;
    state.nudge_scheduler();
    Ok(json!({ "ok": true }))
}

fn rpc_agent_task_read(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let task_id = if let Some(tid) = opt_str(params, "task") {
        tid.to_string()
    } else if let Some((_, tid, _)) = open_run_for_session(state, session_id)? {
        tid
    } else {
        return Ok(json!({ "ok": false, "reason": "no open run for session" }));
    };
    let task = state
        .db
        .get_task(&task_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{task_id}' not found"))?;
    Ok(json!({ "ok": true, "task": task_to_json(state, &task) }))
}

fn rpc_agent_project_settings(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_, task_id, _)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({ "ok": false, "reason": "no open run for session" }));
    };
    let project_id = state
        .db
        .get_task(&task_id)
        .map_err(err_str)?
        .and_then(|t| t.project_id);
    let Some(pid) = project_id else {
        return Ok(json!({ "ok": true, "project": Value::Null }));
    };
    let project = state
        .db
        .get_project(&pid)
        .map_err(err_str)?
        .map(|p| project_to_json(&p))
        .unwrap_or(Value::Null);
    Ok(json!({ "ok": true, "project": project }))
}

fn rpc_agent_delegation_status(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_, task_id, _)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({ "ok": false, "reason": "no open run for session" }));
    };
    let dels = delegations_for(&state.db, &task_id).map_err(err_str)?;
    let mut statuses = Vec::with_capacity(dels.len());
    for d in dels {
        if let Ok(st) = delegation_status_for(&state.db, &d.id) {
            statuses.push(st);
        }
    }
    Ok(json!({ "ok": true, "delegations": statuses }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tokio::sync::{broadcast, watch};
    use warmstart_adapters::AdapterRegistry;
    use warmstart_cost::CostModelCatalog;
    use warmstart_db::{Db, NewProject, NewRun, NewWorker};
    use warmstart_runner::{AgentTokenStore, SessionRegistry};

    use crate::performance::TimingMetrics;

    struct TestState {
        dir: PathBuf,
        state: RpcState,
    }

    impl TestState {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("warmstart-agent-test-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            let db = Arc::new(Db::open(dir.join("warmstart.db")).expect("open db"));
            let cost_models = Arc::new(CostModelCatalog::new());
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
            state
                .db
                .insert_worker(&NewWorker {
                    id: "w-1".to_string(),
                    adapter_id: "claude-code".to_string(),
                    label: "Seat 1".to_string(),
                    isolation_root: dir.join("w-1").to_string_lossy().into_owned(),
                    created_at: now_ms(),
                })
                .expect("insert worker");
            Self { dir, state }
        }

        fn add_project(&self, id: &str, name: &str) {
            let root = self.dir.join(name);
            std::fs::create_dir_all(&root).expect("create proj dir");
            self.state
                .db
                .insert_project(&NewProject {
                    id: id.to_string(),
                    name: name.to_string(),
                    root: root.to_string_lossy().into_owned(),
                    vcs: "git".to_string(),
                    created_at: now_ms(),
                })
                .expect("insert project");
        }

        #[allow(clippy::too_many_arguments)]
        fn seed_parent_run(
            &self,
            session_id: &str,
            project_id: Option<&str>,
            kind: &str,
            lineage_depth: i64,
            mandate_json: &str,
            budget_json: &str,
            branch: Option<&str>,
        ) -> Task {
            let now = now_ms();
            let task = create_task(
                &self.state.db,
                TaskCreateInput {
                    title: format!("parent-{session_id}"),
                    project_id: project_id.map(ToOwned::to_owned),
                    kind: kind.to_string(),
                    lineage_depth,
                    mandate_json: mandate_json.to_string(),
                    budget_json: budget_json.to_string(),
                    branch: branch.map(ToOwned::to_owned),
                    ..Default::default()
                },
                now,
            )
            .expect("create parent task");
            self.state
                .db
                .insert_run(&NewRun {
                    id: format!("run-{session_id}"),
                    worker_id: "w-1".to_string(),
                    started_at: now,
                    task_id: Some(task.id.clone()),
                    project_id: project_id.map(ToOwned::to_owned),
                    session_id: Some(session_id.to_string()),
                    adapter_id: Some("claude-code".to_string()),
                    model: None,
                })
                .expect("insert run");
            task
        }

        fn pending_consult_count(&self, kind: Option<&str>, subject_id: &str) -> i64 {
            self.state
                .db
                .read(|conn| {
                    let count: i64 = match kind {
                        Some(k) => conn.query_row(
                            "select count(*) from consults where status = 'pending' and kind = ? and subject_id = ?",
                            (k, subject_id),
                            |r| r.get(0),
                        )?,
                        None => conn.query_row(
                            "select count(*) from consults where status = 'pending' and subject_id = ?",
                            (subject_id,),
                            |r| r.get(0),
                        )?,
                    };
                    Ok(count)
                })
                .expect("query consult count")
        }

        fn insert_pending_decompose(&self, id: &str, task_id: &str) {
            self.state
                .db
                .write(|tx| {
                    tx.execute(
                        "insert into consults (id, kind, subject_id, status, question, created_at)
                         values (?, 'decompose', ?, 'pending', 'Decompose?', ?)",
                        (id, task_id, now_ms()),
                    )?;
                    Ok(())
                })
                .expect("insert decompose consult");
        }
    }

    impl Drop for TestState {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn cross_project_auto_admits_even_with_commit_push_mandate() {
        let t = TestState::new();
        t.add_project("p1", "origin");
        t.add_project("p2", "target");
        t.seed_parent_run(
            "s-cross",
            Some("p1"),
            "work",
            0,
            r#"{"allowed":["commit","push"]}"#,
            "{}",
            None,
        );

        let res = rpc_agent_create_task(
            &t.state,
            Some(&json!({
                "sessionId": "s-cross",
                "title": "cross-repo task",
                "project": "target"
            })),
        )
        .expect("create cross task");
        assert_eq!(res["ok"], true);
        assert_eq!(res["status"], "ready");
        let child_id = res["id"].as_str().unwrap();
        assert_eq!(t.pending_consult_count(Some("gate"), child_id), 0);
        let has_auto_msg: i64 = t
            .state
            .db
            .read(|conn| {
                Ok(conn.query_row(
                    "select count(*) from task_messages where task_id = ? and text = 'Admitted automatically'",
                    (child_id,),
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(has_auto_msg, 1);
    }

    #[test]
    fn conversation_parent_auto_admits_same_project_commit_mandate() {
        let t = TestState::new();
        t.add_project("p1", "app");
        t.seed_parent_run(
            "s-conv",
            Some("p1"),
            "conversation",
            0,
            r#"{"allowed":["commit"]}"#,
            "{}",
            None,
        );

        let res = rpc_agent_create_task(
            &t.state,
            Some(&json!({
                "sessionId": "s-conv",
                "title": "follow up from chat"
            })),
        )
        .expect("create conversation task");
        assert_eq!(res["ok"], true);
        assert_eq!(res["status"], "ready");
        let child_id = res["id"].as_str().unwrap();
        assert_eq!(t.pending_consult_count(Some("gate"), child_id), 0);
    }

    #[test]
    fn same_project_commit_mandate_and_budget_overrun_gate_to_controller() {
        let t = TestState::new();
        t.add_project("p1", "app");
        t.seed_parent_run(
            "s-commit",
            Some("p1"),
            "work",
            0,
            r#"{"allowed":["commit"]}"#,
            "{}",
            None,
        );

        let gated = rpc_agent_create_task(
            &t.state,
            Some(&json!({ "sessionId": "s-commit", "title": "writes repo" })),
        )
        .expect("create gated task");
        assert_eq!(gated["ok"], true);
        assert_eq!(gated["status"], "paused_user");
        assert_eq!(
            t.pending_consult_count(Some("gate"), gated["id"].as_str().unwrap()),
            1
        );

        t.seed_parent_run(
            "s-budget",
            Some("p1"),
            "work",
            0,
            "{}",
            r#"{"grantedTokens":1000,"spentTokens":900}"#,
            None,
        );
        let over = rpc_agent_create_task(
            &t.state,
            Some(&json!({ "sessionId": "s-budget", "title": "over budget" })),
        )
        .expect("create over-budget task");
        assert_eq!(over["ok"], true);
        assert_eq!(over["status"], "paused_user");
        assert_eq!(
            t.pending_consult_count(Some("gate"), over["id"].as_str().unwrap()),
            1
        );
    }

    #[test]
    fn deep_lineage_holds_for_human_with_no_consult() {
        let t = TestState::new();
        t.add_project("p1", "app");
        t.seed_parent_run("s-deep", Some("p1"), "work", 2, "{}", "{}", None);

        let res = rpc_agent_create_task(
            &t.state,
            Some(&json!({ "sessionId": "s-deep", "title": "too deep" })),
        )
        .expect("create deep task");
        assert_eq!(res["ok"], true);
        assert_eq!(res["status"], "awaiting_human");
        let child_id = res["id"].as_str().unwrap();
        assert_eq!(t.pending_consult_count(None, child_id), 0);
        let child = t.state.db.get_task(child_id).unwrap().unwrap();
        assert_eq!(child.assignee.as_deref(), Some("human"));
    }

    #[test]
    fn split_await_human_and_complete_settle_pending_decompose_consults() {
        let t = TestState::new();
        t.add_project("p1", "app");

        let split_parent = t.seed_parent_run(
            "s-split",
            Some("p1"),
            "plan",
            0,
            "{}",
            "{}",
            Some("warmstart/t1-plan"),
        );
        t.insert_pending_decompose("c-split", &split_parent.id);
        assert_eq!(t.pending_consult_count(Some("decompose"), &split_parent.id), 1);
        let split_res = rpc_agent_split_sync(
            &t.state,
            Some(&json!({
                "sessionId": "s-split",
                "autoApprove": true,
                "pieces": [{ "title": "one" }, { "title": "two" }]
            })),
        )
        .expect("split task");
        assert_eq!(split_res["ok"], true);
        assert_eq!(t.pending_consult_count(Some("decompose"), &split_parent.id), 0);

        let await_parent = t.seed_parent_run("s-await", Some("p1"), "plan", 0, "{}", "{}", None);
        t.insert_pending_decompose("c-await", &await_parent.id);
        let await_res = rpc_agent_await_human(
            &t.state,
            Some(&json!({ "sessionId": "s-await", "reason": "need input" })),
        )
        .expect("await human");
        assert_eq!(await_res["ok"], true);
        assert_eq!(t.pending_consult_count(Some("decompose"), &await_parent.id), 0);

        let done_parent = t.seed_parent_run("s-done", Some("p1"), "plan", 0, "{}", "{}", None);
        t.insert_pending_decompose("c-done", &done_parent.id);
        let done_res = rpc_agent_complete(
            &t.state,
            Some(&json!({ "sessionId": "s-done", "summary": "all done" })),
        )
        .expect("complete task");
        assert_eq!(done_res["ok"], true);
        assert_eq!(t.pending_consult_count(Some("decompose"), &done_parent.id), 0);
    }
}
