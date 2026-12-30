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
    add_dependency, admit, append_task_message, attach_dependency, complete_by_signal,
    complete_run_for_await_human, complete_run_for_landing, create_task, detach_dependency,
    resume_task, set_status, DependencyRequirement, StatusExtra, TaskCreateInput,
};
use warmstart_workflow::parse_status;
use warmstart_workflow::questions::{create_question, NewQuestionInput};
use warmstart_workflow::split::{
    apply_watched_split, arm_worker_watch, delegation_refusal, delegation_status_for,
    delegations_for, ensure_delegation_token, validate_split, verify_delegation_token, Mandate,
    SplitPiece, SplitPlan, WorkerWatch,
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

pub(crate) fn narrow_mandate_json(parent_mandate_json: &str) -> String {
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
            let question = crate::runtime::controller::gate_question(state, &child, &why);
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
        "agent.turnComplete" => rpc_agent_end_turn(state, params, true),
        "agent.waitWorkers" => rpc_agent_wait_workers(state, params),
        "agent.createTask" => rpc_agent_create_task(state, params),
        "agent.split" => rpc_agent_split_sync(state, params),
        "agent.depend" => rpc_agent_depend(state, params),
        "agent.handoff" => rpc_agent_handoff(state, params),
        "agent.projectList" => rpc_agent_project_list(state, params),
        "agent.taskRead" => rpc_agent_task_read(state, params),
        "agent.taskList" => rpc_agent_task_list(state, params),
        "agent.taskResume" => rpc_agent_task_resume(state, params),
        "agent.taskModify" => rpc_agent_task_modify(state, params),
        "agent.projectSettings" => rpc_agent_project_settings(state, params),
        "agent.delegationStatus" => rpc_agent_delegation_status(state, params),
        other => Err(format!("unknown agent method '{other}'")),
    }
}

/// Look up the open run `(run_id, task_id, worker_id)` belonging to `session_id`.
pub(crate) fn open_run_for_session(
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

    if task.status == "waiting_workers"
        || (task.kind == "conversation" && task.finish_policy == "inherit")
    {
        let end = json!({ "sessionId": session_id, "reason": summary });
        return rpc_agent_end_turn(state, Some(&end), true);
    }

    let now = now_ms();
    let queued_followups: i64 = state
        .db
        .read(|conn| {
            let count: i64 = conn.query_row(
                "select count(*) from task_messages
                  where task_id = ? and queued = 1 and delivered_at is null",
                (&task_id,),
                |r| r.get(0),
            )?;
            Ok(count)
        })
        .unwrap_or(0);
    let promoted = crate::runtime::turn_handler::maybe_promote_pre_tool_report(
        state,
        &task_id,
        &run_id,
        summary,
        now,
    );
    if queued_followups > 0 {
        if let Ok(mid) = append_task_message(
            &state.db,
            &task_id,
            "agent",
            summary,
            Some(&run_id),
            None,
            None,
            now,
        ) {
            super::tasks::anchor_thread_message(state, &task_id, mid);
        }
        crate::runtime::turn_handler::close_run_row_with_note_stripped(
            state,
            &run_id,
            "completed",
            Some(summary),
            promoted,
            now,
        );
        let mut updated = set_status(
            &state.db,
            &task_id,
            TaskStatus::Ready,
            StatusExtra {
                assignee: Some(None),
                hold_reason: Some(None),
                ..Default::default()
            },
            now,
        )
        .map_err(err_str)?;
        let _ = admit(&state.db, &task_id, now);
        updated = state.db.get_task(&task_id).map_err(err_str)?.unwrap_or(updated);
        let out = task_to_json(state, &updated);
        state.broadcast(&json!({ "type": "task.changed", "task": out }));
        state.sessions.close_session(session_id);
        if updated.status == "ready" {
            state.nudge_scheduler();
        }
        return Ok(json!({
            "ok": true,
            "taskId": updated.id,
            "status": updated.status,
            "requeued": true,
        }));
    }

    let awaits_human = crate::runtime::auto_land::task_awaits_human_on_complete(state, &task);
    if awaits_human {
        let hold_reason = crate::runtime::auto_land::await_human_hold_reason(&task);
        let updated = complete_run_for_await_human(
            &state.db,
            &task_id,
            Some(&run_id),
            summary,
            &hold_reason,
            now,
        )
        .map_err(err_str)?;
        if let Some(aj) = crate::runtime::turn_handler::snapshot_run_activity_json(state, &run_id, promoted) {
            let _ = state.db.set_run_activity_json(&run_id, &aj, true);
        }
        super::workflow::void_open_questions_for_task(
            state,
            &task_id,
            "task awaiting human review",
            now,
        );
        settle_overtaken_consults(
            state,
            &task_id,
            &["decompose", "route", "smart_route", "gate"],
            "the task is awaiting_human",
            now,
        );
        let out = task_to_json(state, &updated);
        state.broadcast(&json!({ "type": "task.changed", "task": out }));
        return Ok(json!({
            "ok": true,
            "taskId": updated.id,
            "status": updated.status,
        }));
    }

    let needs_auto_land = crate::runtime::auto_land::task_needs_auto_land(state, &task);
    let updated = if needs_auto_land {
        complete_run_for_landing(&state.db, &task_id, Some(&run_id), summary, now)
            .map_err(err_str)?
    } else {
        complete_by_signal(&state.db, &task_id, Some(&run_id), summary, now).map_err(err_str)?
    };
    if let Some(aj) = crate::runtime::turn_handler::snapshot_run_activity_json(state, &run_id, promoted) {
        let _ = state.db.set_run_activity_json(&run_id, &aj, true);
    }
    super::workflow::void_open_questions_for_task(state, &task_id, "task completed", now);
    settle_overtaken_consults(
        state,
        &task_id,
        &["decompose", "route", "smart_route", "gate", "title", "triage"],
        "the task is completed",
        now,
    );
    let out = task_to_json(state, &updated);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    if needs_auto_land {
        crate::runtime::auto_land::spawn_land_completed_task(
            state,
            &state.runtime_tracker,
            &state.check_cache,
            updated.id.clone(),
            crate::scheduler_loop::DEFAULT_CHECK_TIMEOUT_MS,
            now_ms(),
        );
    } else {
        crate::runtime::delegation::on_task_settled(state, &updated.id, now);
    }
    state.nudge_scheduler();
    Ok(json!({
        "ok": true,
        "taskId": updated.id,
        "status": updated.status,
    }))
}

fn rpc_agent_await_human(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    rpc_agent_end_turn(state, params, false)
}

