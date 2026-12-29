//! Recurring task RPC handlers (`recurring.*` and worker-tier `agent.recurring*`).

use serde_json::{json, Value};
use warmstart_core::recurrence::{
    describe_schedule, next_occurrence, normalize_timezone, parse_schedule_input, MissedPolicy,
    OverlapPolicy, RecurrenceSchedule,
};
use warmstart_db::RecurringTask;

use super::agent::{
    narrow_mandate_json, open_run_for_session, project_allowed_by_mandate, resolve_target_project,
};
use super::tasks::{task_to_json, validate_and_normalize_constraints};
use super::{err_str, opt_bool, opt_i64, opt_str, req_str, RpcState};
use crate::performance::now_ms;
use crate::runtime::recurring::{
    broadcast_recurring_changed, create_recurring_task, local_offset_minutes, recurring_to_json,
    spawn_from_recurring, CreateRecurringInput,
};

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        "recurring.list" => rpc_recurring_list(state, params),
        "recurring.get" => rpc_recurring_get(state, params),
        "recurring.create" => rpc_recurring_create(state, params),
        "recurring.update" => rpc_recurring_update(state, params),
        "recurring.pause" => rpc_recurring_set_enabled(state, params, false),
        "recurring.resume" => rpc_recurring_set_enabled(state, params, true),
        "recurring.runNow" => rpc_recurring_run_now(state, params),
        "recurring.delete" => rpc_recurring_delete(state, params),
        "agent.recurringList" => rpc_agent_recurring_list(state, params),
        "agent.recurringCreate" => rpc_agent_recurring_create(state, params),
        "agent.recurringUpdate" => rpc_agent_recurring_update(state, params),
        other => Err(format!("unknown recurring method '{other}'")),
    }
}

fn resolve_recurring(state: &RpcState, id_or_seq: &str) -> Result<Option<RecurringTask>, String> {
    let trimmed = id_or_seq.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if let Some(rec) = state.db.get_recurring_task(trimmed).map_err(err_str)? {
        if rec.deleted_at.is_none() {
            return Ok(Some(rec));
        }
    }
    let stripped = trimmed
        .strip_prefix('r')
        .or_else(|| trimmed.strip_prefix('R'))
        .unwrap_or(trimmed);
    if let Ok(seq) = stripped.parse::<i64>() {
        return state
            .db
            .get_recurring_task_by_seq(seq)
            .map_err(err_str);
    }
    Ok(None)
}

fn validate_kind(raw: Option<&str>) -> Result<String, String> {
    let kind = raw.unwrap_or("work").trim().to_ascii_lowercase();
    match kind.as_str() {
        "work" | "plan" | "conversation" => Ok(kind),
        other => Err(format!(
            "invalid kind '{other}': expected 'work', 'plan', or 'conversation'"
        )),
    }
}

fn validate_priority(raw: Option<&str>) -> Result<String, String> {
    let priority = raw.unwrap_or("P2").trim().to_ascii_uppercase();
    match priority.as_str() {
        "P0" | "P1" | "P2" | "P3" => Ok(priority),
        other => Err(format!(
            "invalid priority '{other}': expected P0, P1, P2, or P3"
        )),
    }
}

fn validate_finish_policy(raw: Option<&str>) -> Result<String, String> {
    let fp = raw.unwrap_or("inherit").trim().to_string();
    match fp.as_str() {
        "inherit" | "await-human" | "commit-only" | "commit-and-verify" | "commit-and-merge"
        | "commit-and-push" | "pull-request" | "custom" | "report-only" => Ok(fp),
        other => Err(format!("invalid finishPolicy '{other}'")),
    }
}

fn validate_workspace_mode(raw: Option<&str>) -> Result<String, String> {
    let wm = raw.unwrap_or("inherit").trim().to_string();
    match wm.as_str() {
        "inherit" | "worktree" | "trunk" => Ok(wm),
        other => Err(format!(
            "invalid workspaceMode '{other}': expected 'inherit', 'worktree', or 'trunk'"
        )),
    }
}

fn validate_max_runs(raw: Option<i64>) -> Result<Option<i64>, String> {
    match raw {
        None => Ok(None),
        Some(n) if n >= 1 => Ok(Some(n)),
        Some(n) => Err(format!("maxRuns must be >= 1 (got {n})")),
    }
}

fn default_mandate_json() -> String {
    json!({
        "allowed": ["read", "write", "commit", "push", "spawn_tasks", "land"],
        "projectIds": "creator",
        "maxLineageDepth": 3,
        "maxChildren": 5,
    })
    .to_string()
}

