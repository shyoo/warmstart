//! Task lifecycle, thread, diff, file-read, estimate, and landing RPC handlers (`task.*`).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{json, Value};
use warmstart_db::{Task, Worker};
use warmstart_protocol::TaskStatus;
use warmstart_vcs::{commits_only_on, git, landed_ref, GitBackend};
use warmstart_workflow::approvals::open_approvals;
use warmstart_workflow::lifecycle::{
    add_dependency, admit, append_task_message, append_task_message_queued, cancel_task,
    create_task, delete_blockers, delete_task, mark_messages_delivered, resume_task, set_status,
    CallerKind, CancelOptions, DeleteOptions, DependencyRequirement, StatusExtra, TaskCreateInput,
};
use warmstart_workflow::questions::open_questions;
use warmstart_workflow::{parse_status, status_to_str};

use super::active_time::{blocked_ms, load_run_waits, timing_for_tasks, TaskTimings};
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
    let project_filter: Option<Option<String>> = match params.and_then(|p| p.get("projectId")) {
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) => Some(Some(s.clone())),
        _ => None,
    };
    let include_deleted = opt_bool(params, "includeDeleted").unwrap_or(false);
    let completed_limit = opt_i64(params, "completedLimit").map(|n| n.max(0) as usize);

    let tasks: Vec<Task> = state
        .db
        .read(|conn| {
            let mut base_clauses = Vec::new();
            if !include_deleted {
                base_clauses.push("deleted_at is null");
            }
            match &project_filter {
                Some(None) => base_clauses.push("project_id is null"),
                Some(Some(_)) => base_clauses.push("project_id = ?1"),
                None => {}
            }
            let base_where = if base_clauses.is_empty() {
                String::new()
            } else {
                format!(" and {}", base_clauses.join(" and "))
            };

            let mut mapped = Vec::new();
            match completed_limit {
                None => {
                    let sql = format!("select * from tasks where 1=1{base_where} order by seq asc");
                    let mut stmt = conn.prepare(&sql)?;
                    if let Some(Some(pid)) = &project_filter {
                        let mut iter = stmt.query_map([pid], Task::from_row)?;
                        for item in &mut iter {
                            mapped.push(item?);
                        }
                    } else {
                        let mut iter = stmt.query_map([], Task::from_row)?;
                        for item in &mut iter {
                            mapped.push(item?);
                        }
                    }
                }
                Some(0) => {
                    let sql = format!(
                        "select * from tasks where status not in ('completed', 'cancelled'){base_where} order by seq asc"
                    );
                    let mut stmt = conn.prepare(&sql)?;
                    if let Some(Some(pid)) = &project_filter {
                        let mut iter = stmt.query_map([pid], Task::from_row)?;
                        for item in &mut iter {
                            mapped.push(item?);
                        }
                    } else {
                        let mut iter = stmt.query_map([], Task::from_row)?;
                        for item in &mut iter {
                            mapped.push(item?);
                        }
                    }
                }
                Some(limit) => {
                    let limit_i64 = limit as i64;
                    let open_sql = format!(
                        "select * from tasks where status not in ('completed', 'cancelled'){base_where} order by seq asc"
                    );
                    let mut open_stmt = conn.prepare(&open_sql)?;
                    if let Some(Some(pid)) = &project_filter {
                        let mut iter = open_stmt.query_map([pid], Task::from_row)?;
                        for item in &mut iter {
                            mapped.push(item?);
                        }
                    } else {
                        let mut iter = open_stmt.query_map([], Task::from_row)?;
                        for item in &mut iter {
                            mapped.push(item?);
                        }
                    }

                    let done_sql = if matches!(&project_filter, Some(Some(_))) {
                        format!(
                            "select * from tasks where status in ('completed', 'cancelled'){base_where} order by updated_at desc, seq desc limit ?2"
                        )
                    } else {
                        format!(
                            "select * from tasks where status in ('completed', 'cancelled'){base_where} order by updated_at desc, seq desc limit ?1"
                        )
                    };
                    let mut done_stmt = conn.prepare(&done_sql)?;
                    if let Some(Some(pid)) = &project_filter {
                        let mut iter = done_stmt.query_map((pid, limit_i64), Task::from_row)?;
                        for item in &mut iter {
                            mapped.push(item?);
                        }
                    } else {
                        let mut iter = done_stmt.query_map([limit_i64], Task::from_row)?;
                        for item in &mut iter {
                            mapped.push(item?);
                        }
                    }
                    mapped.sort_by_key(|t| t.seq);
                }
            }
            Ok(mapped)
        })
        .map_err(err_str)?;

    let out = tasks_to_json(state, &tasks);
    Ok(Value::Array(out))
}

pub(crate) fn load_task_messages_json(state: &RpcState, task_id: &str) -> Result<Vec<Value>, String> {
    state
        .db
        .read(|conn| {
            let mut attachments_by_msg: HashMap<i64, Vec<Value>> = HashMap::new();
            {
                let mut att_stmt = conn.prepare(
                    "select id, message_id, task_id, kind, media_type, file, bytes, width, height, created_at
                       from attachments
                      where message_id in (select id from task_messages where task_id = ?)
                      order by created_at asc",
                )?;
                let mut att_rows = att_stmt.query((task_id,))?;
                while let Some(a) = att_rows.next()? {
                    let msg_id = a.get::<_, Option<i64>>(1)?;
                    if let Some(mid) = msg_id {
                        attachments_by_msg.entry(mid).or_default().push(json!({
                            "id": a.get::<_, String>(0)?,
                            "messageId": mid,
                            "taskId": a.get::<_, Option<String>>(2)?,
                            "kind": a.get::<_, String>(3)?,
                            "mediaType": a.get::<_, String>(4)?,
                            "file": a.get::<_, String>(5)?,
                            "bytes": a.get::<_, i64>(6)?,
                            "width": a.get::<_, Option<i64>>(7)?,
                            "height": a.get::<_, Option<i64>>(8)?,
                            "createdAt": a.get::<_, i64>(9)?,
                        }));
                    }
                }
            }

            let mut stmt = conn.prepare(
                "select id, task_id, role, text, run_id, ts, delivered_at, event, detail, queued
                   from task_messages
                  where task_id = ?
                  order by case when queued = 1 and delivered_at is null then 1 else 0 end,
                           coalesce(sort_order, id) asc,
                           id asc",
            )?;
            let mut rows = stmt.query((task_id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                let msg_id = r.get::<_, i64>(0)?;
                let attachments = attachments_by_msg.remove(&msg_id).unwrap_or_default();
                out.push(json!({
                    "id": msg_id,
                    "taskId": r.get::<_, String>(1)?,
                    "role": r.get::<_, String>(2)?,
                    "text": r.get::<_, String>(3)?,
                    "runId": r.get::<_, Option<String>>(4)?,
                    "ts": r.get::<_, i64>(5)?,
                    "deliveredAt": r.get::<_, Option<i64>>(6)?,
                    "event": r.get::<_, Option<String>>(7)?,
                    "detail": r.get::<_, Option<String>>(8)?,
                    "queued": r.get::<_, i64>(9)? != 0,
                    "attachments": attachments,
                }));
            }
            Ok(out)
        })
        .map_err(err_str)
}

/// Advance the peephole thread-message anchor monotonically and broadcast any settled open line.
pub(crate) fn anchor_thread_message(state: &RpcState, task_id: &str, message_id: i64) {
    let settled = state.sessions.peephole.mark_thread_message(task_id, message_id);
    for ev in settled {
        let mut obj = json!({
            "type": "task.activity",
            "taskId": ev.task_id,
            "text": ev.text,
            "ts": ev.ts,
        });
        if let Some(aid) = ev.after_message_id {
            obj["afterMessageId"] = json!(aid);
        }
        if ev.append {
            obj["append"] = json!(true);
        }
        if ev.reset {
            obj["reset"] = json!(true);
        }
        if let Some(tc) = ev.total_count {
            obj["totalCount"] = json!(tc);
        }
        state.broadcast(&obj);
    }
}

pub(crate) fn load_task_runs_json(state: &RpcState, task_id: &str) -> Result<Vec<Value>, String> {
    struct RawRunRow {
        id: String,
        worker_id: String,
        session_id: Option<String>,
        adapter_id: Option<String>,
        model: Option<String>,
        started_at: i64,
        ended_at: Option<i64>,
        outcome: Option<String>,
        note: Option<String>,
        kind: String,
        task_id: Option<String>,
        prompt: Option<String>,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
        cache_write_tokens: i64,
        quota_unverified: bool,
        cost_model_id: Option<String>,
        started_warm: Option<bool>,
        plan_id: Option<String>,
        plan_source: Option<String>,
        list_usd: Option<f64>,
        quota_before_json: Option<String>,
        quota_after_json: Option<String>,
        on_overage: Option<bool>,
        activity_json: Option<String>,
        epoch_id: Option<String>,
    }

    let raw_runs: Vec<RawRunRow> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, worker_id, session_id, adapter_id, model, started_at, ended_at,
                        outcome, note, kind, task_id, prompt, input_tokens, output_tokens,
                        cache_read_tokens, cache_write_tokens, quota_unverified, cost_model_id,
                        started_warm, plan_id, plan_source, list_usd,
                        quota_before_json, quota_after_json, on_overage, activity_json, epoch_id
                   from runs
                  where task_id = ?
                  order by started_at desc",
            )?;
            let mut rows = stmt.query((task_id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(RawRunRow {
                    id: r.get(0)?,
                    worker_id: r.get(1)?,
                    session_id: r.get(2)?,
                    adapter_id: r.get(3)?,
                    model: r.get(4)?,
                    started_at: r.get(5)?,
                    ended_at: r.get(6)?,
                    outcome: r.get(7)?,
                    note: r.get(8)?,
                    kind: r.get(9)?,
                    task_id: r.get(10)?,
                    prompt: r.get(11)?,
                    input_tokens: r.get(12)?,
                    output_tokens: r.get(13)?,
                    cache_read_tokens: r.get(14)?,
                    cache_write_tokens: r.get(15)?,
                    quota_unverified: r.get::<_, i64>(16)? != 0,
                    cost_model_id: r.get(17)?,
                    started_warm: r.get::<_, Option<i64>>(18)?.map(|v| v != 0),
                    plan_id: r.get(19)?,
                    plan_source: r.get(20)?,
                    list_usd: r.get(21)?,
                    quota_before_json: r.get(22)?,
                    quota_after_json: r.get(23)?,
                    on_overage: r.get::<_, Option<i64>>(24)?.map(|v| v != 0),
                    activity_json: r.get(25)?,
                    epoch_id: r.get(26)?,
                });
            }
            Ok(out)
        })
        .map_err(err_str)?;

    let run_ids: Vec<String> = raw_runs.iter().map(|run| run.id.clone()).collect();
    let waits = load_run_waits(state, &run_ids);
    let now = now_ms();
    let mut runs = Vec::with_capacity(raw_runs.len());
    for r in raw_runs {
        let quota_before: Value = r
            .quota_before_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        let quota_after: Value = r
            .quota_after_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        let price_json = crate::pricing::price_for_run(state, &r.id)
            .and_then(|p| serde_json::to_value(p).ok())
            .unwrap_or(Value::Null);
        let run_activity_val = {
            let live_act = state.sessions.peephole.run_activity_for(&r.id);
            if !live_act.is_empty() {
                Some(json!(live_act))
            } else {
                r.activity_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
            }
        };
        let mut m = serde_json::Map::with_capacity(29);
        m.insert("id".to_string(), json!(r.id));
        m.insert("workerId".to_string(), json!(r.worker_id));
        m.insert("sessionId".to_string(), json!(r.session_id));
        m.insert("adapterId".to_string(), json!(r.adapter_id));
        m.insert("model".to_string(), json!(r.model));
        m.insert("startedAt".to_string(), json!(r.started_at));
        m.insert("endedAt".to_string(), json!(r.ended_at));
        let run_waits = waits.get(&r.id).map(Vec::as_slice).unwrap_or(&[]);
        m.insert(
            "blockedMs".to_string(),
            json!(blocked_ms(run_waits, r.started_at, r.ended_at.unwrap_or(now))),
        );
        m.insert("outcome".to_string(), json!(r.outcome));
        m.insert("note".to_string(), json!(r.note));
        m.insert("kind".to_string(), json!(r.kind));
        m.insert("taskId".to_string(), json!(r.task_id));
        m.insert("prompt".to_string(), json!(r.prompt));
        m.insert("inputTokens".to_string(), json!(r.input_tokens));
        m.insert("outputTokens".to_string(), json!(r.output_tokens));
        m.insert("cacheReadTokens".to_string(), json!(r.cache_read_tokens));
        m.insert("cacheWriteTokens".to_string(), json!(r.cache_write_tokens));
        m.insert("quotaUnverified".to_string(), json!(r.quota_unverified));
        m.insert("costModelId".to_string(), json!(r.cost_model_id));
        m.insert("startedWarm".to_string(), json!(r.started_warm));
        m.insert("planId".to_string(), json!(r.plan_id));
        m.insert("planSource".to_string(), json!(r.plan_source));
        m.insert("listUsd".to_string(), json!(r.list_usd));
        m.insert("quotaBefore".to_string(), quota_before);
        m.insert("quotaAfter".to_string(), quota_after);
        m.insert("onOverage".to_string(), json!(r.on_overage));
        m.insert("price".to_string(), price_json);
        m.insert("epochId".to_string(), json!(r.epoch_id));
        if let Some(act_val) = run_activity_val {
            m.insert("activity".to_string(), act_val);
        }
        runs.push(Value::Object(m));
    }
    Ok(runs)
}