fn rpc_agent_end_turn(
    state: &RpcState,
    params: Option<&Value>,
    peaceful: bool,
) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let reason = opt_str(params, "reason")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if peaceful {
            "Turn complete"
        } else {
            "Waiting for operator input"
        });
    let handoff_state = opt_str(params, "state")
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some((run_id, task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({
            "ok": false,
            "reply": "This session has no open run.",
        }));
    };
    if peaceful
        && !warmstart_workflow::questions::open_questions(&state.db, Some(&task_id))
            .map_err(err_str)?
            .is_empty()
    {
        return Ok(
            json!({ "ok": false, "reply": "This task is waiting for an answer to an open question." }),
        );
    }

    let now = now_ms();
    let promoted = crate::runtime::turn_handler::maybe_promote_pre_tool_report(
        state,
        &task_id,
        &run_id,
        reason,
        now,
    );
    let act_json = crate::runtime::turn_handler::snapshot_run_activity_json(state, &run_id, promoted);
    state
        .db
        .write(|tx| {
            tx.execute(
                "update runs set ended_at = coalesce(ended_at, ?), outcome = ?, note = ?, activity_json = coalesce(?, activity_json) where id = ?",
                (now, if peaceful { "ended" } else { "blocked" }, reason, act_json.as_deref(), &run_id),
            )?;
            if let Some(handoff) = handoff_state {
                tx.execute(
                    "update tasks set handoff_note = ?, updated_at = ? where id = ?",
                    (handoff, now, &task_id),
                )?;
            }
            Ok(())
        })
        .map_err(err_str)?;

    if let Ok(mid) = append_task_message(
        &state.db,
        &task_id,
        "agent",
        reason,
        Some(&run_id),
        Some(if peaceful {
            "turn_complete"
        } else {
            "await_human"
        }),
        None,
        now,
    ) {
        super::tasks::anchor_thread_message(state, &task_id, mid);
    }

    let target = if peaceful {
        crate::runtime::turn_handler::peaceful_rest_status(state, &task_id)
    } else {
        TaskStatus::AwaitingHuman
    };
    let updated = set_status(
        &state.db,
        &task_id,
        target,
        StatusExtra {
            assignee: peaceful.then_some(None),
            hold_reason: Some((!peaceful).then(|| reason.to_string())),
            ..Default::default()
        },
        now,
    )
    .map_err(err_str)?;
    settle_overtaken_consults(
        state,
        &task_id,
        &["decompose", "route", "smart_route", "gate"],
        if peaceful {
            "the turn ended"
        } else {
            "the task is awaiting_human"
        },
        now,
    );

    let out = task_to_json(state, &updated);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    Ok(json!({
        "ok": true,
        "taskId": updated.id,
        "status": updated.status,
        "reply": if peaceful {
            "Turn ended. Write any final reply and stop here."
        } else {
            "Handed back to the operator. If you have not yet presented your full findings or questions in your message, write them in your closing reply now and stop; otherwise stop here and do no more work."
        },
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

pub(crate) fn resolve_target_project(state: &RpcState, query: &str) -> Result<Option<String>, String> {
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

    let kind = opt_str(params, "kind").unwrap_or("work").to_string();
    if !matches!(kind.as_str(), "work" | "conversation") {
        return Ok(json!({
            "ok": false,
            "reason": format!("kind must be one of work, conversation (got \"{kind}\")"),
        }));
    }

    let aggregate = opt_bool(params, "aggregate").unwrap_or(false);
    if aggregate && kind == "conversation" {
        return Ok(json!({
            "ok": false,
            "reason": "cannot use aggregate with kind \"conversation\"",
        }));
    }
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
            kind,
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

    let initial_text = opt_str(params, "prompt")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&child.title);
    let msg_id = append_task_message(&state.db, &child.id, "human", initial_text, None, None, None, now)
        .map_err(err_str)?;
    super::tasks::anchor_thread_message(state, &child.id, msg_id);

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
        "kind": fresh.kind,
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

fn parse_model_class(raw: Option<&str>) -> Option<warmstart_protocol::ModelClass> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "high" | "tier:high" => Some(warmstart_protocol::ModelClass::High),
        "med" | "medium" | "tier:med" | "tier:medium" => Some(warmstart_protocol::ModelClass::Med),
        "low" | "tier:low" => Some(warmstart_protocol::ModelClass::Low),
        _ => None,
    }
}

fn parse_split_plan(params: Option<&Value>, parent: &Task) -> Result<SplitPlan, String> {
    let raw_pieces = params
        .and_then(|p| p.get("pieces"))
        .and_then(Value::as_array)
        .ok_or_else(|| "missing array 'pieces' param".to_string())?;

    let mut pieces = Vec::with_capacity(raw_pieces.len());
    for item in raw_pieces {
        // Support both wire shapes:
        // - warmstart-agent/warmstart-mcp: { title: <instruction>, summary?, modelTags?, modelClass?, dependsOn }
        // - direct callers: { instruction, title?, summary?, tags?, class?, dependsOn }
        let (instruction, summary) = if let Some(instr) = item
            .get("instruction")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            let sum = item
                .get("summary")
                .and_then(Value::as_str)
                .or_else(|| item.get("title").and_then(Value::as_str))
                .map(ToOwned::to_owned);
            (instr.to_string(), sum)
        } else {
            let instr = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let sum = item
                .get("summary")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            (instr, sum)
        };
        let model_tags: Vec<String> = item
            .get("modelTags")
            .or_else(|| item.get("tags"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let class = item
            .get("modelClass")
            .or_else(|| item.get("class"))
            .and_then(Value::as_str)
            .and_then(|s| parse_model_class(Some(s)));
        let depends_on = item
            .get("dependsOn")
            .or_else(|| item.get("depends_on"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_u64().map(|n| n as usize))
                    .collect()
            })
            .unwrap_or_default();
        pieces.push(SplitPiece {
            title: None,
            summary,
            instruction,
            depends_on,
            worker: item.get("worker").and_then(Value::as_str).map(ToOwned::to_owned),
            adapter: item.get("adapter").and_then(Value::as_str).map(ToOwned::to_owned),
            model: item.get("model").and_then(Value::as_str).map(ToOwned::to_owned),
            effort: item.get("effort").and_then(Value::as_str).map(ToOwned::to_owned),
            class,
            model_tags,
            priority: item.get("priority").and_then(Value::as_str).map(ToOwned::to_owned),
        });
    }

    let default_delegation = !matches!(parent.kind.as_str(), "plan" | "debate");
    let delegation = opt_bool(params, "delegation").unwrap_or(default_delegation);
    let delegation_token = opt_str(params, "token")
        .or_else(|| opt_str(params, "delegationToken"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    Ok(SplitPlan {
        pieces,
        delegation,
        delegation_token,
        requested: opt_bool(params, "requested").unwrap_or(false),
    })
}

fn parse_worker_watch(
    params: Option<&Value>,
    existing: Option<crate::runtime::subtask_brief::SubtaskBriefAlarmState>,
) -> Result<WorkerWatch, String> {
    let progressive = match opt_str(params, "watchMode") {
        Some("progressive") => true,
        Some("batch") => false,
        Some(_) => return Err("watch_mode must be progressive or batch".to_string()),
        None => existing.as_ref().is_some_and(|alarm| alarm.early_on_settle),
    };
    let interval_minutes = match params.and_then(|p| p.get("intervalMinutes")) {
        Some(value) => value
            .as_i64()
            .ok_or("interval_minutes must be an integer")?,
        None => existing.as_ref().map_or(0, |alarm| alarm.interval_minutes),
    };
    if interval_minutes != 0 && !(5..=1440).contains(&interval_minutes) {
        return Err("interval_minutes must be 0 or between 5 and 1440".to_string());
    }
    Ok(WorkerWatch {
        progressive,
        interval_minutes,
    })
}

fn broadcast_worker_wait(state: &RpcState, task_id: &str) -> Result<(), String> {
    let task = state
        .db
        .get_task(task_id)
        .map_err(err_str)?
        .ok_or("task not found")?;
    state.broadcast(&json!({ "type": "task.changed", "task": task_to_json(state, &task) }));
    Ok(())
}

fn rpc_agent_wait_workers(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_, task_id, _)) = open_run_for_session(state, session_id)? else {
        return Err("This session has no open run.".to_string());
    };
    let existing = crate::runtime::subtask_brief::get_subtask_brief_alarm(&state.db, &task_id)?;
    let watch = parse_worker_watch(params, existing)?;
    let now = now_ms();
    let armed = state
        .db
        .write(|tx| {
            let open: bool = tx.query_row(
                "select exists(select 1 from tasks where parent_task_id = ? and deleted_at is null
             and status not in ('completed', 'failed', 'cancelled'))",
                (&task_id,),
                |row| row.get(0),
            )?;
            if open {
                arm_worker_watch(tx, &task_id, watch, now)?;
            }
            Ok(open)
        })
        .map_err(err_str)?;
    if !armed {
        return Ok(
            json!({ "ok": false, "reply": "There are no unsettled subtasks. Use task_read or subtask_brief to review them." }),
        );
    }
    broadcast_worker_wait(state, &task_id)?;
    Ok(json!({
        "ok": true, "taskId": task_id, "status": "waiting_workers",
        "reply": "Watching subtasks. End your turn and continue when an update arrives.",
    }))
}

fn format_split_reply(
    applied: &warmstart_workflow::split::AppliedSplit,
    delegation: bool,
) -> String {
    let listed = applied
        .child_seqs
        .iter()
        .map(|s| format!("t{s}"))
        .collect::<Vec<_>>()
        .join(", ");
    if delegation {
        let one = applied.child_seqs.len() == 1;
        let wait_clause = "This task is now waiting for workers. End your turn and continue when a watch update arrives.";
        format!(
            "Delegated as {listed}. Each piece runs with `commit-and-verify` on its own branch cut from yours — nothing is merged or pushed automatically. Do not redo the delegated work yourself. {wait_clause}{}",
            if one { "" } else { " Review and merge each branch you want when they settle." }
        )
    } else {
        format!(
            "Split into {listed}. This task is now waiting for workers. End your turn and continue when a watch update arrives."
        )
    }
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
    let plan = parse_split_plan(params, &task)?;
    if plan.delegation {
        if let Some(tok) = plan.delegation_token.as_deref() {
            if !verify_delegation_token(&state.db, &task_id, tok).unwrap_or(false) {
                return Ok(Err(json!({
                    "ok": false,
                    "reply": "That split was not filed: invalid or expired delegation token. Call `delegation_status` first to obtain the current token.",
                })));
            }
        }
    }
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
    let watch = parse_worker_watch(params, None)?;
    let ValidatedAgentSplit {
        session_id,
        task_id,
        plan,
        ..
    } = match validate_split_for_session(state, params)? {
        Ok(ok) => ok,
        Err(refusal) => return Ok(refusal),
    };

    let token_ok = plan
        .delegation_token
        .as_deref()
        .is_some_and(|tok| verify_delegation_token(&state.db, &task_id, tok).unwrap_or(false));
    let cmd_delegate = plan.delegation
        && crate::runtime::delegation::pending_delegate_request(state, &task_id);
    let auto = opt_bool(params, "autoApprove").unwrap_or(false) || token_ok || cmd_delegate;
    if !auto {
        return Ok(json!({
            "ok": false,
            "reply": "Split approval requires async question handling.",
        }));
    }

    let mut plan = plan;
    if cmd_delegate || token_ok {
        plan.requested = true;
    }
    let now = now_ms();
    let applied = apply_watched_split(&state.db, &task_id, &plan, watch, now).map_err(err_str)?;
    broadcast_worker_wait(state, &task_id)?;
    settle_overtaken_consults(
        state,
        &task_id,
        &["decompose", "route", "smart_route"],
        "the plan task was split",
        now,
    );
    let reply = format_split_reply(&applied, plan.delegation);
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
        "status": "waiting_workers",
        "reply": reply,
    }))
}