fn format_recurring_line(state: &RpcState, rec: &RecurringTask) -> String {
    let schedule_label = serde_json::from_str::<RecurrenceSchedule>(&rec.schedule_json)
        .map(|s| describe_schedule(&s, &rec.timezone))
        .unwrap_or_else(|_| rec.schedule_json.clone());
    let status = if rec.enabled { "active" } else { "paused" };
    let project = rec
        .project_id
        .as_deref()
        .and_then(|pid| state.db.get_project(pid).ok().flatten())
        .map(|p| p.name)
        .unwrap_or_else(|| "global".to_string());
    let next = rec
        .next_run_at
        .map(|ts| {
            chrono::DateTime::from_timestamp_millis(ts)
                .map(|dt| dt.to_rfc3339())
                .unwrap_or_else(|| ts.to_string())
        })
        .unwrap_or_else(|| "none".to_string());
    format!(
        "r{} [{}] ({project}) — {} | {} | runs:{} | next: {next}",
        rec.seq, status, rec.title, schedule_label, rec.run_count
    )
}

fn rpc_recurring_list(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = opt_str(params, "projectId").filter(|s| !s.trim().is_empty());
    let include_disabled = opt_bool(params, "includeDisabled").unwrap_or(true);
    let items = state
        .db
        .list_recurring_tasks(project_id, include_disabled)
        .map_err(err_str)?;
    let out: Vec<Value> = items.iter().map(|r| recurring_to_json(state, r)).collect();
    Ok(json!({ "items": out }))
}

fn rpc_recurring_get(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    Ok(match resolve_recurring(state, id)? {
        Some(rec) => recurring_to_json(state, &rec),
        None => Value::Null,
    })
}

fn rpc_recurring_create(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let title = req_str(params, "title")?.trim().to_string();
    if title.is_empty() {
        return Err("recurring task title cannot be empty".to_string());
    }
    let prompt = opt_str(params, "prompt")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&title)
        .to_string();
    let project_id = opt_str(params, "projectId")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if let Some(pid) = project_id.as_deref() {
        let proj = state.db.get_project(pid).map_err(err_str)?;
        if proj.is_none_or(|p| p.deleted_at.is_some()) {
            return Err(format!("project '{pid}' not found"));
        }
    }
    let raw_schedule = params
        .and_then(|p| p.get("schedule"))
        .ok_or_else(|| "missing 'schedule' param".to_string())?;
    let schedule = parse_schedule_input(raw_schedule)?;
    let timezone = normalize_timezone(opt_str(params, "timezone"))?;
    let kind = validate_kind(opt_str(params, "kind"))?;
    let priority = validate_priority(opt_str(params, "priority"))?;
    let finish_policy = validate_finish_policy(opt_str(params, "finishPolicy"))?;
    let workspace_mode = validate_workspace_mode(opt_str(params, "workspaceMode"))?;
    let overlap_policy = opt_str(params, "overlapPolicy")
        .map(OverlapPolicy::parse)
        .transpose()?
        .unwrap_or_default();
    let missed_policy = opt_str(params, "missedPolicy")
        .map(MissedPolicy::parse)
        .transpose()?
        .unwrap_or_default();
    let enabled = opt_bool(params, "enabled").unwrap_or(true);
    let max_runs = validate_max_runs(opt_i64(params, "maxRuns"))?;
    let constraints_json =
        validate_and_normalize_constraints(state, params.and_then(|p| p.get("constraints")))?;
    let mandate_json = params
        .and_then(|p| p.get("mandate"))
        .map(|v| v.to_string())
        .unwrap_or_else(default_mandate_json);
    let budget_json = params
        .and_then(|p| p.get("budget"))
        .map(|v| v.to_string())
        .unwrap_or_else(|| json!({ "grantedTokens": 0, "spentTokens": 0 }).to_string());
    let created_by_json = params
        .and_then(|p| p.get("createdBy"))
        .map(|v| v.to_string())
        .unwrap_or_else(|| r#"{"kind":"human"}"#.to_string());

    let rec = create_recurring_task(
        state,
        CreateRecurringInput {
            title,
            prompt,
            project_id,
            kind,
            priority,
            finish_policy,
            workspace_mode,
            constraints_json,
            mandate_json,
            budget_json,
            schedule,
            timezone,
            enabled,
            overlap_policy,
            missed_policy,
            max_runs,
            created_by_json,
        },
        now_ms(),
    )?;
    Ok(recurring_to_json(state, &rec))
}

