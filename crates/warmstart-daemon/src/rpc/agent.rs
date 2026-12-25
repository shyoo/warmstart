//! Worker-tier `agent.*` RPC handlers.
//!
//! `agent.complete` is the **sole** signal that completes a task for an agent run; clean exits
//! never complete tasks (`AGENTS.md` invariant).

use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::oneshot;
use warmstart_protocol::TaskStatus;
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
    let out = task_to_json(state, &updated);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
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
    if aggregate && target_project_id != parent.project_id {
        return Ok(json!({
            "ok": false,
            "reason": "cannot aggregate a task filed in another project",
        }));
    }

    let priority = opt_str(params, "priority").unwrap_or("P2").to_string();
    let now = now_ms();
    let child = create_task(
        &state.db,
        TaskCreateInput {
            title: title.to_string(),
            project_id: target_project_id,
            parent_task_id: Some(parent_task_id),
            priority,
            lineage_depth: parent.lineage_depth + 1,
            created_by_json: json!({ "kind": "agent", "sessionId": session_id }).to_string(),
            ..Default::default()
        },
        now,
    )
    .map_err(err_str)?;

    if let Some(prompt) = opt_str(params, "prompt").filter(|s| !s.trim().is_empty()) {
        append_task_message(&state.db, &child.id, "human", prompt, None, None, None, now)
            .map_err(err_str)?;
    }
    append_task_message(
        &state.db,
        &child.id,
        "system",
        "Admitted automatically",
        None,
        Some("admitted"),
        None,
        now,
    )
    .map_err(err_str)?;

    let out = task_to_json(state, &child);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    state.nudge_scheduler();
    Ok(json!({
        "ok": true,
        "id": child.id,
        "seq": child.seq,
        "projectId": child.project_id,
        "status": child.status,
    }))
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

    let applied = apply_split(&state.db, &task_id, &plan, now_ms()).map_err(err_str)?;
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
        let options = json!([
            { "id": "approve", "label": "Approve" },
            { "id": "reject", "label": "Reject" }
        ]);
        let question = create_question(
            &state.db,
            NewQuestionInput {
                id: None,
                session_id: session_id.clone(),
                run_id: None,
                task_id: Some(task_id.clone()),
                project_id: None,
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
        state.broadcast(&json!({ "type": "question.asked", "question": question }));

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

    let applied = apply_split(&state.db, &task_id, &plan, now_ms()).map_err(err_str)?;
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