pub(crate) async fn rpc_agent_split_async(
    state: &RpcState,
    params: Option<&Value>,
) -> Result<Value, String> {
    let watch = parse_worker_watch(params, None)?;
    let ValidatedAgentSplit {
        session_id,
        task_id,
        plan,
        validated,
    } = match validate_split_for_session(state, params)? {
        Ok(ok) => ok,
        Err(refusal) => return Ok(refusal),
    };

    let token_ok = plan
        .delegation_token
        .as_deref()
        .is_some_and(|tok| verify_delegation_token(&state.db, &task_id, tok).unwrap_or(false));
    let cmd_delegate = plan.delegation
        && crate::runtime::delegation::pending_delegate_request(state, &task_id);
    let auto = opt_bool(params, "autoApprove").unwrap_or(false) || token_ok || cmd_delegate;
    let mut plan = plan;
    if cmd_delegate || token_ok {
        plan.requested = true;
    }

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
    let applied = apply_watched_split(&state.db, &task_id, &plan, watch, now).map_err(err_str)?;
    broadcast_worker_wait(state, &task_id)?;
    settle_overtaken_consults(
        state,
        &task_id,
        &["decompose", "route", "smart_route"],
        "the plan task was split",
        now,
    );
    let reply = format_split_reply(&applied, plan.delegation);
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
        "status": "waiting_workers",
        "reply": reply,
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

fn resolve_task_ref(state: &RpcState, raw_ref: &str) -> Result<Option<Task>, String> {
    let trimmed = raw_ref.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let stripped = trimmed
        .strip_prefix('t')
        .or_else(|| trimmed.strip_prefix('T'))
        .unwrap_or(trimmed);
    if !stripped.is_empty() && stripped.bytes().all(|b| b.is_ascii_digit()) {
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
                return state.db.get_task(&id).map_err(err_str);
            }
        }
    }
    state.db.get_task(trimmed).map_err(err_str)
}

fn mandate_project_ids(task: &Task) -> Option<Vec<String>> {
    let val: Value = serde_json::from_str(&task.mandate_json).ok()?;
    let arr = val.get("projectIds")?.as_array()?;
    Some(
        arr.iter()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect(),
    )
}

pub(crate) fn project_allowed_by_mandate(
    state: &RpcState,
    own: &Task,
    project_id: Option<&str>,
) -> Option<String> {
    let allowed = mandate_project_ids(own)?;
    if project_id == own.project_id.as_deref() {
        return None;
    }
    match project_id {
        Some(pid) if allowed.iter().any(|id| id == pid) => None,
        Some(pid) => {
            let name = project_label(state, Some(pid), pid);
            Some(format!(
                "project \"{name}\" is outside this task's mandate.projectIds"
            ))
        }
        None => Some("project \"no project\" is outside this task's mandate.projectIds".to_string()),
    }
}

fn resolve_accessible_task(
    state: &RpcState,
    own: &Task,
    raw_ref: &str,
    allow_archived_project: bool,
) -> Result<Result<(Task, Option<warmstart_db::Project>), String>, String> {
    let trimmed = raw_ref.trim();
    if trimmed.is_empty() {
        return Ok(Err("task reference cannot be empty".to_string()));
    }
    let Some(task) = resolve_task_ref(state, trimmed)? else {
        return Ok(Err(format!("no task is recorded as '{trimmed}'")));
    };
    if task.deleted_at.is_some() {
        return Ok(Err(format!("t{} is deleted", task.seq)));
    }
    if let Some(reason) = project_allowed_by_mandate(state, own, task.project_id.as_deref()) {
        return Ok(Err(format!("t{}: {reason}", task.seq)));
    }
    let project = match task.project_id.as_deref() {
        Some(pid) => {
            let p = state.db.get_project(pid).map_err(err_str)?;
            match p {
                Some(proj) if proj.deleted_at.is_none() => {
                    if !allow_archived_project && proj.archived_at.is_some() {
                        return Ok(Err(format!(
                            "t{} belongs to archived project \"{}\"",
                            task.seq, proj.name
                        )));
                    }
                    Some(proj)
                }
                _ => {
                    return Ok(Err(format!(
                        "t{}'s project is missing or deleted",
                        task.seq
                    )));
                }
            }
        }
        None => None,
    };
    Ok(Ok((task, project)))
}

fn resolve_worker_ref(
    state: &RpcState,
    raw: Option<&str>,
) -> Result<Result<Option<String>, String>, String> {
    let Some(s) = raw else {
        return Ok(Ok(None));
    };
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return Ok(Ok(None));
    }
    let workers = state
        .db
        .read(|conn| {
            let mut stmt = conn
                .prepare("select id, label from workers where retired_at is null order by label asc")?;
            let mut out = Vec::new();
            let mut iter = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for item in &mut iter {
                out.push(item?);
            }
            Ok(out)
        })
        .map_err(err_str)?;

    if let Some((id, _)) = workers.iter().find(|(id, _)| id == trimmed) {
        return Ok(Ok(Some(id.clone())));
    }
    if let Some((id, _)) = workers.iter().find(|(_, label)| label == trimmed) {
        return Ok(Ok(Some(id.clone())));
    }
    let matches: Vec<&(String, String)> = workers
        .iter()
        .filter(|(_, label)| label.eq_ignore_ascii_case(trimmed))
        .collect();
    if matches.len() == 1 {
        return Ok(Ok(Some(matches[0].0.clone())));
    }
    let avail = if workers.is_empty() {
        String::new()
    } else {
        let names: Vec<&str> = workers.iter().map(|(_, l)| l.as_str()).collect();
        format!(" Active workers: {}.", names.join(", "))
    };
    if matches.len() > 1 {
        let list: Vec<String> = matches.iter().map(|(id, l)| format!("{l} [{id}]")).collect();
        return Ok(Err(format!(
            "worker \"{trimmed}\" matches multiple workers ({}); pass an id.{avail}",
            list.join(", ")
        )));
    }
    Ok(Err(format!("no active worker matches \"{trimmed}\".{avail}")))
}

fn task_deps_of(state: &RpcState, task_id: &str) -> Vec<String> {
    state
        .db
        .read(|conn| {
            let mut stmt =
                conn.prepare("select depends_on from task_deps where task_id = ? order by depends_on asc")?;
            let mut rows = stmt.query((task_id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .unwrap_or_default()
}

fn unmet_dep_suffix(state: &RpcState, task_id: &str) -> String {
    let deps = task_deps_of(state, task_id);
    if deps.is_empty() {
        return String::new();
    }
    let mut waiting = Vec::new();
    for dep_id in deps {
        if let Ok(Some(dep)) = state.db.get_task(&dep_id) {
            if dep.deleted_at.is_none() && dep.status != "completed" {
                waiting.push(format!("t{} ({})", dep.seq, dep.status));
            }
        }
    }
    if waiting.is_empty() {
        String::new()
    } else {
        format!(" (waiting on {})", waiting.join(", "))
    }
}

fn agent_task_summary(task: &Task, project_name: Option<&str>) -> Value {
    json!({
        "id": task.id,
        "seq": task.seq,
        "title": task.title,
        "status": task.status,
        "projectId": task.project_id,
        "projectName": project_name,
        "branch": task.branch,
        "holdReason": task.hold_reason,
    })
}

fn rpc_agent_task_read(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_, own_id, _)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({ "ok": false, "reason": "no open run for session" }));
    };
    let own = state
        .db
        .get_task(&own_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{own_id}' not found"))?;
    let target = if let Some(raw_ref) = opt_str(params, "task").map(str::trim).filter(|s| !s.is_empty()) {
        match resolve_accessible_task(state, &own, raw_ref, true)? {
            Ok((t, _)) => t,
            Err(reason) => return Err(reason),
        }
    } else {
        own
    };
    let messages = super::tasks::load_task_messages_json(state, &target.id)?;
    let runs = super::tasks::load_task_runs_json(state, &target.id)?;
    Ok(json!({
        "ok": true,
        "task": task_to_json(state, &target),
        "messages": messages,
        "runs": runs,
    }))
}

const VALID_AGENT_TASK_STATUSES: &[&str] = &[
    "ready",
    "blocked",
    "scheduled",
    "assigned",
    "running",
    "awaiting_human",
    "waiting_workers",
    "idle",
    "paused_quota",
    "paused_user",
    "landing_queued",
    "cancelling",
    "cancelled",
    "completed",
    "failed",
];

fn rpc_agent_task_list(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_, own_id, _)) = open_run_for_session(state, session_id)? else {
        let reason = "this session is not working on a task";
        return Ok(json!({
            "ok": false,
            "tasks": [],
            "total": 0,
            "reason": reason,
            "reply": format!("Cannot list tasks: {reason}"),
        }));
    };
    let own = state
        .db
        .get_task(&own_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{own_id}' not found"))?;

    let raw_proj = opt_str(params, "project").map(str::trim).filter(|s| !s.is_empty());
    let mut all_tasks: Vec<Task> = if let Some(q) = raw_proj.filter(|s| !s.eq_ignore_ascii_case("all")) {
        let Some(pid) = resolve_target_project(state, q)? else {
            let reason = format!("no active project matches \"{q}\"");
            return Ok(json!({
                "ok": false,
                "tasks": [],
                "total": 0,
                "reason": reason,
                "reply": format!("Cannot list tasks: {reason}"),
            }));
        };
        if let Some(reason) = project_allowed_by_mandate(state, &own, Some(&pid)) {
            return Ok(json!({
                "ok": false,
                "tasks": [],
                "total": 0,
                "reason": reason,
                "reply": format!("Cannot list tasks: {reason}"),
            }));
        }
        state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select * from tasks where deleted_at is null and project_id = ? order by updated_at desc, seq desc",
                )?;
                let mut out = Vec::new();
                let mut iter = stmt.query_map([pid], Task::from_row)?;
                for item in &mut iter {
                    out.push(item?);
                }
                Ok(out)
            })
            .map_err(err_str)?
    } else if raw_proj.is_some_and(|s| s.eq_ignore_ascii_case("all")) || own.project_id.is_none() {
        let list = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select * from tasks where deleted_at is null order by updated_at desc, seq desc",
                )?;
                let mut out = Vec::new();
                let mut iter = stmt.query_map([], Task::from_row)?;
                for item in &mut iter {
                    out.push(item?);
                }
                Ok(out)
            })
            .map_err(err_str)?;
        list.into_iter()
            .filter(|t| project_allowed_by_mandate(state, &own, t.project_id.as_deref()).is_none())
            .collect()
    } else {
        let pid = own.project_id.clone().unwrap_or_default();
        state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select * from tasks where deleted_at is null and project_id = ? order by updated_at desc, seq desc",
                )?;
                let mut out = Vec::new();
                let mut iter = stmt.query_map([pid], Task::from_row)?;
                for item in &mut iter {
                    out.push(item?);
                }
                Ok(out)
            })
            .map_err(err_str)?
    };

    let wanted_statuses: Vec<String> = match params.and_then(|p| p.get("status")) {
        Some(Value::String(s)) => s
            .split(',')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    if !wanted_statuses.is_empty() {
        let invalid: Vec<&str> = wanted_statuses
            .iter()
            .map(String::as_str)
            .filter(|s| !VALID_AGENT_TASK_STATUSES.contains(s))
            .collect();
        if !invalid.is_empty() {
            let reason = format!(
                "invalid status filter: {} (valid: {})",
                invalid.join(", "),
                VALID_AGENT_TASK_STATUSES.join(", ")
            );
            return Ok(json!({
                "ok": false,
                "tasks": [],
                "total": 0,
                "reason": reason,
                "reply": format!("Cannot list tasks: {reason}"),
            }));
        }
        all_tasks.retain(|t| wanted_statuses.iter().any(|s| s == &t.status));
    }

    let total = all_tasks.len();
    let limit = opt_i64(params, "limit").unwrap_or(50).clamp(1, 200) as usize;
    let proj_names: std::collections::HashMap<String, String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select id, name from projects")?;
            let mut map = std::collections::HashMap::new();
            let mut iter = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for item in &mut iter {
                let (id, name) = item?;
                map.insert(id, name);
            }
            Ok(map)
        })
        .unwrap_or_default();

    let mut tasks_out = Vec::with_capacity(all_tasks.len().min(limit));
    let mut lines = Vec::with_capacity(all_tasks.len().min(limit));
    for t in all_tasks.into_iter().take(limit) {
        let pname = t.project_id.as_deref().and_then(|id| proj_names.get(id)).map(String::as_str);
        let deps = task_deps_of(state, &t.id);
        let where_part = pname.map(|n| format!(" [{n}]")).unwrap_or_default();
        let hold_part = t.hold_reason.as_deref().map(|h| format!(" — {h}")).unwrap_or_default();
        let deps_part = if deps.is_empty() {
            String::new()
        } else {
            format!(" (deps: {})", deps.len())
        };
        let title_preview: String = t.title.chars().take(120).collect();
        lines.push(format!(
            "t{} · {} · {}{where_part}{deps_part}: {title_preview}{hold_part}",
            t.seq, t.status, t.priority
        ));
        tasks_out.push(json!({
            "id": t.id,
            "seq": t.seq,
            "title": t.title,
            "status": t.status,
            "priority": t.priority,
            "kind": t.kind,
            "projectId": t.project_id,
            "projectName": pname,
            "branch": t.branch,
            "holdReason": t.hold_reason,
            "notBefore": t.not_before,
            "updatedAt": t.updated_at,
            "dependsOn": deps,
        }));
    }

    let reply = if tasks_out.is_empty() {
        "No matching tasks found.".to_string()
    } else if total > tasks_out.len() {
        format!("{total} task(s) (showing {}):\n{}", tasks_out.len(), lines.join("\n"))
    } else {
        format!("{total} task(s):\n{}", lines.join("\n"))
    };
    Ok(json!({
        "ok": true,
        "tasks": tasks_out,
        "total": total,
        "reply": reply,
    }))
}