fn apply_recurring_patch(
    state: &RpcState,
    rec: &mut RecurringTask,
    params: Option<&Value>,
    allow_project_change: bool,
    now: i64,
) -> Result<(), String> {
    let mut schedule_changed = false;

    if let Some(title) = opt_str(params, "title") {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err("recurring task title cannot be empty".to_string());
        }
        rec.title = trimmed.to_string();
    }
    if let Some(prompt) = opt_str(params, "prompt") {
        let trimmed = prompt.trim();
        if !trimmed.is_empty() {
            rec.prompt = trimmed.to_string();
        }
    }
    if allow_project_change {
        if let Some(val) = params.and_then(|p| p.get("projectId")) {
            rec.project_id = match val {
                Value::Null => None,
                Value::String(s) if s.trim().is_empty() => None,
                Value::String(s) => {
                    let pid = s.trim();
                    let proj = state.db.get_project(pid).map_err(err_str)?;
                    if proj.is_none_or(|p| p.deleted_at.is_some()) {
                        return Err(format!("project '{pid}' not found"));
                    }
                    Some(pid.to_string())
                }
                _ => return Err("projectId must be a string or null".to_string()),
            };
        }
    }
    if let Some(raw_schedule) = params.and_then(|p| p.get("schedule")) {
        let parsed = parse_schedule_input(raw_schedule)?;
        rec.schedule_json = serde_json::to_string(&parsed).map_err(err_str)?;
        schedule_changed = true;
    }
    if let Some(tz_raw) = opt_str(params, "timezone") {
        rec.timezone = normalize_timezone(Some(tz_raw))?;
        schedule_changed = true;
    }
    if let Some(kind) = opt_str(params, "kind") {
        rec.kind = validate_kind(Some(kind))?;
    }
    if let Some(priority) = opt_str(params, "priority") {
        rec.priority = validate_priority(Some(priority))?;
    }
    if let Some(fp) = opt_str(params, "finishPolicy") {
        rec.finish_policy = validate_finish_policy(Some(fp))?;
    }
    if let Some(wm) = opt_str(params, "workspaceMode") {
        rec.workspace_mode = validate_workspace_mode(Some(wm))?;
    }
    if let Some(op) = opt_str(params, "overlapPolicy") {
        rec.overlap_policy = OverlapPolicy::parse(op)?.as_str().to_string();
    }
    if let Some(mp) = opt_str(params, "missedPolicy") {
        rec.missed_policy = MissedPolicy::parse(mp)?.as_str().to_string();
    }
    if let Some(constraints_val) = params.and_then(|p| p.get("constraints")) {
        rec.constraints_json =
            validate_and_normalize_constraints(state, Some(constraints_val))?;
    }
    if let Some(max_val) = params.and_then(|p| p.get("maxRuns")) {
        rec.max_runs = match max_val {
            Value::Null => None,
            Value::Number(n) => validate_max_runs(n.as_i64())?,
            _ => return Err("maxRuns must be a positive integer or null".to_string()),
        };
    }
    if let Some(enabled) = opt_bool(params, "enabled") {
        let was_enabled = rec.enabled;
        rec.enabled = enabled;
        if !enabled {
            rec.next_run_at = None;
        } else if !was_enabled || rec.next_run_at.is_none() {
            schedule_changed = true;
        }
    }

    if rec.enabled && (schedule_changed || rec.next_run_at.is_none()) {
        let schedule: RecurrenceSchedule =
            serde_json::from_str(&rec.schedule_json).map_err(err_str)?;
        rec.next_run_at = Some(next_occurrence(
            &schedule,
            now,
            &rec.timezone,
            local_offset_minutes(),
        )?);
    }
    rec.updated_at = now;
    Ok(())
}

fn rpc_recurring_update(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut rec = resolve_recurring(state, id)?
        .ok_or_else(|| format!("recurring task '{id}' not found"))?;
    let now = now_ms();
    apply_recurring_patch(state, &mut rec, params, true, now)?;
    state
        .db
        .update_recurring_task(&rec)
        .map_err(err_str)?;
    broadcast_recurring_changed(state, &rec);
    Ok(recurring_to_json(state, &rec))
}