fn rpc_task_get(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task_id(state, id)?;
    let prices = crate::pricing::snapshot(state);

    let messages = load_task_messages_json(state, &task.id)?;
    let runs = load_task_runs_json(state, &task.id)?;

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

    let questions: Vec<Value> = open_questions(&state.db, Some(&task.id))
        .unwrap_or_default()
        .iter()
        .map(super::workflow::question_record_to_json)
        .collect();
    let approvals = open_approvals(&state.db, Some(&task.id)).unwrap_or_default();

    let (dependencies, dependents, blocking, children, parent, hydration_map) = {
        let (dep_ids, dependent_ids, blocking_count, child_ids) = state
            .db
            .read(|conn| {
                let mut dep_stmt = conn.prepare(
                    "select depends_on from task_deps where task_id = ? order by depends_on asc",
                )?;
                let mut dep_rows = dep_stmt.query((&task.id,))?;
                let mut dep_ids = Vec::new();
                while let Some(r) = dep_rows.next()? {
                    dep_ids.push(r.get::<_, String>(0)?);
                }

                let mut rev_stmt = conn.prepare(
                    "select d.task_id
                       from task_deps d
                       join tasks t on t.id = d.task_id
                      where d.depends_on = ? and t.deleted_at is null
                      order by t.seq asc",
                )?;
                let mut rev_rows = rev_stmt.query((&task.id,))?;
                let mut dependent_ids = Vec::new();
                while let Some(r) = rev_rows.next()? {
                    dependent_ids.push(r.get::<_, String>(0)?);
                }

                let blocking_count: i64 = conn
                    .query_row(
                        "select count(*)
                           from task_deps d
                           join tasks t on t.id = d.task_id
                          where d.depends_on = ? and t.deleted_at is null and t.status = 'blocked'",
                        (&task.id,),
                        |r| r.get(0),
                    )
                    .unwrap_or(0);

                let mut ch_stmt = conn.prepare(
                    "select id from tasks where parent_task_id = ? and deleted_at is null order by seq asc",
                )?;
                let mut ch_rows = ch_stmt.query((&task.id,))?;
                let mut child_ids = Vec::new();
                while let Some(r) = ch_rows.next()? {
                    child_ids.push(r.get::<_, String>(0)?);
                }

                Ok((dep_ids, dependent_ids, blocking_count, child_ids))
            })
            .unwrap_or_default();

        let mut related_ids: Vec<String> = Vec::with_capacity(
            1 + dep_ids.len() + dependent_ids.len() + child_ids.len() + usize::from(task.parent_task_id.is_some()),
        );
        let mut seen = HashSet::new();
        for rid in dep_ids
            .iter()
            .chain(dependent_ids.iter())
            .chain(child_ids.iter())
            .chain(task.parent_task_id.iter())
        {
            if seen.insert(rid.as_str()) {
                related_ids.push(rid.clone());
            }
        }
        let related_tasks: HashMap<String, Task> = if related_ids.is_empty() {
            HashMap::new()
        } else {
            let ids_json = serde_json::to_string(&related_ids).unwrap_or_else(|_| "[]".to_string());
            state
                .db
                .read(|conn| {
                    let mut stmt = conn.prepare(
                        "select * from tasks where id in (select value from json_each(?1))",
                    )?;
                    let mut iter = stmt.query_map((&ids_json,), Task::from_row)?;
                    let mut out = HashMap::new();
                    for item in &mut iter {
                        let t = item?;
                        out.insert(t.id.clone(), t);
                    }
                    Ok(out)
                })
                .unwrap_or_default()
        };

        let mut hydrate_ids: Vec<&str> = Vec::with_capacity(1 + related_tasks.len());
        hydrate_ids.push(&task.id);
        for k in related_tasks.keys() {
            if k != &task.id {
                hydrate_ids.push(k.as_str());
            }
        }
        let hydration = load_task_hydration(state, &hydrate_ids, None);

        let dependencies: Vec<Value> = dep_ids
            .iter()
            .filter_map(|did| related_tasks.get(did))
            .map(|t| task_to_json_with(state, t, &prices, &hydration))
            .collect();
        let dependents: Vec<Value> = dependent_ids
            .iter()
            .filter_map(|did| related_tasks.get(did))
            .map(|t| task_to_json_with(state, t, &prices, &hydration))
            .collect();
        let children: Vec<Value> = child_ids
            .iter()
            .filter_map(|cid| related_tasks.get(cid))
            .map(|t| task_to_json_with(state, t, &prices, &hydration))
            .collect();
        let parent: Value = task
            .parent_task_id
            .as_deref()
            .and_then(|pid| related_tasks.get(pid))
            .map(|t| task_to_json_with(state, t, &prices, &hydration))
            .unwrap_or(Value::Null);
        (dependencies, dependents, blocking_count, children, parent, hydration)
    };

    let project = task
        .project_id
        .as_deref()
        .and_then(|pid| state.db.get_project(pid).ok().flatten());
    let project_cfg: Value = project
        .as_ref()
        .and_then(|p| serde_json::from_str(&p.config_json).ok())
        .unwrap_or_else(|| json!({}));

    let fleet_settings = super::system::load_all_settings(state).unwrap_or_else(|_| json!({}));
    let fleet_finish = fleet_settings
        .get("finishPolicy")
        .and_then(Value::as_str)
        .unwrap_or("commit-and-merge");
    let fleet_sharing = fleet_settings
        .get("sessionSharing")
        .and_then(Value::as_str)
        .unwrap_or("on");
    let fleet_completion = fleet_settings
        .get("completionMode")
        .and_then(Value::as_str)
        .unwrap_or("autonomous");
    let fleet_auto_compact = fleet_settings
        .get("autoCompact")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let fleet_objective = fleet_settings
        .get("objective")
        .cloned()
        .unwrap_or_else(|| json!({ "cost": 0.3, "velocity": 0.3, "quality": 0.4 }));

    let proj_finish = project_cfg
        .get("landing")
        .and_then(|l| l.get("finishPolicy"))
        .and_then(Value::as_str)
        .or_else(|| project_cfg.get("finishPolicy").and_then(Value::as_str))
        .filter(|s| *s != "inherit");
    let proj_sharing = project_cfg
        .get("sessionSharing")
        .and_then(Value::as_str)
        .filter(|s| *s != "inherit");
    let proj_completion = project_cfg
        .get("completionMode")
        .and_then(Value::as_str)
        .filter(|s| *s != "inherit");
    let proj_ws_mode = project_cfg
        .get("workspaces")
        .and_then(|w| w.get("mode"))
        .and_then(Value::as_str)
        .or_else(|| project_cfg.get("workspaceMode").and_then(Value::as_str))
        .unwrap_or("worktree");
    let proj_pool_size = project_cfg
        .get("workspaces")
        .and_then(|w| w.get("poolSize"))
        .and_then(Value::as_u64);
    let inherited_workspace_mode = if proj_ws_mode == "trunk" || proj_pool_size == Some(0) {
        "trunk"
    } else {
        "worktree"
    };
    let upstream_remote = project_cfg
        .get("landing")
        .and_then(|l| l.get("upstreamRemote"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let landing_target = project.as_ref().map(|_| {
        task.landing_target
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                project_cfg
                    .get("landing")
                    .and_then(|l| l.get("target"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("main")
            .to_string()
    });

    let inherited_finish = match proj_finish {
        Some(p) => json!({ "policy": p, "source": "project", "instruction": Value::Null }),
        None => json!({ "policy": fleet_finish, "source": "fleet", "instruction": Value::Null }),
    };
    let resolved_finish = if task.finish_policy != "inherit" && !task.finish_policy.is_empty() {
        json!({ "policy": task.finish_policy, "source": "task", "instruction": Value::Null })
    } else {
        inherited_finish.clone()
    };

    let inherited_sharing = match proj_sharing {
        Some(s) => json!({ "sharing": s, "source": "project" }),
        None => json!({ "sharing": fleet_sharing, "source": "fleet" }),
    };
    let resolved_sharing = if task.session_sharing != "inherit" && !task.session_sharing.is_empty() {
        json!({ "sharing": task.session_sharing, "source": "task" })
    } else {
        inherited_sharing.clone()
    };

    let inherited_completion = match proj_completion {
        Some(m) => json!({ "mode": m, "source": "project" }),
        None => json!({ "mode": fleet_completion, "source": "fleet" }),
    };
    let inherited_auto_compact = json!({
        "autoCompact": if fleet_auto_compact { "on" } else { "off" },
        "source": "fleet",
    });

    let proj_obj = project_cfg.get("objective").filter(|v| v.is_object()).cloned();
    let inherited_objective = proj_obj.unwrap_or_else(|| fleet_objective.clone());
    let task_obj = task
        .objective_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(|v| v.is_object());
    let resolved_objective = task_obj.unwrap_or_else(|| inherited_objective.clone());

    let adapter_id = {
        let constraints: Value =
            serde_json::from_str(&task.constraints_json).unwrap_or_else(|_| json!({}));
        let worker_id = constraints
            .get("workerId")
            .and_then(Value::as_str)
            .or(task.assignee.as_deref());
        worker_id
            .and_then(|wid| state.db.get_worker(wid).ok().flatten())
            .map(|w| w.adapter_id)
            .unwrap_or_else(|| "claude-code".to_string())
    };
    let compaction_capable = state
        .adapters
        .get(&adapter_id)
        .map(|ad| ad.info().capabilities.manual_compact.value)
        .unwrap_or(false);

    let mut preview_parts = vec![task.title.clone()];
    for msg in &messages {
        if msg.get("role").and_then(Value::as_str) == Some("human") {
            if let Some(t) = msg.get("text").and_then(Value::as_str) {
                if !t.is_empty() && t != task.title {
                    preview_parts.push(t.to_string());
                }
            }
        }
        if let Some(atts) = msg.get("attachments").and_then(Value::as_array) {
            for att in atts {
                if let Some(file) = att.get("file").and_then(Value::as_str) {
                    let kind = att.get("kind").and_then(Value::as_str).unwrap_or("file");
                    if kind == "folder" {
                        preview_parts.push(format!("Attached folder: {file}"));
                    } else {
                        preview_parts.push(format!("Attached file: {file}"));
                    }
                }
            }
        }
    }
    let preview_prompt = preview_parts.join("\n\n");

    let commits: Vec<Value> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select sha, subject, authored_at, target, recorded_at, source
                   from task_commits
                  where task_id = ?
                  order by (select min(coalesce(g.authored_at, g.recorded_at)) from task_commits g
                             where g.task_id = task_commits.task_id and g.recorded_at = task_commits.recorded_at),
                           recorded_at,
                           coalesce(position, 1073741824),
                           coalesce(authored_at, recorded_at),
                           sha",
            )?;
            let mut rows = stmt.query((&task.id,))?;
            let mut list = Vec::new();
            while let Some(r) = rows.next()? {
                let raw_source: String = r.get(5)?;
                let source = match raw_source.as_str() {
                    "salvage" => "salvage",
                    "pull-request" => "pull-request",
                    _ => "landing",
                };
                list.push(json!({
                    "sha": r.get::<_, String>(0)?,
                    "subject": r.get::<_, Option<String>>(1)?,
                    "authoredAt": r.get::<_, Option<i64>>(2)?,
                    "target": r.get::<_, Option<String>>(3)?,
                    "recordedAt": r.get::<_, i64>(4)?,
                    "source": source,
                }));
            }
            Ok(list)
        })
        .unwrap_or_default();

    let mut seen_sessions = std::collections::HashSet::new();
    let mut sessions = Vec::new();
    for run in &runs {
        if let Some(sid) = run.get("sessionId").and_then(Value::as_str) {
            if seen_sessions.insert(sid.to_string()) {
                if let Some(sess_json) = super::sessions::session_json_by_id(state, sid) {
                    sessions.push(sess_json);
                }
            }
        }
    }
    let (activity, activity_count) = state.sessions.peephole.activity_snapshot_for(&task.id);
    let compactions = load_task_compactions_json(state, &task.id);
    let epochs: Vec<Value> = state
        .db
        .list_task_epochs(&task.id)
        .unwrap_or_default()
        .iter()
        .map(crate::runtime::epoch::epoch_to_json)
        .collect();
    let resolved_epoch_policy =
        serde_json::to_value(crate::runtime::epoch::resolve_epoch_policy(state, &task))
            .unwrap_or(Value::Null);
    let inherited_epoch_policy = serde_json::to_value(
        crate::runtime::epoch::resolve_inherited_epoch_policy(state, &task),
    )
    .unwrap_or(Value::Null);

    let mut out = serde_json::Map::with_capacity(36);
    out.insert(
        "task".to_string(),
        task_to_json_with(state, &task, &prices, &hydration_map),
    );
    out.insert("messages".to_string(), Value::Array(messages));
    out.insert("runs".to_string(), Value::Array(runs));
    out.insert("sessions".to_string(), Value::Array(sessions));
    out.insert("compactions".to_string(), Value::Array(compactions));
    out.insert("epochs".to_string(), Value::Array(epochs));
    out.insert("resolvedEpochPolicy".to_string(), resolved_epoch_policy);
    out.insert("inheritedEpochPolicy".to_string(), inherited_epoch_policy);
    out.insert("commits".to_string(), Value::Array(commits));
    out.insert("activity".to_string(), json!(activity));
    out.insert("activityCount".to_string(), json!(activity_count));
    let reviews = super::analytics_ext::load_quality_reviews_for_task(state, &task.id)
        .unwrap_or_default();
    let manual_reviews = super::analytics_ext::load_manual_reviews_for_task(state, &task.id)
        .unwrap_or_default();
    out.insert("reviews".to_string(), Value::Array(reviews));
    out.insert("manualReviews".to_string(), Value::Array(manual_reviews));
    out.insert("blocking".to_string(), json!(blocking));
    out.insert("deps".to_string(), Value::Array(deps));
    out.insert("dependencies".to_string(), Value::Array(dependencies));
    out.insert("dependents".to_string(), Value::Array(dependents));
    out.insert("parent".to_string(), parent);
    out.insert("children".to_string(), Value::Array(children));
    out.insert("questions".to_string(), json!(questions));
    out.insert("approvals".to_string(), json!(approvals));
    out.insert("resolvedFinish".to_string(), resolved_finish);
    out.insert("resolvedSharing".to_string(), resolved_sharing);
    out.insert("inheritedFinish".to_string(), inherited_finish);
    out.insert("inheritedSharing".to_string(), inherited_sharing);
    out.insert("inheritedCompletion".to_string(), inherited_completion);
    out.insert("inheritedWorkspaceMode".to_string(), json!(inherited_workspace_mode));
    out.insert("upstreamRemote".to_string(), json!(upstream_remote));
    out.insert("landingTarget".to_string(), json!(landing_target));
    out.insert("inheritedAutoCompact".to_string(), inherited_auto_compact);
    out.insert("compactionCapable".to_string(), json!(compaction_capable));
    out.insert("inheritedObjective".to_string(), inherited_objective);
    out.insert("resolvedObjective".to_string(), resolved_objective);
    out.insert("previewPrompt".to_string(), json!(preview_prompt));
    Ok(Value::Object(out))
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

fn active_workers_for_adapter(state: &RpcState, adapter_id: &str) -> Vec<Worker> {
    let ids = state
        .db
        .read(|conn| {
            let mut stmt =
                conn.prepare("select id from workers where adapter_id = ? and retired_at is null")?;
            let mut out = Vec::new();
            let mut rows = stmt.query([adapter_id])?;
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .unwrap_or_default();
    ids.into_iter()
        .filter_map(|id| state.db.get_worker(&id).ok().flatten())
        .collect()
}

fn discovered_spec_in_workers(
    cm: &warmstart_cost::CostModel,
    workers: &[&Worker],
    model_id: &str,
) -> Option<warmstart_cost::ModelSpec> {
    let mut found_efforts: Vec<String> = Vec::new();
    let mut matched = false;
    for w in workers {
        let Some(arr) = w
            .identity_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|v| v.get("discoveredModels").cloned())
            .and_then(|v| v.as_array().cloned())
        else {
            continue;
        };
        for item in arr {
            let id_hit = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|id| id == model_id);
            if !id_hit {
                continue;
            }
            matched = true;
            if let Some(levels) = item.get("effortLevels").and_then(Value::as_array) {
                for lvl in levels.iter().filter_map(Value::as_str) {
                    if !found_efforts.iter().any(|e| e == lvl) {
                        found_efforts.push(lvl.to_string());
                    }
                }
            }
        }
    }
    if !matched {
        return None;
    }
    cm.discovered_model_spec(model_id, found_efforts)
}

/// Resolve a model ID against static cost models, CLI-discovered models, and custom orchestrator presets.
pub(crate) fn resolve_adapter_model_spec(
    state: &RpcState,
    adapter_id: &str,
    worker: Option<&Worker>,
    model_id: &str,
) -> Result<warmstart_cost::ModelSpec, String> {
    let ad = state
        .adapters
        .get(adapter_id)
        .map_err(|e| format!("unknown adapter '{adapter_id}': {e}"))?;
    let info = ad.info();
    let cm = state
        .cost_models
        .get(&info.policy.cost_model_id)
        .ok_or_else(|| format!("'{model_id}' is not a model known to {}", info.label))?;

    if let Some(spec) = cm.model_spec(model_id) {
        return Ok(spec);
    }

    let owned_workers: Vec<Worker>;
    let candidates: Vec<&Worker> = if let Some(w) = worker.filter(|w| w.adapter_id == adapter_id) {
        vec![w]
    } else {
        owned_workers = active_workers_for_adapter(state, adapter_id);
        owned_workers.iter().collect()
    };

    if warmstart_core::orchestrator::is_orchestrator_preset_id(Some(model_id)) {
        if info.capabilities.custom_orchestrator.value {
            for w in &candidates {
                let Some(raw) = w.orchestrator_presets_json.as_deref() else {
                    continue;
                };
                let Ok(val) = serde_json::from_str::<Value>(raw) else {
                    continue;
                };
                if let Some(preset) = warmstart_core::orchestrator::read_orchestrator_presets(&val)
                    .into_iter()
                    .find(|p| p.id == model_id)
                {
                    let planner_spec = cm
                        .model_spec(&preset.planner_model)
                        .or_else(|| discovered_spec_in_workers(cm, &candidates, &preset.planner_model));
                    let exec_spec = cm
                        .model_spec(&preset.executor_model)
                        .or_else(|| discovered_spec_in_workers(cm, &candidates, &preset.executor_model));
                    let pool = planner_spec
                        .as_ref()
                        .and_then(|s| s.pool.clone())
                        .or_else(|| exec_spec.as_ref().and_then(|s| s.pool.clone()));
                    let context_window = [
                        planner_spec.as_ref().and_then(|s| s.context_window),
                        exec_spec.as_ref().and_then(|s| s.context_window),
                    ]
                    .into_iter()
                    .flatten()
                    .filter(|&w| w > 0)
                    .min();
                    let tokenizer = planner_spec
                        .as_ref()
                        .map(|s| s.tokenizer.clone())
                        .or_else(|| exec_spec.as_ref().map(|s| s.tokenizer.clone()))
                        .unwrap_or_else(|| "unknown".to_string());
                    return Ok(warmstart_cost::ModelSpec {
                        id: preset.id,
                        context_window,
                        input_per_mtok: None,
                        output_per_mtok: None,
                        tokenizer,
                        context_awareness: false,
                        effort_levels: Vec::new(),
                        pool,
                        retired: None,
                        discovered: None,
                    });
                }
            }
        }
        return Err(format!("'{model_id}' is not a model priced for {}", info.label));
    }

    if let Some(spec) = discovered_spec_in_workers(cm, &candidates, model_id) {
        return Ok(spec);
    }

    Err(format!("'{model_id}' is not a model priced for {}", info.label))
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
            resolve_adapter_model_spec(state, &w.adapter_id, Some(&w), model)?;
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
                let spec = resolve_adapter_model_spec(state, &w.adapter_id, Some(&w), model)?;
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
            let spec = resolve_adapter_model_spec(
                state,
                adapter_id,
                resolved_worker.as_ref(),
                model_id,
            )?;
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
            let mut takes_effort = false;
            for m in &inherited {
                let spec = resolve_adapter_model_spec(
                    state,
                    adapter_id,
                    resolved_worker.as_ref(),
                    m,
                )?;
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

fn apply_delegation_policy_to_mandate(
    mandate_json: &str,
    params: Option<&Value>,
) -> Result<(String, Option<bool>), String> {
    let Some(p) = params else {
        return Ok((mandate_json.to_string(), None));
    };
    let policy = p.get("delegationPolicy");
    let flag = p.get("delegation").and_then(Value::as_bool);
    if policy.is_none() && flag.is_none() {
        return Ok((mandate_json.to_string(), None));
    }

    let mut mandate: Value =
        serde_json::from_str(mandate_json).unwrap_or_else(|_| json!({ "allowed": [] }));
    let Some(obj) = mandate.as_object_mut() else {
        return Ok((mandate_json.to_string(), None));
    };
    let mut allowed: Vec<String> = obj
        .get("allowed")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let was_on = allowed.iter().any(|a| a == "spawn_tasks");

    let on = policy
        .and_then(|v| v.get("on"))
        .and_then(Value::as_bool)
        .or(flag)
        .unwrap_or(was_on);

    if on {
        if !allowed.iter().any(|a| a == "spawn_tasks") {
            allowed.push("spawn_tasks".to_string());
        }
        if let Some(pol_obj) = policy.and_then(Value::as_object) {
            if let Some(tiers) = pol_obj.get("allowedTiers") {
                if let Some(arr) = tiers.as_array() {
                    let cleaned: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect();
                    if cleaned.is_empty() {
                        obj.remove("allowedTiers");
                    } else {
                        obj.insert("allowedTiers".to_string(), json!(cleaned));
                    }
                } else if tiers.is_null() {
                    obj.remove("allowedTiers");
                }
            }
            if let Some(models) = pol_obj.get("allowedModels") {
                if let Some(arr) = models.as_array() {
                    if arr.is_empty() {
                        obj.remove("allowedModels");
                    } else {
                        obj.insert("allowedModels".to_string(), Value::Array(arr.clone()));
                    }
                } else if models.is_null() {
                    obj.remove("allowedModels");
                }
            }
        }
        // Rotate token on policy change so stale pre-change tokens cannot widen authority.
        if !was_on || policy.is_some() {
            obj.insert(
                "delegationToken".to_string(),
                Value::String(format!("dtok_{}", uuid::Uuid::new_v4().simple())),
            );
        }
    } else {
        allowed.retain(|a| a != "spawn_tasks");
        obj.remove("allowedTiers");
        obj.remove("allowedModels");
        obj.remove("delegationToken");
    }
    obj.insert("allowed".to_string(), json!(allowed));

    let toggled = if on != was_on { Some(on) } else { None };
    Ok((mandate.to_string(), toggled))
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
    let base_mandate_json = params
        .and_then(|p| p.get("mandate"))
        .map(|v| v.to_string())
        .unwrap_or_else(|| {
            json!({
                "allowed": ["read", "write", "commit", "push", "spawn_tasks", "land"],
                "projectIds": "creator",
                "maxLineageDepth": 3,
                "maxChildren": 5,
            })
            .to_string()
        });
    let (mandate_json, _) = apply_delegation_policy_to_mandate(&base_mandate_json, params)?;
    let budget_json = params
        .and_then(|p| p.get("budget"))
        .map(|v| v.to_string())
        .unwrap_or_else(|| json!({ "grantedTokens": 0, "spentTokens": 0 }).to_string());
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

    let attachment_ids: Vec<String> = params
        .and_then(|p| p.get("attachmentIds"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let initial_text = opt_str(params, "prompt")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&task.title);
    let msg_id = append_task_message(&state.db, &task.id, "human", initial_text, None, None, None, now)
        .map_err(err_str)?;
    anchor_thread_message(state, &task.id, msg_id);
    if !attachment_ids.is_empty() {
        bind_attachments_to_message(state, &task.id, msg_id, &attachment_ids)?;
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
    if fresh.status == "ready"
        && fresh.constraints_json.contains("\"smart\"")
    {
        state.nudge_scheduler();
    }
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
    if let Some(raw_prompt) = opt_str(params, "prompt") {
        let trimmed = raw_prompt.trim();
        let prompt_text = if trimmed.is_empty() {
            task.title.as_str()
        } else {
            trimmed
        };
        let first_msg_id: Option<i64> = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select id from task_messages
                      where task_id = ?
                      order by coalesce(sort_order, id) asc, id asc
                      limit 1",
                )?;
                let mut rows = stmt.query((&task.id,))?;
                match rows.next()? {
                    Some(r) => Ok(Some(r.get::<_, i64>(0)?)),
                    None => Ok(None),
                }
            })
            .map_err(err_str)?;
        if let Some(mid) = first_msg_id {
            state
                .db
                .write(|tx| {
                    tx.execute(
                        "update task_messages set text = ? where id = ?",
                        (prompt_text, mid),
                    )?;
                    Ok(())
                })
                .map_err(err_str)?;
        } else if !prompt_text.is_empty() {
            let mid = append_task_message(
                &state.db,
                &task.id,
                "human",
                prompt_text,
                None,
                None,
                None,
                now,
            )
            .map_err(err_str)?;
            anchor_thread_message(state, &task.id, mid);
        }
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
    let (next_mandate, delegation_toggled) =
        apply_delegation_policy_to_mandate(&task.mandate_json, params)?;
    task.mandate_json = next_mandate;
    task.updated_at = now;
    state.db.update_task(&task).map_err(err_str)?;
    if let Some(on) = delegation_toggled {
        let note = if on {
            "Delegation turned on — you may now call `delegation_status` and `task_split` to hand work to other agents."
        } else {
            "Delegation turned off — do not call `task_split` for new delegations."
        };
        let _ = append_task_message(
            &state.db,
            &task.id,
            "system",
            note,
            None,
            Some("delegation.toggled"),
            None,
            now,
        );
    }

    let mut deps_before: Vec<(String, String)> = Vec::new();
    if let Some(status_raw) = opt_str(params, "status") {
        let target = parse_status(status_raw).map_err(err_str)?;
        deps_before = crate::runtime::auto_land::dependent_statuses_for(state, &task.id);
        // Always route status transitions through `set_status` so `admit_dependents` and
        // `reblock_dependents` run inside it.
        task = set_status(&state.db, &task.id, target, StatusExtra::default(), now)
            .map_err(err_str)?;
        if target == TaskStatus::Ready {
            admit(&state.db, &task.id, now).map_err(err_str)?;
            task = state.db.get_task(&task.id).map_err(err_str)?.unwrap_or(task);
        }
        let reason = format!("the task is {}", status_to_str(target));
        match target {
            TaskStatus::Completed | TaskStatus::Cancelled => {
                settle_overtaken_consults(
                    state,
                    &task.id,
                    &["decompose", "route", "smart_route", "gate", "title", "triage"],
                    &reason,
                    now,
                );
                crate::runtime::delegation::on_task_settled(state, &task.id, now);
            }
            TaskStatus::Failed => {
                settle_overtaken_consults(
                    state,
                    &task.id,
                    &["decompose", "route", "smart_route", "gate", "title"],
                    &reason,
                    now,
                );
                crate::runtime::delegation::on_task_settled(state, &task.id, now);
            }
            TaskStatus::AwaitingHuman => {
                settle_overtaken_consults(
                    state,
                    &task.id,
                    &["decompose", "route", "smart_route", "gate"],
                    &reason,
                    now,
                );
            }
            TaskStatus::Blocked | TaskStatus::Running | TaskStatus::Scheduled => {
                settle_overtaken_consults(
                    state,
                    &task.id,
                    &["decompose", "route", "smart_route", "gate", "triage"],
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
    if !deps_before.is_empty() {
        crate::runtime::auto_land::broadcast_changed_dependents(state, &deps_before);
    }
    state.nudge_scheduler();
    Ok(out)
}

/// Cancel winds down to a resting state and destroys nothing (AGENTS.md invariant).
pub(crate) fn rpc_task_cancel(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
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
    let _ = state.runtime_tracker.take_restarting_for_reply(&task.id);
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
        TaskStatus::Cancelled => {
            super::workflow::void_open_questions_for_task(state, &task.id, "task cancelled", now);
            settle_overtaken_consults(
                state,
                &task.id,
                &["decompose", "route", "smart_route", "gate", "title", "triage"],
                "the task is cancelled",
                now,
            );
            crate::runtime::delegation::on_task_settled(state, &task.id, now);
        }
        TaskStatus::PausedUser => settle_overtaken_consults(
            state,
            &task.id,
            &["decompose", "route", "smart_route", "triage"],
            "the task is paused_user",
            now,
        ),
        _ => {}
    }

    let text = match res.status {
        TaskStatus::Cancelled => "Task cancelled",
        _ => "Task paused",
    };
    if let Ok(mid) = append_task_message(
        &state.db,
        &task.id,
        "system",
        text,
        None,
        Some("cancelled"),
        reason.as_deref(),
        now,
    ) {
        anchor_thread_message(state, &task.id, mid);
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

fn rpc_task_resume(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task_id(state, id)?;
    let now = now_ms();
    crate::runtime::turn_handler::close_ended_sessions_for_task(state, &task.id, now);
    let updated = resume_task(&state.db, &task.id, now).map_err(err_str)?;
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
        &["decompose", "route", "smart_route", "gate", "title", "triage"],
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

fn attachment_ids_has_folder(state: &RpcState, attachment_ids: &[String]) -> bool {
    if attachment_ids.is_empty() {
        return false;
    }
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select kind from attachments where id = ?")?;
            for id in attachment_ids {
                let mut rows = stmt.query((id,))?;
                if let Some(r) = rows.next()? {
                    let kind: String = r.get(0)?;
                    if kind == "folder" {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        })
        .unwrap_or(false)
}

pub(crate) struct LiveRunSession {
    pub(crate) run_id: String,
    pub(crate) session_id: String,
    pub(crate) adapter_id: String,
}

pub(crate) fn latest_open_run_and_session(state: &RpcState, task_id: &str) -> Option<LiveRunSession> {
    let candidates: Vec<(String, String, Option<String>)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, session_id, adapter_id
                   from runs
                  where task_id = ? and ended_at is null and session_id is not null
                  order by started_at desc",
            )?;
            let mut rows = stmt.query((task_id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ));
            }
            Ok(out)
        })
        .unwrap_or_default();

    for (run_id, session_id, db_adapter_id) in candidates {
        if let Some(sess) = state.sessions.get(&session_id) {
            if sess.state == warmstart_runner::SessionState::Live {
                let adapter_id = db_adapter_id
                    .filter(|s| !s.is_empty())
                    .unwrap_or(sess.adapter_id);
                return Some(LiveRunSession {
                    run_id,
                    session_id,
                    adapter_id,
                });
            }
        }
    }
    None
}

struct QueuedFollowup {
    id: i64,
    text: String,
    attachments: Vec<FollowupAttachment>,
}

struct FollowupAttachment {
    kind: String,
    media_type: String,
    file: String,
    bytes: i64,
    width: Option<i64>,
    height: Option<i64>,
}

fn format_followup_attachment(a: &FollowupAttachment) -> String {
    if a.kind == "folder" {
        return format!("{} (folder)", a.file);
    }
    let size = match (a.width, a.height) {
        (Some(w), Some(h)) => format!(", {w}\u{00d7}{h}"),
        _ => String::new(),
    };
    let bytes = if a.bytes >= 1024 * 1024 {
        format!("{:.1} MB", a.bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{} KB", (a.bytes as f64 / 1024.0).round() as i64)
    };
    format!("{} ({}{size}, {bytes})", a.file, a.media_type)
}

fn load_attachments_for_messages(
    state: &RpcState,
    msg_ids: &[i64],
) -> HashMap<i64, Vec<FollowupAttachment>> {
    if msg_ids.is_empty() {
        return HashMap::new();
    }
    state
        .db
        .read(|conn| {
            let mut map: HashMap<i64, Vec<FollowupAttachment>> = HashMap::new();
            let mut stmt = conn.prepare(
                "select kind, media_type, file, bytes, width, height
                   from attachments
                  where message_id = ?
                  order by created_at asc",
            )?;
            for mid in msg_ids {
                let mut rows = stmt.query((*mid,))?;
                while let Some(r) = rows.next()? {
                    map.entry(*mid).or_default().push(FollowupAttachment {
                        kind: r.get(0)?,
                        media_type: r.get(1)?,
                        file: r.get(2)?,
                        bytes: r.get(3)?,
                        width: r.get(4)?,
                        height: r.get(5)?,
                    });
                }
            }
            Ok(map)
        })
        .unwrap_or_default()
}

fn load_queued_human_followups(state: &RpcState, task_id: &str) -> Vec<QueuedFollowup> {
    let rows: Vec<(i64, String)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, text
                   from task_messages
                  where task_id = ? and role = 'human' and queued = 1 and delivered_at is null
                  order by coalesce(sort_order, id) asc, id asc",
            )?;
            let mut out = Vec::new();
            let mut qrows = stmt.query((task_id,))?;
            while let Some(r) = qrows.next()? {
                out.push((r.get(0)?, r.get(1)?));
            }
            Ok(out)
        })
        .unwrap_or_default();
    let ids: Vec<i64> = rows.iter().map(|(id, _)| *id).collect();
    let mut att_map = load_attachments_for_messages(state, &ids);
    rows.into_iter()
        .map(|(id, text)| QueuedFollowup {
            id,
            text,
            attachments: att_map.remove(&id).unwrap_or_default(),
        })
        .collect()
}

fn mark_message_queued_db(state: &RpcState, msg_id: i64) {
    let _ = state.db.write(|tx| {
        tx.execute(
            "update task_messages set queued = 1 where id = ? and delivered_at is null",
            (msg_id,),
        )?;
        Ok(())
    });
}

fn rpc_task_message(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let text = req_str(params, "text")?;
    if text.trim().is_empty() {
        return Err("message text cannot be empty".to_string());
    }
    let delivery = match opt_str(params, "delivery") {
        None | Some("send") => "send",
        Some("queue") => "queue",
        Some(other) => {
            return Err(format!(
                "invalid delivery '{other}'; expected 'send' or 'queue'"
            ))
        }
    };
    let command_event: Option<&str> = match opt_str(params, "command") {
        Some("delegate") => Some("command.delegate"),
        _ => None,
    };
    let task = resolve_task_id(state, id)?;
    let now = now_ms();

    let attachment_ids: Vec<String> = params
        .and_then(|p| p.get("attachmentIds"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let has_folder = attachment_ids_has_folder(state, &attachment_ids);
    let current = parse_status(&task.status).map_err(err_str)?;
    let active_turn = matches!(
        current,
        TaskStatus::Running | TaskStatus::Assigned | TaskStatus::Cancelling
    );

    if delivery == "queue" {
        let msg_id = append_task_message_queued(
            &state.db,
            &task.id,
            "human",
            text,
            None,
            command_event,
            None,
            active_turn,
            now,
        )
        .map_err(err_str)?;
        if !attachment_ids.is_empty() {
            bind_attachments_to_message(state, &task.id, msg_id, &attachment_ids)?;
        }
        if !active_turn {
            anchor_thread_message(state, &task.id, msg_id);
        }
        if active_turn {
            let out = task_to_json(state, &task);
            state.broadcast(&json!({ "type": "task.changed", "task": out }));
            return Ok(json!({
                "ok": true,
                "outcome": "queued",
                "task": out,
            }));
        }
        // A thread reply while a debate verdict question is parked resolves the verdict instead of
    // dropping back into organizer arbitration with verdict = null.
    if current == TaskStatus::AwaitingHuman && task.kind == "debate" {
        let open_debate_q: Option<String> = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select id from questions
                      where task_id = ? and origin = 'debate' and answered_at is null
                      order by asked_at desc limit 1",
                )?;
                let mut rows = stmt.query((&task.id,))?;
                Ok(rows.next()?.map(|r| r.get::<_, String>(0)).transpose()?)
            })
            .ok()
            .flatten();
        if let Some(qid) = open_debate_q {
            let verdict =
                crate::runtime::debate::verdict_from_answer(&[], Some(text)).unwrap_or("discuss");
            let answer_json = json!({ "optionIds": [verdict], "text": text }).to_string();
            let _ = state.db.write(|tx| {
                tx.execute(
                    "update questions set answered_at = ?, answer_json = ?, answered_by = 'human'
                      where id = ? and answered_at is null",
                    (now, &answer_json, &qid),
                )?;
                Ok(())
            });
            if let Ok(Some(q_rec)) = warmstart_workflow::questions::get_question(&state.db, &qid) {
                let q_val = super::workflow::question_record_to_json(&q_rec);
                state.broadcast(&json!({ "type": "question.answered", "question": q_val }));
            }
            crate::runtime::debate::apply_debate_verdict(
                state,
                &task.id,
                verdict,
                Some(text),
                now,
            )?;
            let fresh = state.db.get_task(&task.id).map_err(err_str)?.unwrap_or(task);
            let out = task_to_json(state, &fresh);
            let outcome = if matches!(verdict, "complete" | "stop") {
                "recorded"
            } else {
                "requeued"
            };
            return Ok(json!({
                "ok": true,
                "outcome": outcome,
                "task": out,
            }));
        }
    }

    let (outcome, updated) = requeue_resting_for_message(state, task, current, now)?;
        let out = task_to_json(state, &updated);
        state.broadcast(&json!({ "type": "task.changed", "task": out }));
        return Ok(json!({
            "ok": true,
            "outcome": outcome,
            "task": out,
        }));
    }

    if active_turn {
        use warmstart_adapters::capabilities::{ImageInput, PromptDuringTurn, StreamPrompts};

        let live = latest_open_run_and_session(state, &task.id);
        let live_info = live
            .as_ref()
            .and_then(|l| state.adapters.get(&l.adapter_id).ok().map(|ad| (l, ad)));

        // Case 1: Steerable / conversation live session (non-queued promptDuringTurn, no new folder grant).
        if !has_folder {
            if let Some((l, ad)) = live_info.as_ref() {
                let caps = &ad.info().capabilities;
                if caps.stream_prompts.value == StreamPrompts::Conversation
                    && caps.prompt_during_turn.value != PromptDuringTurn::Queued
                {
                    let msg_id = append_task_message(
                        &state.db, &task.id, "human", text, None, command_event, None, now,
                    )
                    .map_err(err_str)?;
                    if !attachment_ids.is_empty() {
                        bind_attachments_to_message(state, &task.id, msg_id, &attachment_ids)?;
                    }
                    anchor_thread_message(state, &task.id, msg_id);

                    let queued = load_queued_human_followups(state, &task.id);
                    let to_drain: Vec<QueuedFollowup> = if queued
                        .iter()
                        .any(|m| m.attachments.iter().any(|a| a.kind == "folder"))
                    {
                        Vec::new()
                    } else {
                        queued.into_iter().filter(|m| m.id != msg_id).collect()
                    };
                    let current_atts = load_attachments_for_messages(state, &[msg_id])
                        .remove(&msg_id)
                        .unwrap_or_default();
                    let mut parts: Vec<String> = Vec::new();
                    for q in &to_drain {
                        let named: Vec<String> =
                            q.attachments.iter().map(format_followup_attachment).collect();
                        let part = if named.is_empty() {
                            q.text.clone()
                        } else if q.text.is_empty() {
                            named.join("\n")
                        } else {
                            format!("{}\n{}", q.text, named.join("\n"))
                        };
                        if !part.is_empty() {
                            parts.push(part);
                        }
                    }
                    let cur_named: Vec<String> =
                        current_atts.iter().map(format_followup_attachment).collect();
                    let cur_raw = if command_event == Some("command.delegate") {
                        crate::runtime::prompt_dispatch::delegate_command_prompt(
                            text,
                            crate::runtime::prompt_dispatch::PromptToolCaps::from_adapter(
                                ad.info(),
                            ),
                        )
                    } else {
                        text.to_string()
                    };
                    let cur_part = if cur_named.is_empty() {
                        cur_raw
                    } else if cur_raw.is_empty() {
                        cur_named.join("\n")
                    } else {
                        format!("{cur_raw}\n{}", cur_named.join("\n"))
                    };
                    if !cur_part.is_empty() {
                        parts.push(cur_part);
                    }
                    let payload_text = parts.join("\n\n");

                    let inline_images: Vec<warmstart_adapters::InlineImage> =
                        if caps.image_input.value == ImageInput::Inline {
                            let mut imgs = Vec::new();
                            for att in to_drain
                                .iter()
                                .flat_map(|q| q.attachments.iter())
                                .chain(current_atts.iter())
                            {
                                if att.kind == "image" {
                                    let p = crate::runtime::prompt_dispatch::resolve_attachment_path(
                                        state, &task.id, &att.file,
                                    );
                                    if let Ok(bytes) = std::fs::read(&p) {
                                        imgs.push(warmstart_adapters::InlineImage {
                                            media_type: att.media_type.clone(),
                                            bytes,
                                        });
                                    }
                                }
                            }
                            imgs
                        } else {
                            Vec::new()
                        };

                    let encoded = format!(
                        "{}\n",
                        ad.encode_stream_prompt(&payload_text, &inline_images)
                    );
                    if state
                        .sessions
                        .write_input(&l.session_id, encoded.as_bytes())
                        .is_ok()
                    {
                        let mut delivered_ids: Vec<i64> = to_drain.iter().map(|q| q.id).collect();
                        delivered_ids.push(msg_id);
                        if let Ok(anchored) =
                            mark_messages_delivered(&state.db, &delivered_ids, now)
                        {
                            for (tid, mid) in anchored {
                                anchor_thread_message(state, &tid, mid);
                            }
                        }
                        let out = task_to_json(state, &task);
                        state.broadcast(&json!({ "type": "task.changed", "task": out }));
                        return Ok(json!({
                            "ok": true,
                            "outcome": "delivered",
                            "task": out,
                        }));
                    }

                    mark_message_queued_db(state, msg_id);
                    let out = task_to_json(state, &task);
                    state.broadcast(&json!({ "type": "task.changed", "task": out }));
                    return Ok(json!({
                        "ok": true,
                        "outcome": "queued",
                        "task": out,
                    }));
                }
            }
        }

        // Case 2: Running task whose CLI queues prompts mid-turn or needs a new folder grant (--add-dir).
        if current == TaskStatus::Running {
            if let Some((l, ad)) = live_info.as_ref() {
                let caps = &ad.info().capabilities;
                if caps.prompt_during_turn.value == PromptDuringTurn::Queued || has_folder {
                    let msg_id = append_task_message(
                        &state.db, &task.id, "human", text, None, command_event, None, now,
                    )
                    .map_err(err_str)?;
                    if !attachment_ids.is_empty() {
                        bind_attachments_to_message(state, &task.id, msg_id, &attachment_ids)?;
                    }
                    anchor_thread_message(state, &task.id, msg_id);

                    let mut latest = task;
                    if state.runtime_tracker.mark_restarting_for_reply(&latest.id) {
                        let detail = format!(
                            "{} reads input one turn at a time and cannot steer mid-turn, \
                             so the active turn was paused to resume the same conversation with your reply.",
                            ad.info().label
                        );
                        if let Ok(sys_id) = append_task_message(
                            &state.db,
                            &latest.id,
                            "system",
                            "Paused current turn to deliver your reply \u{2014} resuming the same conversation",
                            Some(&l.run_id),
                            None,
                            Some(&detail),
                            now,
                        ) {
                            anchor_thread_message(state, &latest.id, sys_id);
                        }
                        latest = set_status(
                            &state.db,
                            &latest.id,
                            TaskStatus::Cancelling,
                            StatusExtra {
                                hold_reason: Some(Some(
                                    "Pausing current turn to deliver your reply".to_string(),
                                )),
                                ..Default::default()
                            },
                            now,
                        )
                        .map_err(err_str)?;
                        let out = task_to_json(state, &latest);
                        state.broadcast(&json!({ "type": "task.changed", "task": out }));

                        if !state.sessions.close_session(&l.session_id) {
                            let _ = state.runtime_tracker.take_restarting_for_reply(&latest.id);
                            crate::runtime::turn_handler::close_run_row_with_note(
                                state,
                                &l.run_id,
                                "terminated",
                                Some(crate::runtime::turn_handler::PAUSED_FOR_REPLY_NOTE),
                                now,
                            );
                            latest = set_status(
                                &state.db,
                                &latest.id,
                                TaskStatus::Ready,
                                StatusExtra {
                                    assignee: Some(None),
                                    hold_reason: Some(None),
                                    ..Default::default()
                                },
                                now,
                            )
                            .map_err(err_str)?;
                            let _ = admit(&state.db, &latest.id, now);
                            latest = state
                                .db
                                .get_task(&latest.id)
                                .map_err(err_str)?
                                .unwrap_or(latest);
                            let ready_out = task_to_json(state, &latest);
                            state.broadcast(&json!({ "type": "task.changed", "task": ready_out }));
                            if latest.status == "ready" {
                                state.nudge_scheduler();
                            }
                            return Ok(json!({
                                "ok": true,
                                "outcome": "queued",
                                "task": ready_out,
                            }));
                        }
                        return Ok(json!({
                            "ok": true,
                            "outcome": "queued",
                            "task": out,
                        }));
                    }

                    let out = task_to_json(state, &latest);
                    state.broadcast(&json!({ "type": "task.changed", "task": out }));
                    return Ok(json!({
                        "ok": true,
                        "outcome": "queued",
                        "task": out,
                    }));
                }
            }
        }

        // Case 3: One-shot (`streamPrompts: 'once'`) or no steerable live session — queue cleanly
        // without advancing the peephole anchor so the active thinking bubble stays intact.
        let msg_id = append_task_message_queued(
            &state.db, &task.id, "human", text, None, command_event, None, true, now,
        )
        .map_err(err_str)?;
        if !attachment_ids.is_empty() {
            bind_attachments_to_message(state, &task.id, msg_id, &attachment_ids)?;
        }
        let out = task_to_json(state, &task);
        state.broadcast(&json!({ "type": "task.changed", "task": out }));
        return Ok(json!({
            "ok": true,
            "outcome": "queued",
            "task": out,
        }));
    }

    // Record the person's own message verbatim (never add a restating system line).
    let msg_id = append_task_message(&state.db, &task.id, "human", text, None, command_event, None, now)
        .map_err(err_str)?;
    if !attachment_ids.is_empty() {
        bind_attachments_to_message(state, &task.id, msg_id, &attachment_ids)?;
    }
    anchor_thread_message(state, &task.id, msg_id);

    // A thread reply while a debate verdict question is parked resolves the verdict instead of
    // dropping back into organizer arbitration with verdict = null.
    if current == TaskStatus::AwaitingHuman && task.kind == "debate" {
        let open_debate_q: Option<String> = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select id from questions
                      where task_id = ? and origin = 'debate' and answered_at is null
                      order by asked_at desc limit 1",
                )?;
                let mut rows = stmt.query((&task.id,))?;
                Ok(rows.next()?.map(|r| r.get::<_, String>(0)).transpose()?)
            })
            .ok()
            .flatten();
        if let Some(qid) = open_debate_q {
            let verdict =
                crate::runtime::debate::verdict_from_answer(&[], Some(text)).unwrap_or("discuss");
            let answer_json = json!({ "optionIds": [verdict], "text": text }).to_string();
            let _ = state.db.write(|tx| {
                tx.execute(
                    "update questions set answered_at = ?, answer_json = ?, answered_by = 'human'
                      where id = ? and answered_at is null",
                    (now, &answer_json, &qid),
                )?;
                Ok(())
            });
            if let Ok(Some(q_rec)) = warmstart_workflow::questions::get_question(&state.db, &qid) {
                let q_val = super::workflow::question_record_to_json(&q_rec);
                state.broadcast(&json!({ "type": "question.answered", "question": q_val }));
            }
            crate::runtime::debate::apply_debate_verdict(
                state,
                &task.id,
                verdict,
                Some(text),
                now,
            )?;
            let fresh = state.db.get_task(&task.id).map_err(err_str)?.unwrap_or(task);
            let out = task_to_json(state, &fresh);
            let outcome = if matches!(verdict, "complete" | "stop") {
                "recorded"
            } else {
                "requeued"
            };
            return Ok(json!({
                "ok": true,
                "outcome": outcome,
                "task": out,
            }));
        }
    }

    let (outcome, updated) = requeue_resting_for_message(state, task, current, now)?;
    let out = task_to_json(state, &updated);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    Ok(json!({
        "ok": true,
        "outcome": outcome,
        "task": out,
    }))
}

fn requeue_resting_for_message(
    state: &RpcState,
    task: Task,
    current: TaskStatus,
    now: i64,
) -> Result<(&'static str, Task), String> {
    match current {
        TaskStatus::PausedUser
        | TaskStatus::Cancelled
        | TaskStatus::PausedQuota
        | TaskStatus::Failed
        | TaskStatus::AwaitingHuman => {
            crate::runtime::turn_handler::close_ended_sessions_for_task(state, &task.id, now);
            let next = resume_task(&state.db, &task.id, now).map_err(err_str)?;
            state.nudge_scheduler();
            Ok(("requeued", next))
        }
        TaskStatus::Completed | TaskStatus::LandingQueued => {
            crate::runtime::turn_handler::close_ended_sessions_for_task(state, &task.id, now);
            let deps_before = crate::runtime::auto_land::dependent_statuses_for(state, &task.id);
            let mut next = set_status(
                &state.db,
                &task.id,
                TaskStatus::Ready,
                StatusExtra {
                    assignee: Some(None),
                    hold_reason: Some(None),
                    hold_until: Some(None),
                    ..Default::default()
                },
                now,
            )
            .map_err(err_str)?;
            admit(&state.db, &task.id, now).map_err(err_str)?;
            next = state.db.get_task(&task.id).map_err(err_str)?.unwrap_or(next);
            crate::runtime::auto_land::broadcast_changed_dependents(state, &deps_before);
            if next.status == "ready" {
                state.nudge_scheduler();
            }
            Ok(("requeued", next))
        }
        _ => Ok(("queued", task)),
    }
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
        &["decompose", "route", "smart_route", "gate", "title", "triage"],
        "the task is completed",
        now,
    );
    crate::runtime::delegation::on_task_settled(state, &task.id, now);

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

    let usd = super::tasks_ext::price_tokens_usd(state, opt_str(params, "workerId"), None, tokens);
    let usd_confidence = if usd.is_some() { confidence } else { "none" };
    Ok(json!({
        "taskId": task.id,
        "tokens": tokens,
        "pricedTokens": tokens,
        "usd": usd,
        "usdConfidence": usd_confidence,
        "confidence": confidence,
        "basis": basis,
        "factor": 1.0,
        "assumed": true,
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

struct DiffSpec {
    spec: String,
    is_root: bool,
}

struct ResolvedTaskDiff {
    base: Option<String>,
    head: String,
    from: &'static str,
    separate_commits: usize,
    specs: Vec<DiffSpec>,
}

fn task_landing_target_name(state: &RpcState, task: &Task) -> String {
    if let Some(t) = task.landing_target.as_deref() {
        let trimmed = t.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(pid) = task.project_id.as_deref() {
        if let Ok(Some(p)) = state.db.get_project(pid) {
            let cfg: Value = serde_json::from_str(&p.config_json).unwrap_or_else(|_| json!({}));
            if let Some(t) = cfg
                .get("landing")
                .and_then(|l| l.get("target"))
                .and_then(Value::as_str)
            {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
    }
    "main".to_string()
}

fn is_git_ancestor(root: &Path, ancestor: &str, descendant: &str) -> bool {
    git(root, &["merge-base", "--is-ancestor", ancestor, descendant]).is_ok()
}

fn resolve_task_diff_range(
    state: &RpcState,
    task: &Task,
    root_path: &Path,
) -> Result<ResolvedTaskDiff, String> {
    let target = task_landing_target_name(state, task);
    let trunk_sha = super::tasks_ext::try_git_text(
        root_path,
        &["rev-parse", "--verify", "--quiet", &format!("{target}^{{commit}}")],
    )
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty());

    // Level 1: recorded commits in task_commits.
    let recorded = super::tasks_ext::task_commit_shas(state, &task.id).unwrap_or_default();
    if !recorded.is_empty() {
        let mut reachable = Vec::new();
        for sha in &recorded {
            let Some(resolved) = super::tasks_ext::try_git_text(
                root_path,
                &["rev-parse", "--verify", "--quiet", &format!("{sha}^{{commit}}")],
            )
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()) else {
                continue;
            };
            if trunk_sha
                .as_deref()
                .is_some_and(|t| is_git_ancestor(root_path, &resolved, t))
            {
                reachable.push(resolved);
            }
        }
        if !reachable.is_empty() && reachable.len() == recorded.len() {
            let oldest = reachable[0].clone();
            let head = reachable[reachable.len() - 1].clone();
            let base = super::tasks_ext::try_git_text(
                root_path,
                &["rev-parse", "--verify", "--quiet", &format!("{oldest}^{{commit}}^")],
            )
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
            if reachable.len() == 1 {
                let spec = if base.is_some() {
                    DiffSpec {
                        spec: format!("{head}^!"),
                        is_root: false,
                    }
                } else {
                    DiffSpec {
                        spec: head.clone(),
                        is_root: true,
                    }
                };
                return Ok(ResolvedTaskDiff {
                    base,
                    head,
                    from: "commits",
                    separate_commits: 0,
                    specs: vec![spec],
                });
            }
            if let Some(ref b) = base {
                let range_shas: Vec<String> = super::tasks_ext::try_git_text(
                    root_path,
                    &["rev-list", "--reverse", &format!("{b}..{head}")],
                )
                .map(|s| s.lines().map(|l| l.trim().to_string()).collect())
                .unwrap_or_default();
                if range_shas == reachable {
                    let spec = format!("{b}..{head}");
                    return Ok(ResolvedTaskDiff {
                        base,
                        head,
                        from: "commits",
                        separate_commits: 0,
                        specs: vec![DiffSpec {
                            spec,
                            is_root: false,
                        }],
                    });
                }
            }
            let separate_commits = reachable.len();
            let specs = reachable
                .into_iter()
                .map(|sha| {
                    let has_parent = super::tasks_ext::try_git_text(
                        root_path,
                        &["rev-parse", "--verify", "--quiet", &format!("{sha}^{{commit}}^")],
                    )
                    .is_some();
                    if has_parent {
                        DiffSpec {
                            spec: format!("{sha}^!"),
                            is_root: false,
                        }
                    } else {
                        DiffSpec {
                            spec: sha,
                            is_root: true,
                        }
                    }
                })
                .collect();
            return Ok(ResolvedTaskDiff {
                base,
                head,
                from: "commits",
                separate_commits,
                specs,
            });
        }
    }

    // Level 2: landed_base_sha..landed_head_sha.
    if let (Some(raw_base), Some(raw_head)) = (
        task.landed_base_sha.as_deref(),
        task.landed_head_sha.as_deref(),
    ) {
        let base = super::tasks_ext::try_git_text(
            root_path,
            &["rev-parse", "--verify", "--quiet", &format!("{raw_base}^{{commit}}")],
        )
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
        let head = super::tasks_ext::try_git_text(
            root_path,
            &["rev-parse", "--verify", "--quiet", &format!("{raw_head}^{{commit}}")],
        )
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
        if let (Some(b), Some(h)) = (base, head) {
            if is_git_ancestor(root_path, &b, &h)
                && trunk_sha
                    .as_deref()
                    .is_some_and(|t| is_git_ancestor(root_path, &h, t))
            {
                return Ok(ResolvedTaskDiff {
                    base: Some(b.clone()),
                    head: h.clone(),
                    from: "landed",
                    separate_commits: 0,
                    specs: vec![DiffSpec {
                        spec: format!("{b}..{h}"),
                        is_root: false,
                    }],
                });
            }
        }
    }

    if trunk_sha.is_none() {
        return Err(format!("the landing target '{target}' does not resolve"));
    }

    // Level 3: task branch still exists.
    if let Some(branch) = task.branch.as_deref() {
        if let Some(head) = super::tasks_ext::try_git_text(
            root_path,
            &["rev-parse", "--verify", "--quiet", &format!("{branch}^{{commit}}")],
        )
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        {
            if let Some(base) = super::tasks_ext::try_git_text(
                root_path,
                &["merge-base", &target, branch],
            )
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            {
                return Ok(ResolvedTaskDiff {
                    base: Some(base.clone()),
                    head: head.clone(),
                    from: "branch",
                    separate_commits: 0,
                    specs: vec![DiffSpec {
                        spec: format!("{base}..{head}"),
                        is_root: false,
                    }],
                });
            }
        }
    }

    Err("no commits or branch remain for this task to diff".to_string())
}

fn apply_pending_facts(out: &mut Value, pending: &Result<Value, String>) {
    let Some(obj) = out.as_object_mut() else {
        return;
    };
    match pending {
        Ok(p) if p.get("supported").and_then(Value::as_bool) == Some(true) => {
            let dirty = p.get("dirtyFiles").and_then(Value::as_i64).unwrap_or(0);
            let untracked = p.get("untrackedFiles").and_then(Value::as_i64).unwrap_or(0);
            let unlanded = p.get("unlandedCommits").and_then(Value::as_i64).unwrap_or(0);
            obj.insert("uncommittedFiles".to_string(), json!(dirty + untracked));
            obj.insert("unlandedCommits".to_string(), json!(unlanded));
            obj.insert("workspaceReadable".to_string(), json!(true));
            if let Some(arts) = p.get("uncommittedArtifacts").and_then(Value::as_array) {
                if !arts.is_empty() {
                    obj.insert("uncommittedArtifacts".to_string(), Value::Array(arts.clone()));
                }
            }
        }
        _ => {
            obj.insert("uncommittedFiles".to_string(), json!(0));
            obj.insert("unlandedCommits".to_string(), json!(0));
            obj.insert("workspaceReadable".to_string(), json!(false));
        }
    }
}

fn rpc_task_diff_summary(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task_id(state, id)?;
    let pending = super::tasks_ext::compute_pending_work(state, &task);
    let root = match task_project_root(state, &task) {
        Ok(r) => r,
        Err(reason) => {
            let mut out = super::tasks_ext::no_diff_summary(&reason);
            apply_pending_facts(&mut out, &pending);
            return Ok(out);
        }
    };
    let root_path = Path::new(&root);
    ensure_jj_exported(state, &task, root_path);

    let resolved = match resolve_task_diff_range(state, &task, root_path) {
        Ok(r) => r,
        Err(reason) => {
            let mut out = super::tasks_ext::no_diff_summary(&reason);
            apply_pending_facts(&mut out, &pending);
            return Ok(out);
        }
    };

    let mut combined = String::new();
    for spec in &resolved.specs {
        let out = if spec.is_root {
            git(root_path, &["show", "--numstat", "--format=", &spec.spec])
        } else {
            git(root_path, &["diff", "--numstat", &spec.spec])
        };
        let bytes = match out {
            Ok(b) => b,
            Err(err) => {
                let mut res = super::tasks_ext::no_diff_summary(&err_str(err));
                apply_pending_facts(&mut res, &pending);
                return Ok(res);
            }
        };
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&String::from_utf8_lossy(&bytes));
    }

    let (mut files, insertions, deletions, files_truncated) =
        super::tasks_ext::parse_numstat(&combined);
    files.sort_by(|a, b| {
        let a_tot = a.get("added").and_then(Value::as_i64).unwrap_or(0)
            + a.get("removed").and_then(Value::as_i64).unwrap_or(0);
        let b_tot = b.get("added").and_then(Value::as_i64).unwrap_or(0)
            + b.get("removed").and_then(Value::as_i64).unwrap_or(0);
        b_tot.cmp(&a_tot)
    });

    let mut out = json!({
        "ok": true,
        "reason": "",
        "base": resolved.base,
        "head": resolved.head,
        "from": resolved.from,
        "separateCommits": resolved.separate_commits,
        "files": files,
        "insertions": insertions,
        "deletions": deletions,
        "filesTruncated": files_truncated,
        "uncommittedFiles": 0,
        "unlandedCommits": 0,
        "workspaceReadable": false,
    });
    apply_pending_facts(&mut out, &pending);
    Ok(out)
}

fn diff_file_refusal(path: &str, reason: &str) -> Value {
    json!({
        "ok": false,
        "reason": reason,
        "path": path,
        "patch": "",
        "diff": "",
        "truncated": false,
        "bytes": 0,
    })
}

fn rpc_task_diff_file(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let rel_path = req_str(params, "path")?;
    let task = resolve_task_id(state, id)?;
    let root = match task_project_root(state, &task) {
        Ok(r) => r,
        Err(reason) => return Ok(diff_file_refusal(rel_path, &reason)),
    };
    let root_path = Path::new(&root);
    let candidate = root_path.join(rel_path);
    if !warmstart_os::within_path(root_path, &candidate) {
        return Err(format!("path '{rel_path}' escapes the project root"));
    }
    if is_internal_vcs_path(rel_path) {
        return Ok(diff_file_refusal(rel_path, "invalid file path"));
    }
    ensure_jj_exported(state, &task, root_path);

    let resolved = match resolve_task_diff_range(state, &task, root_path) {
        Ok(r) => r,
        Err(reason) => return Ok(diff_file_refusal(rel_path, &reason)),
    };

    let mut patch = String::new();
    for spec in &resolved.specs {
        let out = if spec.is_root {
            git(root_path, &["show", "--format=", &spec.spec, "--", rel_path])
        } else {
            git(root_path, &["diff", &spec.spec, "--", rel_path])
        };
        let bytes = match out {
            Ok(b) => b,
            Err(err) => return Ok(diff_file_refusal(rel_path, &err_str(err))),
        };
        let part = String::from_utf8_lossy(&bytes);
        if !part.is_empty() {
            if !patch.is_empty() && !patch.ends_with('\n') {
                patch.push('\n');
            }
            patch.push_str(&part);
        }
    }

    let mut out = super::tasks_ext::cut_patch(rel_path, &patch);
    if let Some(obj) = out.as_object_mut() {
        let p = obj.get("patch").cloned().unwrap_or_else(|| json!(""));
        obj.insert("diff".to_string(), p);
    }
    Ok(out)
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
    let unique = commits_only_on(&backend, root_path, branch, &target, &[]).map_err(err_str)?;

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

    let base_sha = super::tasks_ext::try_git_text(
        root_path,
        &["rev-parse", "--verify", "--quiet", &format!("{target}^{{commit}}")],
    )
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty());
    let branch_shas: Vec<String> = match base_sha.as_deref() {
        Some(base) => super::tasks_ext::try_git_text(
            root_path,
            &["rev-list", "--reverse", &format!("{base}..{branch}")],
        )
        .map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| super::tasks_ext::is_sha40(l))
                .map(|l| l.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default(),
        None => Vec::new(),
    };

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

    let head_sha = super::tasks_ext::try_git_text(
        root_path,
        &["rev-parse", "--verify", "--quiet", &format!("{target}^{{commit}}")],
    )
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty());

    let commit_meta: Vec<(String, Option<String>, Option<i64>)> = branch_shas
        .into_iter()
        .map(|sha| {
            let subject = super::tasks_ext::try_git_text(
                root_path,
                &["log", "-1", "--format=%s", &sha],
            )
            .map(|s| s.trim().to_string());
            let authored_at = super::tasks_ext::try_git_text(
                root_path,
                &["log", "-1", "--format=%at", &sha],
            )
            .and_then(|s| s.trim().parse::<i64>().ok())
            .map(|sec| sec * 1000);
            (sha, subject, authored_at)
        })
        .collect();

    let next_unit = task.branch_unit.unwrap_or(1) + 1;
    let next_branch = next_branch_name(&task, branch, next_unit);
    let now = now_ms();
    state
        .db
        .write(|tx| {
            for (idx, (sha, subject, authored_at)) in commit_meta.iter().enumerate() {
                tx.execute(
                    "insert or ignore into task_commits
                       (task_id, sha, subject, authored_at, target, recorded_at, source, position)
                     select ?, ?, ?, ?, ?, ?, 'landing', ?
                      where not exists (select 1 from disowned_commits d where d.task_id = ? and d.sha = ?)",
                    (
                        &task.id,
                        sha,
                        subject,
                        authored_at,
                        &target,
                        now,
                        idx as i64,
                        &task.id,
                        sha,
                    ),
                )?;
            }
            tx.execute(
                "update tasks
                    set branch_unit = ?,
                        branch = ?,
                        landed_base_sha = coalesce(?, landed_base_sha),
                        landed_head_sha = coalesce(?, landed_head_sha),
                        updated_at = ?
                  where id = ?",
                (
                    next_unit,
                    &next_branch,
                    &base_sha,
                    &head_sha,
                    now,
                    &task.id,
                ),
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

pub(crate) fn bind_attachments_to_message(
    state: &RpcState,
    task_id: &str,
    message_id: i64,
    attachment_ids: &[String],
) -> Result<(), String> {
    let pending_dir = state.data_dir.join("attachments").join("pending");
    let task_dir = state.data_dir.join("attachments").join(task_id);
    for att_id in attachment_ids {
        let row: Option<(String, String)> = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare_cached(
                    "select kind, file from attachments where id = ? and task_id is null",
                )?;
                let mut rows = stmt.query((att_id,))?;
                match rows.next()? {
                    Some(r) => Ok(Some((r.get::<_, String>(0)?, r.get::<_, String>(1)?))),
                    None => Ok(None),
                }
            })
            .map_err(err_str)?;
        let Some((kind, old_file)) = row else {
            continue;
        };
        let mut new_file = old_file.clone();
        if kind != "folder" {
            let old_path = Path::new(&old_file);
            if old_path.starts_with(&pending_dir) || old_file.contains("pending") {
                if let Some(fname) = old_path.file_name() {
                    std::fs::create_dir_all(&task_dir).map_err(err_str)?;
                    let dest = task_dir.join(fname);
                    if old_path.exists()
                        && std::fs::rename(old_path, &dest).is_err()
                    {
                        std::fs::copy(old_path, &dest).map_err(err_str)?;
                        let _ = std::fs::remove_file(old_path);
                    }
                    new_file = dest.to_string_lossy().into_owned();
                }
            }
        }
        state
            .db
            .write(|tx| {
                tx.execute(
                    "update attachments set task_id = ?, message_id = ?, file = ? where id = ?",
                    (task_id, message_id, &new_file, att_id),
                )?;
                Ok(())
            })
            .map_err(err_str)?;
    }
    Ok(())
}

fn load_task_compactions_json(state: &RpcState, task_id: &str) -> Vec<Value> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, session_id, task_id, trigger, reason, pre_tokens, post_tokens,
                        duration_ms, asked_at, landed_at, ts
                   from compactions
                  where task_id = ?1
                     or session_id in (select distinct session_id from runs where task_id = ?1 and session_id is not null)
                  order by ts desc, id desc",
            )?;
            let mut rows = stmt.query((task_id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(json!({
                    "id": r.get::<_, i64>(0)?,
                    "sessionId": r.get::<_, String>(1)?,
                    "taskId": r.get::<_, Option<String>>(2)?,
                    "trigger": r.get::<_, String>(3)?,
                    "reason": r.get::<_, Option<String>>(4)?,
                    "preTokens": r.get::<_, Option<i64>>(5)?,
                    "postTokens": r.get::<_, Option<i64>>(6)?,
                    "durationMs": r.get::<_, Option<i64>>(7)?,
                    "askedAt": r.get::<_, Option<i64>>(8)?,
                    "landedAt": r.get::<_, Option<i64>>(9)?,
                    "ts": r.get::<_, i64>(10)?,
                }));
            }
            Ok(out)
        })
        .unwrap_or_default()
}

#[derive(Default)]
struct TaskHydrationRow {
    depends_on: Vec<String>,
    ran_on: Option<String>,
    ran_model: Option<String>,
    ran_effort: Option<String>,
    quality_manual_count: i64,
    current_epoch_num: Option<i64>,
}

#[derive(Default)]
pub(crate) struct TaskHydration {
    rows: HashMap<String, TaskHydrationRow>,
    timings: TaskTimings,
    live_activity: std::collections::BTreeMap<String, i64>,
}

const BULK_JSON_EACH_LIMIT: usize = 200;

/// Bulk-load per-task derived fields, reusing timings when the page already sorted by them.
fn load_task_hydration(
    state: &RpcState,
    task_ids: &[&str],
    timings: Option<TaskTimings>,
) -> TaskHydration {
    let mut hydration = TaskHydration {
        rows: HashMap::new(),
        timings: timings.unwrap_or_else(|| timing_for_tasks(state, task_ids, now_ms())),
        live_activity: std::collections::BTreeMap::new(),
    };
    if task_ids.is_empty() {
        return hydration;
    }
    hydration.live_activity = state.sessions.peephole.last_activity_timestamps();

    let use_filter = task_ids.len() <= BULK_JSON_EACH_LIMIT;
    let id_set: HashSet<&str> = task_ids.iter().copied().collect();
    let ids_json = if use_filter {
        serde_json::to_string(task_ids).unwrap_or_else(|_| "[]".to_string())
    } else {
        String::new()
    };

    let _ = state.db.read(|conn| {
        // 1. Dependencies ordered by `depends_on asc`.
        if use_filter {
            let mut stmt = conn.prepare(
                "select task_id, depends_on
                   from task_deps
                  where task_id in (select value from json_each(?1))
                  order by task_id, depends_on asc",
            )?;
            let mut rows = stmt.query((&ids_json,))?;
            while let Some(r) = rows.next()? {
                let tid = warmstart_db::row_str(r, 0)?;
                let dep: String = r.get(1)?;
                hydration
                    .rows
                    .entry(tid.to_owned())
                    .or_default()
                    .depends_on
                    .push(dep);
            }
        } else {
            let mut stmt = conn.prepare(
                "select task_id, depends_on
                   from task_deps
                  order by task_id, depends_on asc",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let tid = warmstart_db::row_str(r, 0)?;
                if !id_set.contains(tid) {
                    continue;
                }
                let dep: String = r.get(1)?;
                if let Some(entry) = hydration.rows.get_mut(tid) {
                    entry.depends_on.push(dep);
                } else {
                    let mut entry = TaskHydrationRow::default();
                    entry.depends_on.push(dep);
                    hydration.rows.insert(tid.to_owned(), entry);
                }
            }
        }

        // 2. Latest run metadata per task (`ran_on`, `ran_model`, `ran_effort`).
        // Compute max(started_at) on `runs` first (index `runs_task`) and join `sessions` only for winners.
        // Ordering by `r.rowid asc` gives deterministic latest-rowid tie-breaking on equal `started_at`.
        if use_filter {
            let mut stmt = conn.prepare(
                "select r.task_id, r.worker_id, r.model, s.effort
                   from (
                         select task_id, max(started_at) as max_started_at
                           from runs
                          where task_id in (select value from json_each(?1))
                          group by task_id
                        ) m
                   join runs r on r.task_id = m.task_id and r.started_at = m.max_started_at
              left join sessions s on s.id = r.session_id
                  order by r.rowid asc",
            )?;
            let mut rows = stmt.query((&ids_json,))?;
            while let Some(r) = rows.next()? {
                let tid = warmstart_db::row_str(r, 0)?;
                let entry = hydration.rows.entry(tid.to_owned()).or_default();
                let ran_model: Option<String> = r.get(2)?;
                let ran_effort = if warmstart_core::orchestrator::is_orchestrator_model_id(
                    ran_model.as_deref(),
                ) {
                    None
                } else {
                    r.get(3)?
                };
                entry.ran_on = r.get(1)?;
                entry.ran_model = ran_model;
                entry.ran_effort = ran_effort;
            }
        } else {
            let mut stmt = conn.prepare(
                "select r.task_id, r.worker_id, r.model, s.effort
                   from (
                         select task_id, max(started_at) as max_started_at
                           from runs
                          where task_id is not null
                          group by task_id
                        ) m
                   join runs r on r.task_id = m.task_id and r.started_at = m.max_started_at
              left join sessions s on s.id = r.session_id
                  order by r.rowid asc",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let tid = warmstart_db::row_str(r, 0)?;
                if !id_set.contains(tid) {
                    continue;
                }
                let entry = if let Some(e) = hydration.rows.get_mut(tid) {
                    e
                } else {
                    hydration.rows.entry(tid.to_owned()).or_default()
                };
                let ran_model: Option<String> = r.get(2)?;
                let ran_effort = if warmstart_core::orchestrator::is_orchestrator_model_id(
                    ran_model.as_deref(),
                ) {
                    None
                } else {
                    r.get(3)?
                };
                entry.ran_on = r.get(1)?;
                entry.ran_model = ran_model;
                entry.ran_effort = ran_effort;
            }
        }

        // 3. Manual review counts per task.
        if use_filter {
            let mut stmt = conn.prepare(
                "select task_id, count(*)
                   from manual_reviews
                  where task_id in (select value from json_each(?1))
                  group by task_id",
            )?;
            let mut rows = stmt.query((&ids_json,))?;
            while let Some(r) = rows.next()? {
                let tid = warmstart_db::row_str(r, 0)?;
                let entry = hydration.rows.entry(tid.to_owned()).or_default();
                entry.quality_manual_count = r.get(1)?;
            }
        } else {
            let mut stmt = conn.prepare(
                "select task_id, count(*)
                   from manual_reviews
                  group by task_id",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let tid = warmstart_db::row_str(r, 0)?;
                if !id_set.contains(tid) {
                    continue;
                }
                let entry = hydration.rows.entry(tid.to_owned()).or_default();
                entry.quality_manual_count = r.get(1)?;
            }
        }

        // 4. Current epoch number per task.
        if use_filter {
            let mut stmt = conn.prepare(
                "select task_id, max(epoch_num)
                   from task_epochs
                  where task_id in (select value from json_each(?1))
                  group by task_id",
            )?;
            let mut rows = stmt.query((&ids_json,))?;
            while let Some(r) = rows.next()? {
                let tid = warmstart_db::row_str(r, 0)?;
                let entry = hydration.rows.entry(tid.to_owned()).or_default();
                entry.current_epoch_num = r.get(1)?;
            }
        } else {
            let mut stmt = conn.prepare(
                "select task_id, max(epoch_num) from task_epochs group by task_id",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let tid = warmstart_db::row_str(r, 0)?;
                if !id_set.contains(tid) {
                    continue;
                }
                let entry = hydration.rows.entry(tid.to_owned()).or_default();
                entry.current_epoch_num = r.get(1)?;
            }
        }

        Ok(())
    });

    hydration
}

pub(super) fn tasks_to_json_with_prices(
    state: &RpcState,
    tasks: &[Task],
    prices: &crate::pricing::PricingSnapshot,
    timings: Option<TaskTimings>,
) -> Vec<Value> {
    if tasks.is_empty() {
        return Vec::new();
    }
    let ids: Vec<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
    let hydration = load_task_hydration(state, &ids, timings);
    tasks
        .iter()
        .map(|t| task_to_json_with(state, t, prices, &hydration))
        .collect()
}

pub(crate) fn tasks_to_json(state: &RpcState, tasks: &[Task]) -> Vec<Value> {
    if tasks.is_empty() {
        return Vec::new();
    }
    let prices = crate::pricing::snapshot(state);
    tasks_to_json_with_prices(state, tasks, &prices, None)
}

pub(crate) fn task_to_json(state: &RpcState, t: &Task) -> Value {
    let prices = crate::pricing::snapshot(state);
    let hydration = load_task_hydration(state, &[t.id.as_str()], None);
    task_to_json_with(state, t, &prices, &hydration)
}

pub(crate) fn task_to_json_with(
    state: &RpcState,
    t: &Task,
    prices: &crate::pricing::PricingSnapshot,
    hydration: &TaskHydration,
) -> Value {
    let created_by: Value =
        serde_json::from_str(&t.created_by_json).unwrap_or_else(|_| json!({ "kind": "human" }));
    let mut mandate: Value =
        serde_json::from_str(&t.mandate_json).unwrap_or_else(|_| json!({}));
    if let Some(m) = mandate.as_object_mut() {
        m.entry("allowed").or_insert_with(|| {
            json!(["read", "write", "commit", "push", "spawn_tasks", "land"])
        });
        m.entry("projectIds").or_insert_with(|| json!("creator"));
        m.entry("maxLineageDepth").or_insert_with(|| json!(3));
        m.entry("maxChildren").or_insert_with(|| json!(5));
    }
    let mut budget: Value = serde_json::from_str(&t.budget_json).unwrap_or_else(|_| json!({}));
    if let Some(b) = budget.as_object_mut() {
        b.entry("grantedTokens").or_insert_with(|| json!(0));
        b.entry("spentTokens").or_insert_with(|| json!(0));
        match prices.price_for_task(&t.id) {
            Some(price) => {
                b.insert("spentUsd".to_string(), json!(price.usd));
                b.insert("spentUsdEstimated".to_string(), json!(price.estimated));
                b.insert("spentUsdPartial".to_string(), json!(price.partial));
                b.insert("spentOverageUsd".to_string(), json!(price.overage_usd));
                b.insert("spentListUsd".to_string(), json!(price.list_usd));
            }
            None => {
                b.insert("spentUsd".to_string(), Value::Null);
                b.insert("spentUsdEstimated".to_string(), json!(false));
                b.insert("spentUsdPartial".to_string(), json!(false));
                b.insert("spentOverageUsd".to_string(), Value::Null);
                b.insert("spentListUsd".to_string(), Value::Null);
            }
        }
    }
    let requires: Value = serde_json::from_str(&t.requires_json).unwrap_or_else(|_| json!([]));
    let constraints: Value =
        serde_json::from_str(&t.constraints_json).unwrap_or_else(|_| json!({}));
    let cancel: Value = t
        .cancel_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .map(|val| {
            if let Some(obj) = val.as_object() {
                if obj.contains_key("requestedBy") {
                    val
                } else {
                    json!({
                        "requestedBy": obj.get("by").cloned().unwrap_or_else(|| json!("human")),
                        "requestedAt": obj.get("at").cloned().unwrap_or_else(|| json!(t.updated_at)),
                        "reason": obj.get("reason").cloned().unwrap_or(Value::Null),
                        "restingState": obj.get("restingState").cloned().unwrap_or_else(|| json!(t.status)),
                    })
                }
            } else {
                Value::Null
            }
        })
        .unwrap_or(Value::Null);
    let objective: Value = t
        .objective_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| Value::String("inherit".to_string()));
    let quota_preempt_warning: Value = t
        .quota_preempt_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let child_defaults: Value = t
        .child_defaults_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let debate: Value = t
        .debate_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);

    let (depends_on, ran_on, ran_model, ran_effort, quality_manual_count, current_epoch_num) =
        match hydration.rows.get(&t.id) {
            Some(row) => (
                row.depends_on.as_slice(),
                row.ran_on.as_deref(),
                row.ran_model.as_deref(),
                row.ran_effort.as_deref(),
                row.quality_manual_count,
                row.current_epoch_num,
            ),
            None => (&[][..], None, None, None, 0, None),
        };
    let epoch_policy: Value = t
        .epoch_policy_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);

    let status_norm = parse_status(&t.status)
        .map(status_to_str)
        .unwrap_or(t.status.as_str());

    let mut map = serde_json::Map::with_capacity(64);
    map.insert("id".to_string(), json!(t.id));
    map.insert("seq".to_string(), json!(t.seq));
    map.insert("projectId".to_string(), json!(t.project_id));
    map.insert("title".to_string(), json!(t.title));
    map.insert("titleSummary".to_string(), json!(t.title_summary));
    map.insert("kind".to_string(), json!(t.kind));
    map.insert("status".to_string(), json!(status_norm));
    map.insert("priority".to_string(), json!(t.priority));
    map.insert("createdBy".to_string(), created_by);
    map.insert("parentTaskId".to_string(), json!(t.parent_task_id));
    map.insert("lineageDepth".to_string(), json!(t.lineage_depth));
    map.insert("assignee".to_string(), json!(t.assignee));
    map.insert("assigneeHint".to_string(), json!(t.assignee_hint));
    map.insert("mandate".to_string(), mandate);
    map.insert("budget".to_string(), budget);
    map.insert("dependsOn".to_string(), json!(depends_on));
    map.insert("notBefore".to_string(), json!(t.not_before));
    map.insert("deadline".to_string(), json!(t.deadline));
    map.insert("requires".to_string(), requires);
    map.insert("constraints".to_string(), constraints);
    map.insert("verification".to_string(), json!(t.verification));
    map.insert("finishPolicy".to_string(), json!(t.finish_policy));
    map.insert("sessionSharing".to_string(), json!(t.session_sharing));
    map.insert("completionMode".to_string(), json!(t.completion_mode));
    map.insert("workspaceMode".to_string(), json!(t.workspace_mode));
    map.insert("objective".to_string(), objective);
    map.insert("autoCompact".to_string(), json!(t.auto_compact));
    map.insert("epochPolicy".to_string(), epoch_policy);
    map.insert("currentEpochNum".to_string(), json!(current_epoch_num));
    map.insert("finishAskedAt".to_string(), json!(t.finish_asked_at));
    map.insert("conflictAskedAt".to_string(), json!(t.conflict_asked_at));
    map.insert("resolveRetryAskedAt".to_string(), json!(t.resolve_retry_asked_at));
    map.insert("preemptible".to_string(), json!(t.preemptible));
    map.insert("estTokens".to_string(), json!(t.est_tokens));
    map.insert("cancel".to_string(), cancel);
    map.insert("handoffNote".to_string(), json!(t.handoff_note));
    map.insert("holdReason".to_string(), json!(t.hold_reason));
    map.insert("holdUntil".to_string(), json!(t.hold_until));
    map.insert("quotaOverrideUntil".to_string(), json!(t.quota_override_until));
    map.insert("quotaPreemptWarning".to_string(), quota_preempt_warning);
    map.insert("branch".to_string(), json!(t.branch));
    map.insert("branchUnit".to_string(), json!(t.branch_unit.unwrap_or(1)));
    map.insert("landAfterTurn".to_string(), json!(t.land_after_turn));
    map.insert("landingTarget".to_string(), json!(t.landing_target));
    map.insert("childDefaults".to_string(), child_defaults);
    map.insert("debate".to_string(), debate);
    let timing = hydration.timings.get(&t.id).copied().unwrap_or_default();
    map.insert("firstRunAt".to_string(), json!(timing.first_run_at));
    map.insert("lastRunEndedAt".to_string(), json!(timing.last_run_ended_at));
    map.insert("activeMs".to_string(), json!(timing.active_ms));
    map.insert("activeSince".to_string(), json!(timing.active_since));
    map.insert("ranOn".to_string(), json!(ran_on));
    map.insert("ranModel".to_string(), json!(ran_model));
    map.insert("ranEffort".to_string(), json!(ran_effort));
    map.insert("landedBaseSha".to_string(), json!(t.landed_base_sha));
    map.insert("landedHeadSha".to_string(), json!(t.landed_head_sha));
    map.insert("qualityReviewId".to_string(), json!(t.quality_review_id));
    map.insert("qualityScore".to_string(), json!(t.quality_review_score));
    map.insert("qualityReviewCount".to_string(), json!(t.quality_review_count));
    map.insert("qualityReviewedAt".to_string(), json!(t.quality_review_at));
    map.insert("qualityReviewer".to_string(), json!(t.quality_reviewer));
    map.insert("qualityManualCount".to_string(), json!(quality_manual_count));
    map.insert(
        "landing".to_string(),
        json!(state.runtime_tracker.is_task_landing(&t.id)),
    );
    map.insert("excludedFromStats".to_string(), json!(t.stats_excluded));
    map.insert("nonGradable".to_string(), json!(t.non_gradable));
    map.insert("deletedAt".to_string(), json!(t.deleted_at));
    map.insert("createdAt".to_string(), json!(t.created_at));
    map.insert("updatedAt".to_string(), json!(t.updated_at));
    let last_activity_at = if matches!(status_norm, "running" | "assigned") {
        hydration.live_activity.get(&t.id).copied()
    } else {
        None
    };
    map.insert("lastActivityAt".to_string(), json!(last_activity_at));
    Value::Object(map)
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

    #[tokio::test]
    async fn auto_med_dispatches_the_available_preset_when_the_other_pool_is_full() {
        use crate::runtime::prompt_dispatch::DispatchOptions;
        use crate::scheduler_loop::run_tick_once;
        use warmstart_protocol::{QuotaSnapshot, QuotaSource, QuotaWindow};
        use warmstart_scheduler::TickAction;

        let t = TestState::new();
        let state = &t.state;
        let db = &state.db;
        t.insert_worker("w", "antigravity-cli", Some("gemini-4-neon"));
        let mut worker = db.get_worker("w").unwrap().unwrap();
        worker.enabled = true;
        worker.default_effort = Some("medium".into());
        worker.identity_json = Some(
            json!({
                "loggedIn": true,
                "availableModels": ["gemini-4-neon", "gemini-helium", "claude-opus-5-5"],
                "discoveredModels": [
                    {"id":"gemini-4-neon", "effortLevels":["medium", "high"]},
                    {"id":"gemini-helium", "effortLevels":["high"]}
                ]
            })
            .to_string(),
        );
        worker.orchestrator_presets_json = Some(
            json!([{
                "id":"orchestrator:neon", "label":"Neon High",
                "plannerModel":"gemini-4-neon", "plannerEffort":"high",
                "executorModel":"gemini-helium", "executorEffort":"high"
            }])
            .to_string(),
        );
        // The previous worker table is stale relative to Settings → Auto model.
        worker.model_routes_json = Some(
            json!([
                {"model":"gemini-4-neon", "effort":"medium", "tags":["Med"], "auto":true}
            ])
            .to_string(),
        );
        db.update_worker(&worker).unwrap();
        let now = now_ms();
        db.put_setting(
            "autoModelTiers",
            &json!([
                {"tag":"Low", "entries":[{"model":"gemini-helium", "effort":"high"}]},
                {"tag":"Med", "entries":[
                    {"model":"claude-opus-5-5", "effort":"medium"},
                    {"model":"orchestrator:neon", "effort":null}
                ]}
            ]),
            now,
        )
        .unwrap();
        let window = |group: &str, percent| QuotaWindow {
            id: format!("5h:{group}"),
            label: group.into(),
            group: Some(group.into()),
            percent,
            resets_at: Some(now + 3_600_000),
            duration_ms: Some(18_000_000),
        };
        db.put_quota_snapshot(&QuotaSnapshot {
            worker_id: "w".into(),
            sampled_at: now,
            source: QuotaSource::Cli,
            error: None,
            vendor_silent: None,
            windows: vec![window("gemini", 8.0), window("claude-and-gpt", 100.0)],
        })
        .unwrap();
        let capture = t.dir.join("argv.json");
        *state.dispatch_override.lock().unwrap() = Some(DispatchOptions {
            binary_override: Some(warmstart_os::which("node").expect("node fixture")),
            extra_args: vec![
                "-e".into(),
                "require('fs').writeFileSync(process.argv[1], JSON.stringify(process.argv.slice(2)))".into(),
                "--".into(),
                capture.to_string_lossy().into_owned(),
            ],
            ..Default::default()
        });
        let task = rpc_task_create(
            state,
            Some(&json!({
                "title":"Auto Med", "constraints":{
                    "workerId":"w", "adapterId":"antigravity-cli", "modelTags":["Med"]
                }
            })),
            "work",
        )
        .unwrap();
        assert_eq!(task["constraints"]["modelTags"], json!(["Med"]));
        let tick = run_tick_once(state).unwrap();
        assert_eq!(tick.dispatched, 1, "{}", tick.note);
        let [TickAction::Dispatch { choice, .. }] = tick.plan.actions.as_slice() else {
            panic!("expected one dispatch");
        };
        assert_eq!(choice.model.as_deref(), Some("orchestrator:neon"));
        assert_eq!(choice.effort, None);
        assert_eq!(choice.scored.len(), 1);
        assert!(choice.refusals.iter().any(|r| r.why.contains("100%")));
        for _ in 0..100 {
            if let Ok(args) = std::fs::read(&capture) {
                if let Ok(argv) = serde_json::from_slice::<Vec<String>>(&args) {
                    assert!(argv.iter().any(|s| s == "--settings"), "{argv:?}");
                    assert!(!argv.iter().any(|s| s == "--effort"), "{argv:?}");
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("mock CLI did not record argv");
    }

    #[tokio::test]
    async fn inherit_and_pin_effort_dispatch_exact_pair_t1726_t1722() {
        use crate::runtime::prompt_dispatch::DispatchOptions;
        use crate::scheduler_loop::run_tick_once;
        use warmstart_scheduler::TickAction;

        let t = TestState::new();
        let state = &t.state;
        let db = &state.db;
        t.insert_worker("w-codex", "openai-compatible", Some("gpt-6.2-sol"));
        let mut worker = db.get_worker("w-codex").unwrap().unwrap();
        worker.enabled = true;
        worker.default_effort = Some("high".into());
        worker.identity_json = Some(
            json!({
                "loggedIn": true,
                "availableModels": [
                    "gpt-6.3-astra",
                    "gpt-6.2-astra",
                    "gpt-6.2-sol",
                    "gpt-6.1-sol"
                ],
                "discoveredModels": [
                    {"id":"gpt-6.3-astra", "effortLevels":["low","medium","high"]},
                    {"id":"gpt-6.2-astra", "effortLevels":["low","medium","high"]},
                    {"id":"gpt-6.2-sol", "effortLevels":["low","medium","high"]},
                    {"id":"gpt-6.1-sol", "effortLevels":["low","medium","high"]}
                ]
            })
            .to_string(),
        );
        worker.model_routes_json = Some(
            json!([
                {"model":"gpt-6.2-sol", "effort":"high", "tags":["High"], "auto":true},
                {"model":"gpt-6.2-sol", "effort":"medium", "tags":["Med"], "auto":true}
            ])
            .to_string(),
        );
        db.update_worker(&worker).unwrap();
        db.put_setting(
            "autoModelTiers",
            &json!([
                {"tag":"High", "entries":[{"model":"gpt-6.2-sol", "effort":"high"}]},
                {"tag":"Med", "entries":[{"model":"gpt-6.2-sol", "effort":"medium"}]}
            ]),
            now_ms(),
        )
        .unwrap();

        let capture = t.dir.join("codex-argv.json");
        *state.dispatch_override.lock().unwrap() = Some(DispatchOptions {
            binary_override: Some(warmstart_os::which("node").expect("node fixture")),
            extra_args: vec![
                "-e".into(),
                "require('fs').writeFileSync(process.argv[1], JSON.stringify(process.argv.slice(2)))".into(),
                "--".into(),
                capture.to_string_lossy().into_owned(),
            ],
            ..Default::default()
        });

        // Case 1 (t1726): inherit + explicit effort medium must dispatch gpt-6.2-sol · medium,
        // NOT gpt-6.3-astra · high.
        let task = rpc_task_create(
            state,
            Some(&json!({
                "title": "t1726 inherit medium",
                "constraints": {
                    "workerId": "w-codex",
                    "adapterId": "openai-compatible",
                    "modelPolicy": "inherit",
                    "effort": "medium"
                }
            })),
            "work",
        )
        .unwrap();
        let tid = task["id"].as_str().unwrap();

        let tick = run_tick_once(state).unwrap();
        assert_eq!(tick.dispatched, 1, "{}", tick.note);
        let [TickAction::Dispatch { choice, .. }] = tick.plan.actions.as_slice() else {
            panic!("expected one dispatch");
        };
        assert_eq!(choice.model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(choice.effort.as_deref(), Some("medium"));
        assert_eq!(choice.scored.len(), 1);

        let (sess_model, sess_effort, run_model, cands_json): (
            Option<String>,
            Option<String>,
            Option<String>,
            String,
        ) = db
            .read(|conn| {
                Ok(conn.query_row(
                    "select s.model, s.effort, r.model, rd.candidates_json
                       from runs r
                       join sessions s on s.id = r.session_id
                       join routing_decisions rd on rd.task_id = r.task_id
                      where r.task_id = ?
                      limit 1",
                    [tid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?)
            })
            .unwrap();
        assert_eq!(sess_model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(sess_effort.as_deref(), Some("medium"));
        assert_eq!(run_model.as_deref(), Some("gpt-6.2-sol"));
        let cands: Value = serde_json::from_str(&cands_json).unwrap();
        assert_eq!(cands.as_array().unwrap().len(), 1);

        let mut saw_argv = false;
        for _ in 0..100 {
            if let Ok(args) = std::fs::read(&capture) {
                if let Ok(argv) = serde_json::from_slice::<Vec<String>>(&args) {
                    assert!(
                        argv.iter().any(|s| s == "gpt-6.2-sol"),
                        "expected gpt-6.2-sol in argv: {argv:?}"
                    );
                    assert!(
                        argv.iter().any(|s| s.contains("medium")),
                        "expected medium effort in argv: {argv:?}"
                    );
                    saw_argv = true;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(saw_argv, "mock CLI did not record argv for t1726");

        // Case 2 (t1722): explicit pin gpt-6.2-sol · medium overrides worker default_effort high.
        let _ = std::fs::remove_file(&capture);
        let task2 = rpc_task_create(
            state,
            Some(&json!({
                "title": "t1722 explicit pin medium",
                "constraints": {
                    "workerId": "w-codex",
                    "adapterId": "openai-compatible",
                    "model": "gpt-6.2-sol",
                    "effort": "medium"
                }
            })),
            "work",
        )
        .unwrap();
        let mut w2 = db.get_worker("w-codex").unwrap().unwrap();
        w2.max_concurrent = 2;
        db.update_worker(&w2).unwrap();
        let tid2 = task2["id"].as_str().unwrap();

        let tick2 = run_tick_once(state).unwrap();
        assert_eq!(tick2.dispatched, 1, "{}", tick2.note);
        let (s2_model, s2_effort): (Option<String>, Option<String>) = db
            .read(|conn| {
                Ok(conn.query_row(
                    "select s.model, s.effort from runs r join sessions s on s.id = r.session_id where r.task_id = ?",
                    [tid2],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(s2_model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(s2_effort.as_deref(), Some("medium"));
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