fn apply_agent_routing_params(
    state: &RpcState,
    target_id: &str,
    params: Option<&Value>,
    resolved_worker_id: Option<Option<String>>,
) -> Result<(), String> {
    let has_model = params.is_some_and(|p| p.get("model").is_some());
    let has_effort = params.is_some_and(|p| p.get("effort").is_some());
    let has_tags = params.is_some_and(|p| p.get("tags").is_some());
    if let Some(worker_id) = resolved_worker_id {
        let mut wp = serde_json::Map::new();
        wp.insert("id".to_string(), json!(target_id));
        wp.insert(
            "workerId".to_string(),
            worker_id.map(Value::String).unwrap_or(Value::Null),
        );
        if let Some(p) = params {
            if let Some(m) = p.get("model") {
                wp.insert("model".to_string(), m.clone());
            }
            if let Some(e) = p.get("effort") {
                wp.insert("effort".to_string(), e.clone());
            }
            if let Some(t) = p.get("tags") {
                wp.insert("modelTags".to_string(), t.clone());
            }
        }
        let _ = super::tasks_ext::rpc_task_set_worker(state, Some(&Value::Object(wp)))?;
    } else if has_model || has_effort || has_tags {
        let mut mp = serde_json::Map::new();
        mp.insert("id".to_string(), json!(target_id));
        if let Some(p) = params {
            if let Some(m) = p.get("model") {
                mp.insert("model".to_string(), m.clone());
            }
            if let Some(e) = p.get("effort") {
                mp.insert("effort".to_string(), e.clone());
            }
            if let Some(t) = p.get("tags") {
                mp.insert("modelTags".to_string(), t.clone());
            }
        }
        let _ = super::tasks_ext::rpc_task_set_model(state, Some(&Value::Object(mp)))?;
    }
    Ok(())
}