fn rpc_recurring_set_enabled(
    state: &RpcState,
    params: Option<&Value>,
    enabled: bool,
) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut rec = resolve_recurring(state, id)?
        .ok_or_else(|| format!("recurring task '{id}' not found"))?;
    let now = now_ms();
    rec.enabled = enabled;
    rec.next_run_at = if enabled {
        let schedule: RecurrenceSchedule =
            serde_json::from_str(&rec.schedule_json).map_err(err_str)?;
        Some(next_occurrence(
            &schedule,
            now,
            &rec.timezone,
            local_offset_minutes(),
        )?)
    } else {
        None
    };
    rec.updated_at = now;
    state
        .db
        .update_recurring_task(&rec)
        .map_err(err_str)?;
    broadcast_recurring_changed(state, &rec);
    Ok(recurring_to_json(state, &rec))
}

fn rpc_recurring_run_now(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let rec = resolve_recurring(state, id)?
        .ok_or_else(|| format!("recurring task '{id}' not found"))?;
    let (updated_rec, task) = spawn_from_recurring(state, &rec, now_ms(), true)?;
    Ok(json!({
        "recurring": recurring_to_json(state, &updated_rec),
        "task": task_to_json(state, &task),
    }))
}

fn rpc_recurring_delete(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut rec = resolve_recurring(state, id)?
        .ok_or_else(|| format!("recurring task '{id}' not found"))?;
    let now = now_ms();
    rec.deleted_at = Some(now);
    rec.enabled = false;
    rec.next_run_at = None;
    rec.updated_at = now;
    state
        .db
        .update_recurring_task(&rec)
        .map_err(err_str)?;
    broadcast_recurring_changed(state, &rec);
    Ok(json!({ "ok": true, "id": rec.id }))
}

// ============================================================================ worker-tier agent.*

fn rpc_agent_recurring_list(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_run_id, parent_task_id, _worker_id)) = open_run_for_session(state, session_id)?
    else {
        return Ok(json!({
            "ok": false,
            "reason": "This session is not working on a task",
        }));
    };
    let parent = state
        .db
        .get_task(&parent_task_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("parent task '{parent_task_id}' not found"))?;

    let include_disabled = opt_bool(params, "includeDisabled").unwrap_or(true);
    let project_arg = opt_str(params, "project").map(str::trim).filter(|s| !s.is_empty());

    let items = if matches!(project_arg, Some("all") | Some("*")) {
        let all = state
            .db
            .list_recurring_tasks(None, include_disabled)
            .map_err(err_str)?;
        all.into_iter()
            .filter(|r| project_allowed_by_mandate(state, &parent, r.project_id.as_deref()).is_none())
            .collect::<Vec<_>>()
    } else {
        let pid = match project_arg {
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
        if let Some(refusal) = project_allowed_by_mandate(state, &parent, pid.as_deref()) {
            return Ok(json!({ "ok": false, "reason": refusal }));
        }
        let listed = state
            .db
            .list_recurring_tasks(pid.as_deref(), include_disabled)
            .map_err(err_str)?;
        if pid.is_none() {
            listed.into_iter().filter(|r| r.project_id.is_none()).collect()
        } else {
            listed
        }
    };

    let json_items: Vec<Value> = items.iter().map(|r| recurring_to_json(state, r)).collect();
    let reply = if items.is_empty() {
        "No recurring tasks found.".to_string()
    } else {
        items
            .iter()
            .map(|r| format_recurring_line(state, r))
            .collect::<Vec<_>>()
            .join("\n")
    };
    Ok(json!({
        "ok": true,
        "items": json_items,
        "reply": reply,
    }))
}