fn rpc_agent_task_resume(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_, own_id, _)) = open_run_for_session(state, session_id)? else {
        let reason = "this session is not working on a task";
        return Ok(json!({
            "ok": false,
            "reason": reason,
            "reply": format!("Cannot resume task: {reason}"),
        }));
    };
    let own = state
        .db
        .get_task(&own_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{own_id}' not found"))?;
    let task_ref = req_str(params, "task")?;
    let action = opt_str(params, "action").unwrap_or("resume");
    if !matches!(action, "resume" | "resolve_retry" | "land" | "pause" | "cancel") {
        let reason = format!(
            "invalid action \"{action}\" (expected resume, resolve_retry, land, pause, or cancel)"
        );
        return Ok(json!({
            "ok": false,
            "reason": reason,
            "reply": format!("Cannot resume task: {reason}"),
        }));
    }

    let (target, project) = match resolve_accessible_task(state, &own, task_ref, false)? {
        Ok(pair) => pair,
        Err(reason) => {
            return Ok(json!({
                "ok": false,
                "action": action,
                "reason": reason,
                "reply": format!("Cannot {action} task: {reason}"),
            }));
        }
    };
    if target.id == own.id {
        let reason = format!("cannot call task_resume on your own task (t{})", own.seq);
        return Ok(json!({
            "ok": false,
            "action": action,
            "reason": reason,
            "reply": reason,
        }));
    }
    let project_name = project.as_ref().map(|p| p.name.as_str());
    let where_suffix = project_name.map(|n| format!(" ({n})")).unwrap_or_default();

    let resolved_worker_id: Option<Option<String>> = match params.and_then(|p| p.get("worker")) {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) => match resolve_worker_ref(state, Some(s))? {
            Ok(id) => Some(id),
            Err(reason) => {
                return Ok(json!({
                    "ok": false,
                    "action": action,
                    "reason": reason,
                    "reply": format!("Cannot {action} t{}: {reason}", target.seq),
                }));
            }
        },
        Some(_) => {
            let reason = "worker must be a string or null";
            return Ok(json!({
                "ok": false,
                "action": action,
                "reason": reason,
                "reply": format!("Cannot {action} t{}: {reason}", target.seq),
            }));
        }
    };

    let msg = opt_str(params, "message").map(str::trim).unwrap_or("");
    let now = now_ms();

    match action {
        "pause" | "cancel" => {
            let resting = if action == "pause" { "paused_user" } else { "cancelled" };
            let reason = if msg.is_empty() {
                format!("requested by t{}", own.seq)
            } else {
                msg.to_string()
            };
            let cancel_params = json!({
                "id": target.id,
                "restingState": resting,
                "reason": reason,
                "by": "agent",
            });
            let _ = super::tasks::rpc_task_cancel(state, Some(&cancel_params))?;
            let fresh = state.db.get_task(&target.id).map_err(err_str)?.unwrap_or(target);
            let verb = if action == "pause" { "paused" } else { "cancelled" };
            Ok(json!({
                "ok": true,
                "action": action,
                "outcome": fresh.status,
                "task": agent_task_summary(&fresh, project_name),
                "reply": format!("t{}{where_suffix} {verb} -> {}.", fresh.seq, fresh.status),
            }))
        }
        "land" => {
            let _ = append_task_message(
                &state.db,
                &target.id,
                "system",
                &format!("Landing requested by t{}", own.seq),
                None,
                None,
                None,
                now,
            );
            let res = super::tasks_ext::attempt_land_task(state, &target)?;
            let landed = res.get("landed").and_then(Value::as_bool).unwrap_or(false);
            let reason = res.get("reason").and_then(Value::as_str).map(ToOwned::to_owned);
            let fresh = state.db.get_task(&target.id).map_err(err_str)?.unwrap_or(target);
            let reply = if landed {
                format!("Landed t{}{where_suffix} (status: {}).", fresh.seq, fresh.status)
            } else {
                format!(
                    "Could not land t{}: {}",
                    fresh.seq,
                    reason.as_deref().unwrap_or("unknown reason")
                )
            };
            let mut out = json!({
                "ok": landed,
                "action": "land",
                "landed": landed,
                "task": agent_task_summary(&fresh, project_name),
                "reply": reply,
            });
            if let Some(r) = reason {
                out["reason"] = json!(r);
            }
            Ok(out)
        }
        "resolve_retry" => {
            let mut rp = serde_json::Map::new();
            rp.insert("id".to_string(), json!(target.id));
            if let Some(wid) = resolved_worker_id {
                rp.insert("workerId".to_string(), wid.map(Value::String).unwrap_or(Value::Null));
                if let Some(p) = params {
                    if let Some(m) = p.get("model") {
                        rp.insert("model".to_string(), m.clone());
                    }
                    if let Some(e) = p.get("effort") {
                        rp.insert("effort".to_string(), e.clone());
                    }
                    if let Some(t) = p.get("tags") {
                        rp.insert("modelTags".to_string(), t.clone());
                    }
                }
            } else if params.is_some_and(|p| p.get("model").is_some() || p.get("effort").is_some() || p.get("tags").is_some()) {
                let held = target.hold_reason.clone();
                if let Err(err) = apply_agent_routing_params(state, &target.id, params, None) {
                    return Ok(json!({
                        "ok": false,
                        "action": "resolve_retry",
                        "reason": err,
                        "reply": format!("Cannot resolve_retry t{}: {err}", target.seq),
                    }));
                }
                if let Ok(Some(mut t)) = state.db.get_task(&target.id) {
                    t.hold_reason = held;
                    t.updated_at = now;
                    let _ = state.db.update_task(&t);
                }
            }
            let _ = append_task_message(
                &state.db,
                &target.id,
                "system",
                &format!("Resolve & retry requested by t{}", own.seq),
                None,
                None,
                None,
                now,
            );
            if !msg.is_empty() {
                let _ = append_task_message(
                    &state.db,
                    &target.id,
                    "human",
                    &format!("[From t{}]: {msg}", own.seq),
                    None,
                    None,
                    None,
                    now,
                );
            }
            let res = super::tasks_ext::rpc_task_resolve_retry(state, Some(&Value::Object(rp)))?;
            let started = res.get("started").and_then(Value::as_bool).unwrap_or(false);
            if !started {
                let reason = res
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("resolve & retry could not start");
                let fresh = state.db.get_task(&target.id).map_err(err_str)?.unwrap_or(target);
                return Ok(json!({
                    "ok": false,
                    "action": "resolve_retry",
                    "reason": reason,
                    "task": agent_task_summary(&fresh, project_name),
                    "reply": format!("Could not resolve & retry t{}: {reason}", fresh.seq),
                }));
            }
            let _ = admit(&state.db, &target.id, now_ms());
            let fresh = state.db.get_task(&target.id).map_err(err_str)?.unwrap_or(target);
            if fresh.status == "ready" {
                state.nudge_scheduler();
            }
            super::tasks_ext::broadcast_task(state, &fresh);
            let dep_note = if fresh.status == "blocked" {
                unmet_dep_suffix(state, &fresh.id)
            } else {
                String::new()
            };
            Ok(json!({
                "ok": true,
                "action": "resolve_retry",
                "outcome": fresh.status,
                "task": agent_task_summary(&fresh, project_name),
                "reply": format!("Resolve & retry started for t{}{where_suffix} -> {}{dep_note}.", fresh.seq, fresh.status),
            }))
        }
        _ => {
            if target.status == "completed" && msg.is_empty() {
                let reason = format!(
                    "t{} is already completed; pass `message` with follow-up instructions to reopen it",
                    target.seq
                );
                return Ok(json!({
                    "ok": false,
                    "action": "resume",
                    "reason": reason,
                    "task": agent_task_summary(&target, project_name),
                    "reply": reason,
                }));
            }
            if let Err(err) = apply_agent_routing_params(state, &target.id, params, resolved_worker_id) {
                return Ok(json!({
                    "ok": false,
                    "action": "resume",
                    "reason": err,
                    "reply": format!("Cannot resume t{}: {err}", target.seq),
                }));
            }

            let current = parse_status(&target.status).map_err(err_str)?;
            match current {
                TaskStatus::Running | TaskStatus::Assigned => {
                    if msg.is_empty() {
                        return Ok(json!({
                            "ok": true,
                            "action": "resume",
                            "outcome": "already_running",
                            "task": agent_task_summary(&target, project_name),
                            "reply": format!("t{} is already {}.", target.seq, target.status),
                        }));
                    }
                    let _ = append_task_message(
                        &state.db,
                        &target.id,
                        "human",
                        &format!("[From t{}]: {msg}", own.seq),
                        None,
                        None,
                        None,
                        now,
                    );
                    let fresh = state.db.get_task(&target.id).map_err(err_str)?.unwrap_or(target);
                    super::tasks_ext::broadcast_task(state, &fresh);
                    Ok(json!({
                        "ok": true,
                        "action": "resume",
                        "outcome": "queued",
                        "task": agent_task_summary(&fresh, project_name),
                        "reply": format!("Sent message to t{} (queued for next turn).", fresh.seq),
                    }))
                }
                TaskStatus::Ready | TaskStatus::Blocked => {
                    if !msg.is_empty() {
                        let _ = append_task_message(
                            &state.db,
                            &target.id,
                            "human",
                            &format!("[From t{}]: {msg}", own.seq),
                            None,
                            None,
                            None,
                            now,
                        );
                    }
                    let _ = admit(&state.db, &target.id, now);
                    let fresh = state.db.get_task(&target.id).map_err(err_str)?.unwrap_or(target);
                    if fresh.status == "ready" {
                        state.nudge_scheduler();
                    }
                    super::tasks_ext::broadcast_task(state, &fresh);
                    let dep_note = if fresh.status == "blocked" {
                        unmet_dep_suffix(state, &fresh.id)
                    } else {
                        String::new()
                    };
                    Ok(json!({
                        "ok": true,
                        "action": "resume",
                        "outcome": fresh.status,
                        "task": agent_task_summary(&fresh, project_name),
                        "reply": format!("t{}{where_suffix} is {}{dep_note}.", fresh.seq, fresh.status),
                    }))
                }
                TaskStatus::Scheduled => {
                    state
                        .db
                        .write(|tx| {
                            tx.execute("update tasks set not_before = null, updated_at = ? where id = ?", (now, &target.id))?;
                            Ok(())
                        })
                        .map_err(err_str)?;
                    let _ = append_task_message(
                        &state.db,
                        &target.id,
                        "system",
                        &format!("Resumed by t{}", own.seq),
                        None,
                        None,
                        None,
                        now,
                    );
                    if !msg.is_empty() {
                        let _ = append_task_message(
                            &state.db,
                            &target.id,
                            "human",
                            &format!("[From t{}]: {msg}", own.seq),
                            None,
                            None,
                            None,
                            now,
                        );
                    }
                    let _ = admit(&state.db, &target.id, now);
                    let fresh = state.db.get_task(&target.id).map_err(err_str)?.unwrap_or(target);
                    if fresh.status == "ready" {
                        state.nudge_scheduler();
                    }
                    super::tasks_ext::broadcast_task(state, &fresh);
                    let dep_note = if fresh.status == "blocked" {
                        unmet_dep_suffix(state, &fresh.id)
                    } else {
                        String::new()
                    };
                    Ok(json!({
                        "ok": true,
                        "action": "resume",
                        "outcome": fresh.status,
                        "task": agent_task_summary(&fresh, project_name),
                        "reply": format!("Resumed scheduled t{}{where_suffix} -> {}{dep_note}.", fresh.seq, fresh.status),
                    }))
                }
                TaskStatus::Completed => {
                    super::workflow::void_open_questions_for_task(
                        state,
                        &target.id,
                        &format!("resumed by t{}", own.seq),
                        now,
                    );
                    let _ = append_task_message(
                        &state.db,
                        &target.id,
                        "system",
                        &format!("Resumed by t{}", own.seq),
                        None,
                        None,
                        None,
                        now,
                    );
                    let _ = append_task_message(
                        &state.db,
                        &target.id,
                        "human",
                        &format!("[From t{}]: {msg}", own.seq),
                        None,
                        None,
                        None,
                        now,
                    );
                    let deps_before =
                        crate::runtime::auto_land::dependent_statuses_for(state, &target.id);
                    set_status(
                        &state.db,
                        &target.id,
                        TaskStatus::Ready,
                        StatusExtra {
                            hold_reason: Some(None),
                            hold_until: Some(None),
                            cancel_json: Some(None),
                            not_before: Some(None),
                            ..Default::default()
                        },
                        now,
                    )
                    .map_err(err_str)?;
                    let _ = admit(&state.db, &target.id, now);
                    let fresh = state.db.get_task(&target.id).map_err(err_str)?.unwrap_or(target);
                    if fresh.status == "ready" {
                        state.nudge_scheduler();
                    }
                    super::tasks_ext::broadcast_task(state, &fresh);
                    crate::runtime::auto_land::broadcast_changed_dependents(state, &deps_before);
                    let dep_note = if fresh.status == "blocked" {
                        unmet_dep_suffix(state, &fresh.id)
                    } else {
                        String::new()
                    };
                    Ok(json!({
                        "ok": true,
                        "action": "resume",
                        "outcome": fresh.status,
                        "task": agent_task_summary(&fresh, project_name),
                        "reply": format!("Resumed t{}{where_suffix} -> {}{dep_note}.", fresh.seq, fresh.status),
                    }))
                }
                _ => {
                    super::workflow::void_open_questions_for_task(
                        state,
                        &target.id,
                        &format!("resumed by t{}", own.seq),
                        now,
                    );
                    state
                        .db
                        .write(|tx| {
                            tx.execute(
                                "update tasks set cancel_json = null, not_before = null, hold_reason = null, hold_until = null, finish_asked_at = null, updated_at = ? where id = ?",
                                (now, &target.id),
                            )?;
                            Ok(())
                        })
                        .map_err(err_str)?;
                    let _ = append_task_message(
                        &state.db,
                        &target.id,
                        "system",
                        &format!("Resumed by t{}", own.seq),
                        None,
                        None,
                        None,
                        now,
                    );
                    if !msg.is_empty() {
                        let _ = append_task_message(
                            &state.db,
                            &target.id,
                            "human",
                            &format!("[From t{}]: {msg}", own.seq),
                            None,
                            None,
                            None,
                            now,
                        );
                    }
                    if current == TaskStatus::LandingQueued || current == TaskStatus::Cancelling {
                        set_status(
                            &state.db,
                            &target.id,
                            TaskStatus::Ready,
                            StatusExtra {
                                hold_reason: Some(None),
                                hold_until: Some(None),
                                cancel_json: Some(None),
                                not_before: Some(None),
                                ..Default::default()
                            },
                            now,
                        )
                        .map_err(err_str)?;
                    } else {
                        let _ = resume_task(&state.db, &target.id, now).map_err(err_str)?;
                    }
                    let _ = admit(&state.db, &target.id, now);
                    let fresh = state.db.get_task(&target.id).map_err(err_str)?.unwrap_or(target);
                    if fresh.status == "ready" {
                        state.nudge_scheduler();
                    }
                    super::tasks_ext::broadcast_task(state, &fresh);
                    let dep_note = if fresh.status == "blocked" {
                        unmet_dep_suffix(state, &fresh.id)
                    } else {
                        String::new()
                    };
                    Ok(json!({
                        "ok": true,
                        "action": "resume",
                        "outcome": fresh.status,
                        "task": agent_task_summary(&fresh, project_name),
                        "reply": format!("Resumed t{}{where_suffix} -> {}{dep_note}.", fresh.seq, fresh.status),
                    }))
                }
            }
        }
    }
}

fn rpc_agent_task_modify(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_, own_id, _)) = open_run_for_session(state, session_id)? else {
        let reason = "this session is not working on a task";
        return Ok(json!({
            "ok": false,
            "reason": reason,
            "reply": format!("Cannot modify task: {reason}"),
        }));
    };
    let own = state
        .db
        .get_task(&own_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{own_id}' not found"))?;
    let task_ref = req_str(params, "task")?;
    let (target, project) = match resolve_accessible_task(state, &own, task_ref, false)? {
        Ok(pair) => pair,
        Err(reason) => {
            return Ok(json!({
                "ok": false,
                "reason": reason,
                "reply": format!("Cannot modify task: {reason}"),
            }));
        }
    };
    let project_name = project.as_ref().map(|p| p.name.as_str());
    let where_suffix = project_name.map(|n| format!(" ({n})")).unwrap_or_default();

    let p = match params.and_then(Value::as_object) {
        Some(m) => m,
        None => {
            return Ok(json!({
                "ok": false,
                "reason": "no fields provided to modify",
                "reply": format!("Cannot modify t{}: no fields provided to modify", target.seq),
            }));
        }
    };

    let add_deps_raw: Vec<String> = p
        .get("addDependsOn")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).map(ToOwned::to_owned).collect())
        .unwrap_or_default();
    let rm_deps_raw: Vec<String> = p
        .get("removeDependsOn")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).map(ToOwned::to_owned).collect())
        .unwrap_or_default();

    let has_any = [
        "title",
        "priority",
        "notBefore",
        "finishPolicy",
        "workspaceMode",
        "completionMode",
        "sessionSharing",
        "autoCompact",
        "objective",
        "handoff",
        "message",
        "worker",
        "model",
        "effort",
        "tags",
    ]
    .iter()
    .any(|k| p.contains_key(*k))
        || !add_deps_raw.is_empty()
        || !rm_deps_raw.is_empty();
    if !has_any {
        return Ok(json!({
            "ok": false,
            "reason": "no fields provided to modify",
            "reply": format!("Cannot modify t{}: no fields provided to modify", target.seq),
        }));
    }

    // Pre-validate fields before mutating.
    if let Some(t) = p.get("title") {
        let Some(s) = t.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(json!({
                "ok": false,
                "reason": "title cannot be empty",
                "reply": format!("Cannot modify t{}: title cannot be empty", target.seq),
            }));
        };
        let _ = s;
    }
    if let Some(pr) = p.get("priority").and_then(Value::as_str) {
        if !matches!(pr, "P0" | "P1" | "P2" | "P3") {
            let reason = format!("priority must be one of P0, P1, P2, P3 (got \"{pr}\")");
            return Ok(json!({
                "ok": false,
                "reason": reason,
                "reply": format!("Cannot modify t{}: {reason}", target.seq),
            }));
        }
    }
    let now = now_ms();
    let next_not_before: Option<Option<i64>> = match p.get("notBefore") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) if s.trim().is_empty() => Some(None),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(ms) if ms > now => Some(Some(ms)),
            Some(ms) => {
                let reason = format!("not_before must be in the future (got {ms}; current time is {now})");
                return Ok(json!({
                    "ok": false,
                    "reason": reason,
                    "reply": format!("Cannot modify t{}: {reason}", target.seq),
                }));
            }
            None => {
                let reason = "not_before must be an integer epoch ms or null";
                return Ok(json!({
                    "ok": false,
                    "reason": reason,
                    "reply": format!("Cannot modify t{}: {reason}", target.seq),
                }));
            }
        },
        Some(_) => {
            let reason = "not_before must be epoch ms integer or null";
            return Ok(json!({
                "ok": false,
                "reason": reason,
                "reply": format!("Cannot modify t{}: {reason}", target.seq),
            }));
        }
    };
    let next_finish_policy: Option<String> = match p.get("finishPolicy").and_then(Value::as_str) {
        Some(raw) => match super::tasks_ext::normalize_finish_policy_choice(raw) {
            Ok(fp) => {
                let mode_override = p.get("workspaceMode").and_then(Value::as_str);
                if let Some(proj) = project.as_ref() {
                    if super::tasks_ext::effective_workspace_mode(mode_override, Some(&target), Some(proj)) == "trunk" {
                        let resolved_fp = super::tasks_ext::effective_finish_policy(Some(&fp), Some(&target), Some(proj));
                        if let Some(conflict) = super::tasks_ext::trunk_policy_conflict(&resolved_fp) {
                            let reason = format!("t{} works in the trunk: {conflict}", target.seq);
                            return Ok(json!({
                                "ok": false,
                                "reason": reason,
                                "reply": format!("Cannot modify t{}: {reason}", target.seq),
                            }));
                        }
                    }
                }
                Some(fp)
            }
            Err(err) => {
                return Ok(json!({
                    "ok": false,
                    "reason": err,
                    "reply": format!("Cannot modify t{}: {err}", target.seq),
                }));
            }
        },
        None => None,
    };
    let resolved_worker_id: Option<Option<String>> = match p.get("worker") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) => match resolve_worker_ref(state, Some(s))? {
            Ok(id) => Some(id),
            Err(reason) => {
                return Ok(json!({
                    "ok": false,
                    "reason": reason,
                    "reply": format!("Cannot modify t{}: {reason}", target.seq),
                }));
            }
        },
        Some(_) => {
            return Ok(json!({
                "ok": false,
                "reason": "worker must be a string or null",
                "reply": format!("Cannot modify t{}: worker must be a string or null", target.seq),
            }));
        }
    };

    let mut add_dep_tasks = Vec::with_capacity(add_deps_raw.len());
    for dep_ref in &add_deps_raw {
        match resolve_accessible_task(state, &own, dep_ref, true)? {
            Ok((dep, _)) => add_dep_tasks.push(dep),
            Err(reason) => {
                let msg = format!("add_depends_on '{dep_ref}': {reason}");
                return Ok(json!({
                    "ok": false,
                    "reason": msg,
                    "reply": format!("Cannot modify t{}: {msg}", target.seq),
                }));
            }
        }
    }
    let mut rm_dep_tasks = Vec::with_capacity(rm_deps_raw.len());
    for dep_ref in &rm_deps_raw {
        match resolve_accessible_task(state, &own, dep_ref, true)? {
            Ok((dep, _)) => rm_dep_tasks.push(dep),
            Err(reason) => {
                let msg = format!("remove_depends_on '{dep_ref}': {reason}");
                return Ok(json!({
                    "ok": false,
                    "reason": msg,
                    "reply": format!("Cannot modify t{}: {msg}", target.seq),
                }));
            }
        }
    }

    let mut updated: Vec<String> = Vec::new();
    let apply_res: Result<(), String> = (|| {
        if let Some(ws_mode) = p.get("workspaceMode") {
            let wm_params = json!({ "id": target.id, "workspaceMode": ws_mode });
            let _ = super::tasks_ext::rpc_task_set_workspace_mode(state, Some(&wm_params))?;
            updated.push("workspaceMode".to_string());
        }
        if let Some(cm) = p.get("completionMode") {
            let cm_params = json!({ "id": target.id, "completionMode": cm });
            let _ = super::tasks_ext::rpc_task_set_completion_mode(state, Some(&cm_params))?;
            updated.push("completionMode".to_string());
        }
        if let Some(ss) = p.get("sessionSharing") {
            let ss_params = json!({ "id": target.id, "sessionSharing": ss });
            let _ = super::tasks_ext::rpc_task_set_session_sharing(state, Some(&ss_params))?;
            updated.push("sessionSharing".to_string());
        }
        if let Some(ac) = p.get("autoCompact") {
            let ac_params = json!({ "id": target.id, "autoCompact": ac });
            let _ = super::tasks_ext::rpc_task_set_auto_compact(state, Some(&ac_params))?;
            updated.push("autoCompact".to_string());
        }
        if let Some(obj) = p.get("objective") {
            let obj_params = json!({ "id": target.id, "objective": obj });
            let _ = super::tasks_ext::rpc_task_set_objective(state, Some(&obj_params))?;
            updated.push("objective".to_string());
        }

        let mut fresh = state
            .db
            .get_task(&target.id)
            .map_err(err_str)?
            .unwrap_or_else(|| target.clone());
        let mut dirty = false;
        if let Some(title) = p.get("title").and_then(Value::as_str).map(str::trim) {
            fresh.title = title.to_string();
            updated.push("title".to_string());
            dirty = true;
        }
        if let Some(pr) = p.get("priority").and_then(Value::as_str) {
            fresh.priority = pr.to_string();
            updated.push("priority".to_string());
            dirty = true;
        }
        if let Some(nb) = next_not_before {
            fresh.not_before = nb;
            updated.push("notBefore".to_string());
            dirty = true;
        }
        if let Some(fp) = next_finish_policy {
            fresh.finish_policy = fp;
            updated.push("finishPolicy".to_string());
            dirty = true;
        }
        if let Some(handoff_val) = p.get("handoff") {
            fresh.handoff_note = handoff_val
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            updated.push("handoff".to_string());
            dirty = true;
        }
        if dirty {
            fresh.updated_at = now;
            state.db.update_task(&fresh).map_err(err_str)?;
        }

        if resolved_worker_id.is_some()
            || p.contains_key("model")
            || p.contains_key("effort")
            || p.contains_key("tags")
        {
            apply_agent_routing_params(state, &target.id, params, resolved_worker_id)?;
            if p.contains_key("worker") {
                updated.push("worker".to_string());
            }
            if p.contains_key("model") {
                updated.push("model".to_string());
            }
            if p.contains_key("effort") {
                updated.push("effort".to_string());
            }
            if p.contains_key("tags") {
                updated.push("tags".to_string());
            }
        }

        for dep in &add_dep_tasks {
            attach_dependency(&state.db, &target.id, &dep.id, DependencyRequirement::Completed, now)
                .map_err(err_str)?;
        }
        if !add_dep_tasks.is_empty() {
            let seqs: Vec<String> = add_dep_tasks.iter().map(|d| format!("t{}", d.seq)).collect();
            updated.push(format!("addDependsOn({})", seqs.join(",")));
        }
        for dep in &rm_dep_tasks {
            detach_dependency(&state.db, &target.id, &dep.id, now).map_err(err_str)?;
        }
        if !rm_dep_tasks.is_empty() {
            let seqs: Vec<String> = rm_dep_tasks.iter().map(|d| format!("t{}", d.seq)).collect();
            updated.push(format!("removeDependsOn({})", seqs.join(",")));
        }
        if let Some(msg) = p.get("message").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            let _ = append_task_message(
                &state.db,
                &target.id,
                "human",
                &format!("[From t{}]: {msg}", own.seq),
                None,
                None,
                None,
                now,
            );
            updated.push("message".to_string());
        }
        if next_not_before.is_some() || !add_dep_tasks.is_empty() || !rm_dep_tasks.is_empty() {
            let _ = admit(&state.db, &target.id, now).map_err(err_str)?;
            if state.db.get_task(&target.id).ok().flatten().is_some_and(|t| t.status == "ready") {
                state.nudge_scheduler();
            }
        }
        Ok(())
    })();

    if let Err(err) = apply_res {
        return Ok(json!({
            "ok": false,
            "reason": err,
            "reply": format!("Cannot modify t{}: {err}", target.seq),
        }));
    }

    let _ = append_task_message(
        &state.db,
        &target.id,
        "system",
        &format!("Modified by t{} ({})", own.seq, updated.join(", ")),
        None,
        None,
        None,
        now,
    );
    let fresh = state.db.get_task(&target.id).map_err(err_str)?.unwrap_or(target);
    let deps = task_deps_of(state, &fresh.id);
    super::tasks_ext::broadcast_task(state, &fresh);
    let dep_note = if fresh.status == "blocked" {
        unmet_dep_suffix(state, &fresh.id)
    } else {
        String::new()
    };
    Ok(json!({
        "ok": true,
        "task": {
            "id": fresh.id,
            "seq": fresh.seq,
            "title": fresh.title,
            "status": fresh.status,
            "priority": fresh.priority,
            "projectId": fresh.project_id,
            "projectName": project_name,
            "finishPolicy": fresh.finish_policy,
            "workspaceMode": fresh.workspace_mode,
            "notBefore": fresh.not_before,
            "dependsOn": deps,
        },
        "updated": updated,
        "reply": format!("Modified t{}{where_suffix} ({}); status: {}{dep_note}.", fresh.seq, updated.join(", "), fresh.status),
    }))
}