fn rpc_agent_recurring_create(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_run_id, parent_task_id, _worker_id)) = open_run_for_session(state, session_id)?
    else {
        return Ok(json!({
            "ok": false,
            "reason": "This session is not working on a task",
        }));
    };
    let parent = state
        .db
        .get_task(&parent_task_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("parent task '{parent_task_id}' not found"))?;

    let title = opt_str(params, "title").unwrap_or("").trim().to_string();
    if title.is_empty() {
        return Ok(json!({
            "ok": false,
            "reason": "recurring task title must not be empty",
        }));
    }
    let prompt = opt_str(params, "prompt")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&title)
        .to_string();

    let project_id = match opt_str(params, "project").map(str::trim).filter(|s| !s.is_empty()) {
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
    if let Some(refusal) = project_allowed_by_mandate(state, &parent, project_id.as_deref()) {
        return Ok(json!({ "ok": false, "reason": refusal }));
    }

    let Some(raw_schedule) = params.and_then(|p| p.get("schedule")) else {
        return Ok(json!({
            "ok": false,
            "reason": "missing 'schedule' param",
        }));
    };
    let schedule = match parse_schedule_input(raw_schedule) {
        Ok(s) => s,
        Err(reason) => return Ok(json!({ "ok": false, "reason": reason })),
    };
    let timezone = match normalize_timezone(opt_str(params, "timezone")) {
        Ok(t) => t,
        Err(reason) => return Ok(json!({ "ok": false, "reason": reason })),
    };
    let kind = match validate_kind(opt_str(params, "kind")) {
        Ok(k) => k,
        Err(reason) => return Ok(json!({ "ok": false, "reason": reason })),
    };
    let priority = match validate_priority(opt_str(params, "priority")) {
        Ok(p) => p,
        Err(reason) => return Ok(json!({ "ok": false, "reason": reason })),
    };
    let finish_policy = match validate_finish_policy(opt_str(params, "finishPolicy")) {
        Ok(f) => f,
        Err(reason) => return Ok(json!({ "ok": false, "reason": reason })),
    };
    let workspace_mode = match validate_workspace_mode(opt_str(params, "workspaceMode")) {
        Ok(w) => w,
        Err(reason) => return Ok(json!({ "ok": false, "reason": reason })),
    };
    let overlap_policy = match opt_str(params, "overlapPolicy")
        .map(OverlapPolicy::parse)
        .transpose()
    {
        Ok(o) => o.unwrap_or_default(),
        Err(reason) => return Ok(json!({ "ok": false, "reason": reason })),
    };
    let missed_policy = match opt_str(params, "missedPolicy")
        .map(MissedPolicy::parse)
        .transpose()
    {
        Ok(m) => m.unwrap_or_default(),
        Err(reason) => return Ok(json!({ "ok": false, "reason": reason })),
    };
    let max_runs = match validate_max_runs(opt_i64(params, "maxRuns")) {
        Ok(m) => m,
        Err(reason) => return Ok(json!({ "ok": false, "reason": reason })),
    };
    let enabled = opt_bool(params, "enabled").unwrap_or(true);
    let constraints_json =
        validate_and_normalize_constraints(state, params.and_then(|p| p.get("constraints")))?;
    let mandate_json = narrow_mandate_json(&parent.mandate_json);

    let rec = create_recurring_task(
        state,
        CreateRecurringInput {
            title,
            prompt,
            project_id,
            kind,
            priority,
            finish_policy,
            workspace_mode,
            constraints_json,
            mandate_json,
            budget_json: json!({ "grantedTokens": 0, "spentTokens": 0 }).to_string(),
            schedule,
            timezone,
            enabled,
            overlap_policy,
            missed_policy,
            max_runs,
            created_by_json: json!({
                "kind": "agent",
                "sessionId": session_id,
                "taskSeq": parent.seq,
            })
            .to_string(),
        },
        now_ms(),
    )?;

    let mut resp = recurring_to_json(state, &rec);
    if let Some(obj) = resp.as_object_mut() {
        obj.insert("ok".to_string(), json!(true));
        obj.insert(
            "reply".to_string(),
            json!(format!("Created {}", format_recurring_line(state, &rec))),
        );
    }
    Ok(resp)
}

fn rpc_agent_recurring_update(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_run_id, parent_task_id, _worker_id)) = open_run_for_session(state, session_id)?
    else {
        return Ok(json!({
            "ok": false,
            "reason": "This session is not working on a task",
        }));
    };
    let parent = state
        .db
        .get_task(&parent_task_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("parent task '{parent_task_id}' not found"))?;

    let id = opt_str(params, "id").unwrap_or("").trim();
    if id.is_empty() {
        return Ok(json!({ "ok": false, "reason": "missing 'id' param (e.g. r1 or UUID)" }));
    }
    let Some(mut rec) = resolve_recurring(state, id)? else {
        return Ok(json!({
            "ok": false,
            "reason": format!("recurring task '{id}' not found"),
        }));
    };
    if let Some(refusal) = project_allowed_by_mandate(state, &parent, rec.project_id.as_deref()) {
        return Ok(json!({ "ok": false, "reason": refusal }));
    }

    let now = now_ms();
    if let Err(reason) = apply_recurring_patch(state, &mut rec, params, false, now) {
        return Ok(json!({ "ok": false, "reason": reason }));
    }
    state
        .db
        .update_recurring_task(&rec)
        .map_err(err_str)?;
    broadcast_recurring_changed(state, &rec);

    let mut resp = recurring_to_json(state, &rec);
    if let Some(obj) = resp.as_object_mut() {
        obj.insert("ok".to_string(), json!(true));
        obj.insert(
            "reply".to_string(),
            json!(format!("Updated {}", format_recurring_line(state, &rec))),
        );
    }
    Ok(resp)
}