fn rpc_agent_project_settings(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_, task_id, _)) = open_run_for_session(state, session_id)? else {
        let msg = "no open run for session";
        return Ok(json!({ "ok": false, "reason": msg, "reply": msg }));
    };
    let Some(own_task) = state.db.get_task(&task_id).map_err(err_str)? else {
        let msg = format!("task '{task_id}' not found");
        return Ok(json!({ "ok": false, "reason": msg, "reply": msg }));
    };

    let target_project = if let Some(proj_ref) =
        opt_str(params, "project").filter(|s| !s.trim().is_empty())
    {
        match super::ops_ext::resolve_active_project(state, proj_ref)? {
            Ok(p) => {
                if let Some(reason) = project_allowed_by_mandate(state, &own_task, Some(&p.id)) {
                    return Ok(json!({ "ok": false, "reason": reason, "reply": reason }));
                }
                Some(p)
            }
            Err(reason) => return Ok(json!({ "ok": false, "reason": reason, "reply": reason })),
        }
    } else {
        match own_task.project_id.as_deref() {
            Some(pid) => state.db.get_project(pid).map_err(err_str)?,
            None => None,
        }
    };

    let project_json = match target_project {
        Some(mut p) => {
            let (cfg, disk_path) = super::projects::load_effective_project_config(&p);
            if let Some(path) = disk_path {
                p.config_json = serde_json::to_string(&cfg).map_err(err_str)?;
                p.config_path = Some(path.to_string_lossy().into_owned());
            }
            project_to_json(&p)
        }
        None => Value::Null,
    };
    Ok(json!({ "ok": true, "project": project_json }))
}

fn rpc_agent_delegation_status(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_, task_id, _)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({
            "ok": false,
            "enabled": false,
            "token": Value::Null,
            "tiers": [],
            "allowedTiers": [],
            "allowedModels": [],
            "delegations": [],
            "reply": "This session is not working on a task.",
        }));
    };
    let Some(task) = state.db.get_task(&task_id).map_err(err_str)? else {
        return Ok(json!({
            "ok": false,
            "enabled": false,
            "token": Value::Null,
            "tiers": [],
            "allowedTiers": [],
            "allowedModels": [],
            "delegations": [],
            "reply": format!("Task '{task_id}' not found."),
        }));
    };

    let dels = delegations_for(&state.db, &task_id).map_err(err_str)?;
    let mut statuses = Vec::with_capacity(dels.len());
    for d in dels {
        if let Ok(st) = delegation_status_for(&state.db, &d.id) {
            statuses.push(st);
        }
    }

    let project_uses_branches = task
        .project_id
        .as_deref()
        .and_then(|pid| state.db.get_project(pid).ok().flatten())
        .is_some_and(|p| matches!(p.vcs.as_str(), "git" | "jj"));
    let mandate: Mandate = serde_json::from_str(&task.mandate_json).unwrap_or_default();
    let refusal = if !matches!(task.kind.as_str(), "work" | "conversation") {
        Some(format!("t{} is a {} task, which uses its own split contract", task.seq, task.kind))
    } else if !project_uses_branches {
        Some("this project does not use git or jj branches".to_string())
    } else {
        delegation_refusal(&task, &mandate, mandate.delegation_token.as_deref(), None)
    };

    let enabled = refusal.is_none();
    let token = if enabled {
        ensure_delegation_token(&state.db, &task_id).ok()
    } else {
        None
    };

    let tiers_val: Value = state
        .db
        .get_setting::<Value>("autoModelTiers")
        .ok()
        .flatten()
        .map(|(v, _)| v)
        .unwrap_or_else(|| json!([]));
    let tiers: Vec<Value> = tiers_val.as_array().cloned().unwrap_or_default();

    let raw_mandate: Value =
        serde_json::from_str(&task.mandate_json).unwrap_or_else(|_| json!({}));
    let allowed_tiers: Vec<Value> = raw_mandate
        .get("allowedTiers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let allowed_models: Vec<Value> = raw_mandate
        .get("allowedModels")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut tier_lines = Vec::new();
    for t in &tiers {
        let tag = t.get("tag").and_then(Value::as_str).unwrap_or("Tier");
        let slug = warmstart_core::modeltags::tier_slug(tag);
        let items: Vec<String> = t
            .get("entries")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| {
                        let m = e.get("model").and_then(Value::as_str)?;
                        let eff = e.get("effort").and_then(Value::as_str);
                        Some(match eff {
                            Some(ef) if !ef.is_empty() => format!("({m} · {ef})"),
                            _ => format!("({m})"),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let summary = if items.is_empty() {
            "(no models assigned)".to_string()
        } else {
            items.join(", ")
        };
        tier_lines.push(format!("- {tag} [{slug}]: {summary}"));
    }

    let allowed_tier_text = if allowed_tiers.is_empty() {
        "all tiers".to_string()
    } else {
        allowed_tiers
            .iter()
            .filter_map(Value::as_str)
            .map(|t| format!("[{}]", warmstart_core::modeltags::tier_slug(t)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let allowed_model_text = if allowed_models.is_empty() {
        "all models in allowed tiers".to_string()
    } else {
        allowed_models
            .iter()
            .filter_map(|m| {
                if let Some(s) = m.as_str() {
                    Some(s.to_string())
                } else {
                    let name = m.get("model").and_then(Value::as_str)?;
                    let eff = m.get("effort").and_then(Value::as_str);
                    Some(match eff {
                        Some(ef) if !ef.is_empty() => format!("{name} ({ef})"),
                        _ => name.to_string(),
                    })
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };

    let mut reply_lines = Vec::new();
    if enabled {
        reply_lines.push(format!("Delegation: enabled for t{}", task.seq));
    } else {
        reply_lines.push(format!(
            "Delegation: disabled ({})",
            refusal.as_deref().unwrap_or("not allowed")
        ));
    }
    if let Some(ref tok) = token {
        reply_lines.push(format!("Delegation token: {tok}"));
    }
    reply_lines.push(format!("Allowed delegation tiers: {allowed_tier_text}"));
    reply_lines.push(format!("Allowed delegation models: {allowed_model_text}"));
    reply_lines.push(String::new());
    reply_lines.push("Available models by capability tier:".to_string());
    if tier_lines.is_empty() {
        reply_lines.push("- (no tiers configured)".to_string());
    } else {
        reply_lines.extend(tier_lines);
    }
    if let Some(ref tok) = token {
        reply_lines.push(String::new());
        reply_lines.push(format!(
            "Pass token \"{tok}\" to `task_split` (or `--token {tok}` with `warmstart-agent task_split`) with 1+ pieces targeting allowed tiers/models to delegate immediately. Pieces run as `commit-and-verify` on their own branches cut from yours. Set watch_mode to progressive for each settlement or batch for the final update."
        ));
    }

    Ok(json!({
        "ok": true,
        "enabled": enabled,
        "token": token,
        "tiers": tiers,
        "allowedTiers": allowed_tiers,
        "allowedModels": allowed_models,
        "delegations": statuses,
        "reply": reply_lines.join("\n"),
    }))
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
    fn agent_create_task_supports_conversation_kind_and_rejects_invalid_combinations() {
        let t = TestState::new();
        t.add_project("p1", "app");
        t.seed_parent_run(
            "s-kind",
            Some("p1"),
            "work",
            0,
            r#"{"allowed":["read"]}"#,
            "{}",
            None,
        );

        let default_res = rpc_agent_create_task(
            &t.state,
            Some(&json!({ "sessionId": "s-kind", "title": "default work task" })),
        )
        .expect("create default task");
        assert_eq!(default_res["ok"], true);
        assert_eq!(default_res["kind"], "work");
        let default_task = t
            .state
            .db
            .get_task(default_res["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(default_task.kind, "work");

        let conv_res = rpc_agent_create_task(
            &t.state,
            Some(&json!({
                "sessionId": "s-kind",
                "title": "planning conversation",
                "kind": "conversation"
            })),
        )
        .expect("create conversation task");
        assert_eq!(conv_res["ok"], true);
        assert_eq!(conv_res["kind"], "conversation");
        let conv_task = t
            .state
            .db
            .get_task(conv_res["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(conv_task.kind, "conversation");

        let bad_kind = rpc_agent_create_task(
            &t.state,
            Some(&json!({
                "sessionId": "s-kind",
                "title": "bad kind",
                "kind": "plan"
            })),
        )
        .expect("bad kind refusal");
        assert_eq!(bad_kind["ok"], false);
        assert!(bad_kind["reason"].as_str().unwrap().contains("work, conversation"));

        let bad_agg = rpc_agent_create_task(
            &t.state,
            Some(&json!({
                "sessionId": "s-kind",
                "title": "bad agg",
                "kind": "conversation",
                "aggregate": true
            })),
        )
        .expect("bad aggregate refusal");
        assert_eq!(bad_agg["ok"], false);
        assert!(bad_agg["reason"].as_str().unwrap().contains("aggregate"));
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

    #[test]
    fn agent_task_read_list_resume_and_modify_work_cross_project_with_mandate_scoping() {
        let t = TestState::new();
        t.add_project("p1", "alpha");
        t.add_project("p2", "beta");

        let caller = t.seed_parent_run("s-caller", Some("p1"), "conversation", 0, "{}", "{}", None);
        let a1 = create_task(
            &t.state.db,
            TaskCreateInput {
                title: "A1 waiting".to_string(),
                project_id: Some("p1".to_string()),
                status: Some(TaskStatus::AwaitingHuman),
                ..Default::default()
            },
            now_ms(),
        )
        .unwrap();
        let b1 = create_task(
            &t.state.db,
            TaskCreateInput {
                title: "B1 paused".to_string(),
                project_id: Some("p2".to_string()),
                status: Some(TaskStatus::PausedUser),
                ..Default::default()
            },
            now_ms(),
        )
        .unwrap();
        let b_done = create_task(
            &t.state.db,
            TaskCreateInput {
                title: "B2 done".to_string(),
                project_id: Some("p2".to_string()),
                status: Some(TaskStatus::Completed),
                ..Default::default()
            },
            now_ms(),
        )
        .unwrap();

        // Cross-project taskRead succeeds with seq lookup and includes messages/runs arrays.
        let read_res = rpc_agent_task_read(
            &t.state,
            Some(&json!({ "sessionId": "s-caller", "task": format!("t{}", b1.seq) })),
        )
        .expect("cross read");
        assert_eq!(read_res["ok"], true);
        assert_eq!(read_res["task"]["id"], b1.id);
        assert!(read_res["messages"].is_array());
        assert!(read_res["runs"].is_array());

        // taskList across all projects filtered by status.
        let list_res = rpc_agent_task_list(
            &t.state,
            Some(&json!({ "sessionId": "s-caller", "project": "all", "status": "paused_user,awaiting_human" })),
        )
        .expect("task list");
        assert_eq!(list_res["ok"], true);
        assert_eq!(list_res["total"], 2);

        // Self-resume refused; completed-without-message refused.
        let self_res = rpc_agent_task_resume(
            &t.state,
            Some(&json!({ "sessionId": "s-caller", "task": format!("t{}", caller.seq) })),
        )
        .unwrap();
        assert_eq!(self_res["ok"], false);
        assert!(self_res["reason"].as_str().unwrap().contains("own task"));

        let done_res = rpc_agent_task_resume(
            &t.state,
            Some(&json!({ "sessionId": "s-caller", "task": format!("t{}", b_done.seq) })),
        )
        .unwrap();
        assert_eq!(done_res["ok"], false);

        // Modify fields, worker label, objective, handoff, message, and cross-project dependency.
        let mod_res = rpc_agent_task_modify(
            &t.state,
            Some(&json!({
                "sessionId": "s-caller",
                "task": format!("t{}", b1.seq),
                "title": "B1 renamed",
                "priority": "P0",
                "objective": "economy",
                "handoff": "check tests first",
                "message": "cross-project note",
                "worker": "Seat 1",
                "addDependsOn": [format!("t{}", a1.seq)],
            })),
        )
        .expect("task modify");
        assert_eq!(mod_res["ok"], true, "{}", mod_res);
        assert_eq!(mod_res["task"]["title"], "B1 renamed");
        assert_eq!(mod_res["task"]["priority"], "P0");

        let b1_after = t.state.db.get_task(&b1.id).unwrap().unwrap();
        assert_eq!(b1_after.handoff_note.as_deref(), Some("check tests first"));
        assert!(b1_after.constraints_json.contains("w-1"));

        // Serial resume keeps b1 blocked until a1 completes.
        let res_b1 = rpc_agent_task_resume(
            &t.state,
            Some(&json!({ "sessionId": "s-caller", "task": format!("t{}", b1.seq) })),
        )
        .unwrap();
        assert_eq!(res_b1["ok"], true);
        assert_eq!(res_b1["outcome"], "blocked");
        assert!(res_b1["reply"].as_str().unwrap().contains(&format!("t{}", a1.seq)));

        let res_a1 = rpc_agent_task_resume(
            &t.state,
            Some(&json!({ "sessionId": "s-caller", "task": format!("t{}", a1.seq) })),
        )
        .unwrap();
        assert_eq!(res_a1["ok"], true);
        assert_eq!(res_a1["outcome"], "ready");

        // Completing a1 admits b1 to ready.
        set_status(&t.state.db, &a1.id, TaskStatus::Completed, StatusExtra::default(), now_ms()).unwrap();
        assert_eq!(t.state.db.get_task(&b1.id).unwrap().unwrap().status, "ready");

        // Pause & cancel via task_resume.
        let paused = rpc_agent_task_resume(
            &t.state,
            Some(&json!({ "sessionId": "s-caller", "task": format!("t{}", b1.seq), "action": "pause" })),
        )
        .unwrap();
        assert_eq!(paused["ok"], true);
        assert_eq!(paused["outcome"], "paused_user");

        // Restricted mandate.projectIds refuses cross-project access.
        t.seed_parent_run("s-scoped", Some("p1"), "work", 0, r#"{"projectIds":["p1"]}"#, "{}", None);
        assert!(rpc_agent_task_read(
            &t.state,
            Some(&json!({ "sessionId": "s-scoped", "task": format!("t{}", b1.seq) })),
        )
        .is_err());
        let scoped_list = rpc_agent_task_list(
            &t.state,
            Some(&json!({ "sessionId": "s-scoped", "project": "beta" })),
        )
        .unwrap();
        assert_eq!(scoped_list["ok"], false);
        let scoped_resume = rpc_agent_task_resume(
            &t.state,
            Some(&json!({ "sessionId": "s-scoped", "task": format!("t{}", b1.seq) })),
        )
        .unwrap();
        assert_eq!(scoped_resume["ok"], false);
        let scoped_mod = rpc_agent_task_modify(
            &t.state,
            Some(&json!({ "sessionId": "s-scoped", "task": format!("t{}", b1.seq), "priority": "P3" })),
        )
        .unwrap();
        assert_eq!(scoped_mod["ok"], false);
    }
}
