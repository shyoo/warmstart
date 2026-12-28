//! Extended `agent.*`, `session.*`, `approval.*`, `worker.*`, `log.*`, and misc RPC handlers
//! (Wave 6 — 23 methods).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::sync::oneshot;
use uuid::Uuid;
use warmstart_db::{NewProject, Project, Session};
use warmstart_os::{canonical_path, same_path, which, within_path};
use warmstart_protocol::TaskStatus;
use warmstart_runner::SessionRecord;
use warmstart_workflow::approvals::{
    answer_approval, list_rules, record_approval, remove_rule, NewApprovalInput, RuleEffect,
};
use warmstart_workflow::lifecycle::{
    add_dependency, append_task_message, set_status, DependencyRequirement, StatusExtra,
};
use warmstart_workflow::questions::{
    create_question_with_timing, NewQuestionInput, QuestionRecord,
};

use super::projects::{detect_vcs, load_project_config, project_to_json};
use super::tasks::task_to_json;
use super::workers::worker_to_json;
use super::{err_str, opt_bool, opt_i64, opt_str, opt_u64, req_str, RpcState};
use crate::paths::DaemonPaths;
use crate::performance::now_ms;

const GRANT_ID: &str = "grant";
const REFUSE_ID: &str = "refuse";
const DEFAULT_ALARM_INTERVAL_MINUTES: i64 = 30;
const MIN_ALARM_INTERVAL_MINUTES: i64 = 5;
const MAX_ALARM_INTERVAL_MINUTES: i64 = 1_440;
const DEFAULT_LOG_LIMIT: usize = 500;
const MAX_LOG_LIMIT: usize = 2_000;
const DEFAULT_ESCALATE_AFTER_MS: i64 = 5 * 60 * 1_000;
const DEFAULT_APPROVAL_WAIT_MS: u64 = 10 * 60 * 1_000;

const DEBATE_VERDICTS: &[(&str, &str, &str)] = &[
    (
        "implement",
        "Implement here",
        "The organizer implements the agreed design in this task.",
    ),
    (
        "delegate",
        "Delegate pieces",
        "The organizer splits the agreed design into delegated child tasks.",
    ),
    (
        "discuss",
        "Keep discussing",
        "Convert this debate into a conversation to keep exploring with the operator.",
    ),
    (
        "complete",
        "Complete as report",
        "Finish this debate with the written agreement as its deliverable.",
    ),
    (
        "stop",
        "Stop",
        "Pause and keep every round, position, and run intact without landing.",
    ),
];

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        // ---- agent.* (8)
        "agent.requestDirectory" => rpc_agent_request_directory(state, params),
        "agent.addDirectory" => rpc_agent_add_directory(state, params),
        "agent.projectAdd" => rpc_agent_project_add(state, params),
        "agent.projectUpdateSettings" => rpc_agent_project_update_settings(state, params),
        "agent.subtaskBrief" => rpc_agent_subtask_brief(state, params),
        "agent.subtaskBriefAlarm" => rpc_agent_subtask_brief_alarm(state, params),
        "agent.debateRound" => rpc_agent_debate_round(state, params),
        "agent.land" => rpc_agent_land(state, params),

        // ---- session.* (4)
        "session.write" => rpc_session_write(state, params),
        "session.resize" => rpc_session_resize(state, params),
        "session.streamlog" => rpc_session_streamlog(state, params),
        "session.attach" => rpc_session_attach(state, params),

        // ---- approval.* (3)
        "approval.request" => rpc_approval_request(state, params),
        "approval.rules" => rpc_approval_rules(state, params),
        "approval.removeRule" => rpc_approval_remove_rule(state, params),

        // ---- worker.* (2)
        "worker.setCreditsIntent" => rpc_worker_set_credits_intent(state, params),
        "worker.reorder" => rpc_worker_reorder(state, params),

        // ---- log.* (2)
        "log.tail" => rpc_log_tail(state, params),
        "log.files" => rpc_log_files(state),

        // ---- misc (4)
        "question.forTask" => rpc_question_for_task(state, params),
        "tool.detect" => rpc_tool_detect(),
        "conversation.list" => super::conversations::list(state, params),
        "delivery.pending" => rpc_delivery_pending(state),

        other => Err(format!("unknown ops_ext method '{other}'")),
    }
}

// =========================================================================== shared helpers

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
                Some(row) => Ok(Some((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))),
                None => Ok(None),
            }
        })
        .map_err(err_str)
}

fn directory_access_mode(state: &RpcState) -> String {
    if let Ok(Some((Value::String(mode), _))) = state.db.get_setting("directoryAccessMode") {
        let normalized = mode.trim().to_ascii_lowercase();
        if normalized == "trust" || normalized == "confirm" {
            return normalized;
        }
    }
    if let Ok(Some((Value::Object(map), _))) = state.db.get_setting("settings") {
        if let Some(Value::String(mode)) = map.get("directoryAccessMode") {
            let normalized = mode.trim().to_ascii_lowercase();
            if normalized == "trust" || normalized == "confirm" {
                return normalized;
            }
        }
    }
    "confirm".to_string()
}

fn list_active_projects(state: &RpcState) -> Result<Vec<Project>, String> {
    let ids = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from projects
                  where deleted_at is null and archived_at is null
                  order by sort_order asc, created_at asc",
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
            out.push(p);
        }
    }
    Ok(out)
}

fn resolve_active_project(state: &RpcState, query: &str) -> Result<Result<Project, String>, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Err("project cannot be empty".to_string()));
    }
    let active = list_active_projects(state)?;
    let available = if active.is_empty() {
        " No active projects are registered.".to_string()
    } else {
        let list = active
            .iter()
            .map(|p| format!("{} ({})", p.name, p.root))
            .collect::<Vec<_>>()
            .join(", ");
        format!(" Active projects: {list}.")
    };

    if let Some(p) = active.iter().find(|p| p.id == trimmed) {
        return Ok(Ok(p.clone()));
    }
    if let Some(p) = active.iter().find(|p| p.name == trimmed) {
        return Ok(Ok(p.clone()));
    }
    if Path::new(trimmed).is_absolute() {
        if let Some(p) = active.iter().find(|p| same_path(&p.root, trimmed)) {
            return Ok(Ok(p.clone()));
        }
    }
    let folded: Vec<&Project> = active
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(trimmed))
        .collect();
    if folded.len() == 1 {
        return Ok(Ok(folded[0].clone()));
    }
    if folded.len() > 1 {
        return Ok(Err(format!(
            "project '{trimmed}' is ambiguous; pass its id or root path.{available}"
        )));
    }
    Ok(Err(format!("project '{trimmed}' not found.{available}")))
}

fn granted_folder_paths(state: &RpcState, task_id: &str) -> Result<Vec<String>, String> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select file from attachments where task_id = ? and kind = 'folder'",
            )?;
            let mut out = Vec::new();
            let mut iter = stmt.query_map((task_id,), |r| r.get::<_, String>(0))?;
            for item in &mut iter {
                out.push(item?);
            }
            Ok(out)
        })
        .map_err(err_str)
}

fn attach_folder(state: &RpcState, task_id: &str, canonical_str: &str, now: i64) -> Result<bool, String> {
    let existing = granted_folder_paths(state, task_id)?;
    if existing.iter().any(|p| same_path(p, canonical_str)) {
        return Ok(false);
    }
    let att_id = format!("att-{}", Uuid::new_v4().simple());
    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into attachments (id, task_id, kind, media_type, file, bytes, created_at)
                 values (?, ?, 'folder', 'inode/directory', ?, 0, ?)",
                (&att_id, task_id, canonical_str, now),
            )?;
            Ok(())
        })
        .map_err(err_str)?;
    Ok(true)
}

fn folder_is_accessible(
    state: &RpcState,
    task_id: &str,
    session_id: &str,
    canonical_str: &str,
) -> Result<bool, String> {
    let session_cwd = state
        .sessions
        .get(session_id)
        .map(|s| s.cwd.to_string_lossy().into_owned())
        .or_else(|| {
            state
                .db
                .get_session(session_id)
                .ok()
                .flatten()
                .map(|s| s.cwd)
        });
    if let Some(cwd) = session_cwd {
        if within_path(&cwd, canonical_str) {
            return Ok(true);
        }
    }
    let granted = granted_folder_paths(state, task_id)?;
    Ok(granted
        .iter()
        .any(|p| same_path(p, canonical_str) || within_path(p, canonical_str)))
}

fn run_git(repo_root: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    let git_bin = which("git").ok_or_else(|| "git is not installed on PATH".to_string())?;
    Command::new(git_bin)
        .args(args)
        .current_dir(repo_root)
        .output()
        .map_err(err_str)
}

fn git_ref_exists(repo_root: &Path, target: &str) -> Result<bool, String> {
    let candidates = [
        target.to_string(),
        format!("refs/heads/{target}"),
        format!("refs/remotes/origin/{target}"),
    ];
    for candidate in candidates {
        let out = run_git(repo_root, &["rev-parse", "--verify", "--quiet", &candidate])?;
        if out.status.success() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn session_record_to_json(rec: &SessionRecord, attached: bool) -> Value {
    let mut val = json!({
        "id": rec.session_id,
        "sessionId": rec.session_id,
        "workerId": rec.worker_id,
        "adapterId": rec.adapter_id,
        "transport": rec.transport,
        "cwd": rec.cwd.to_string_lossy().into_owned(),
        "taskId": rec.task_id,
        "runId": rec.run_id,
        "state": rec.state,
        "pid": rec.pid,
        "startedAt": rec.started_at,
        "closedAt": rec.closed_at,
    });
    if attached {
        val["attached"] = Value::Bool(true);
    }
    val
}

fn db_session_to_json(s: &Session) -> Value {
    json!({
        "id": s.id,
        "sessionId": s.id,
        "workerId": s.worker_id,
        "adapterId": s.adapter_id,
        "transport": s.transport,
        "cwd": s.cwd,
        "projectId": s.project_id,
        "model": s.model,
        "effort": s.effort,
        "state": s.state,
        "pid": s.pid,
        "vendorSessionId": s.vendor_session_id,
        "currentBranch": s.current_branch,
        "startedAt": s.started_at,
        "closedAt": s.closed_at,
    })
}

fn load_subtask_alarm(state: &RpcState, task_id: &str) -> Result<Option<Value>, String> {
    let row = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select task_id, enabled, interval_minutes, early_on_settle,
                        last_brief_at, next_brief_at, reported_settled_json,
                        created_at, updated_at
                   from delegation_brief_alarms
                  where task_id = ?",
            )?;
            let mut rows = stmt.query((task_id,))?;
            match rows.next()? {
                Some(r) => Ok(Some((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                ))),
                None => Ok(None),
            }
        })
        .map_err(err_str)?;

    Ok(row.map(
        |(
            tid,
            enabled,
            interval_minutes,
            early_on_settle,
            last_brief_at,
            next_brief_at,
            reported_json,
            created_at,
            updated_at,
        )| {
            let reported_ids: Value =
                serde_json::from_str(&reported_json).unwrap_or_else(|_| json!([]));
            json!({
                "taskId": tid,
                "enabled": enabled != 0,
                "intervalMinutes": interval_minutes,
                "earlyOnSettle": early_on_settle != 0,
                "lastBriefAt": last_brief_at,
                "nextBriefAt": next_brief_at,
                "reportedSettledIds": reported_ids,
                "createdAt": created_at,
                "updatedAt": updated_at,
            })
        },
    ))
}

fn project_landing_target(project: &Project) -> String {
    let config: Value = serde_json::from_str(&project.config_json).unwrap_or_else(|_| json!({}));
    config
        .get("policy")
        .and_then(|p| p.get("landingTarget"))
        .and_then(Value::as_str)
        .or_else(|| config.get("landingTarget").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("main")
        .to_string()
}

fn system_time_to_ms(t: std::time::SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn log_level_rank(level: &str) -> Option<u8> {
    match level.trim().to_ascii_lowercase().as_str() {
        "debug" => Some(0),
        "info" => Some(1),
        "warn" | "warning" => Some(2),
        "error" => Some(3),
        _ => None,
    }
}

fn parse_log_line(line: &str, fallback_ts: i64) -> (i64, String, String) {
    let trimmed = line.trim();
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
            let ts = map
                .get("ts")
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(parse_iso_to_ms))
                })
                .unwrap_or(fallback_ts);
            let level = map
                .get("level")
                .and_then(Value::as_str)
                .map(normalize_level)
                .unwrap_or_else(|| "info".to_string());
            let message = map
                .get("message")
                .or_else(|| map.get("msg"))
                .and_then(Value::as_str)
                .unwrap_or(trimmed)
                .to_string();
            return (ts, level, message);
        }
    }

    // Standard formats:
    //   2026-09-01T12:00:00.000Z [INFO] message
    //   2026-09-01T12:00:00.000Z INFO message
    if let Some((first, rest)) = trimmed.split_once(' ') {
        if let Some(ts) = parse_iso_to_ms(first) {
            let rest_trimmed = rest.trim_start();
            if let Some(after_open) = rest_trimmed.strip_prefix('[') {
                if let Some((lvl, msg)) = after_open.split_once(']') {
                    if log_level_rank(lvl).is_some() {
                        return (ts, normalize_level(lvl), msg.trim_start().to_string());
                    }
                }
            }
            if let Some((lvl, msg)) = rest_trimmed.split_once(' ') {
                if log_level_rank(lvl).is_some() {
                    return (ts, normalize_level(lvl), msg.trim_start().to_string());
                }
            }
            return (ts, "info".to_string(), rest_trimmed.to_string());
        }
    }

    (fallback_ts, "info".to_string(), trimmed.to_string())
}

fn normalize_level(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "debug" => "debug".to_string(),
        "warn" | "warning" => "warn".to_string(),
        "error" => "error".to_string(),
        _ => "info".to_string(),
    }
}

fn parse_iso_to_ms(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s.trim())
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn list_log_file_entries(logs_dir: &Path) -> Vec<(String, PathBuf, u64, i64)> {
    if !logs_dir.exists() {
        return Vec::new();
    }
    let logs_canon = canonical_path(logs_dir);
    let Ok(read_dir) = fs::read_dir(logs_dir) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.to_ascii_lowercase().ends_with(".log") {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let entry_canon = canonical_path(&path);
        if !within_path(&logs_canon, &entry_canon) || same_path(&logs_canon, &entry_canon) {
            continue;
        }
        let modified_at = meta.modified().map(system_time_to_ms).unwrap_or(0);
        entries.push((name, entry_canon, meta.len(), modified_at));
    }
    entries.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
    entries
}

// =========================================================================== A. agent.* (8)

fn rpc_agent_request_directory(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let asked = req_str(params, "path")?.trim();
    let reason = req_str(params, "reason")?.trim();
    let state_note = opt_str(params, "state")
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some((run_id, task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({
            "ok": false,
            "reply": "This session is not working on a task, so it cannot request a directory.",
        }));
    };
    if asked.is_empty() {
        return Ok(json!({ "ok": false, "reply": "Directory path must not be empty." }));
    }
    if reason.is_empty() {
        return Ok(json!({ "ok": false, "reply": "A reason is required to request a directory." }));
    }
    if !Path::new(asked).is_absolute() {
        return Ok(json!({
            "ok": false,
            "reply": format!("'{asked}' is not an absolute path."),
        }));
    }

    let canonical = canonical_path(asked);
    let canonical_str = canonical.to_string_lossy().into_owned();
    match fs::metadata(&canonical) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Ok(json!({
                "ok": false,
                "reply": format!("'{canonical_str}' exists but is not a directory."),
            }));
        }
        Err(_) => {
            return Ok(json!({
                "ok": false,
                "reply": format!("Directory '{canonical_str}' does not exist. Use addDirectory to create a missing folder."),
            }));
        }
    }

    if folder_is_accessible(state, &task_id, session_id, &canonical_str)? {
        return Ok(json!({
            "ok": true,
            "alreadyGranted": true,
            "path": canonical_str,
            "reply": format!("'{canonical_str}' is already accessible for this task."),
        }));
    }

    let task = state
        .db
        .get_task(&task_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{task_id}' not found"))?;
    let now = now_ms();

    if directory_access_mode(state) == "trust" {
        let attached = attach_folder(state, &task_id, &canonical_str, now)?;
        if attached {
            append_task_message(
                &state.db,
                &task_id,
                "system",
                &format!("Folder attached (trust mode): {canonical_str}"),
                Some(&run_id),
                Some("directory_granted"),
                Some(reason),
                now,
            )
            .map_err(err_str)?;
            let out = task_to_json(state, &task);
            state.broadcast(&json!({ "type": "task.changed", "task": out }));
        }
        return Ok(json!({
            "ok": true,
            "path": canonical_str,
            "created": false,
            "restarted": false,
            "reply": format!("Folder attached in trust mode: {canonical_str}"),
        }));
    }

    let mut action = json!({
        "kind": "directory",
        "path": canonical_str,
        "why": reason,
        "create": false,
        "restart": true,
    });
    if let Some(note) = state_note {
        action["state"] = Value::String(note.to_string());
    }
    let options = json!([
        { "id": GRANT_ID, "label": "Grant access" },
        { "id": REFUSE_ID, "label": "Refuse" }
    ]);

    let q = create_question_with_timing(
        &state.db,
        NewQuestionInput {
            id: None,
            session_id: session_id.to_string(),
            run_id: Some(run_id.clone()),
            task_id: Some(task_id.clone()),
            project_id: task.project_id.clone(),
            origin: "request_directory".to_string(),
            kind: "choice".to_string(),
            question: format!("Allow access to '{canonical_str}'?\n\nReason: {reason}"),
            header: Some(format!("t{}: attach folder?", task.seq)),
            options_json: Some(options.to_string()),
            wait_ms: None,
            action_json: Some(action.to_string()),
        },
        None,
        Some(now),
        now,
    )
    .map_err(err_str)?;

    let rendered = super::workflow::render_question_ask(
        q.header.as_deref(),
        &q.question,
        options.as_array().map(Vec::as_slice).unwrap_or(&[]),
    );
    let _ = append_task_message(&state.db, &task_id, "agent", &rendered, Some(&run_id), None, None, now);

    let q_val = super::workflow::question_record_to_json(&q);
    state.broadcast(&json!({ "type": "question.opened", "question": q_val.clone() }));
    state.broadcast(&json!({ "type": "question.parked", "question": q_val }));
    if task.status == "running" {
        let short_q = super::workflow::truncate_chars(&q.question, 300);
        if let Ok(updated) = set_status(
            &state.db,
            &task_id,
            TaskStatus::AwaitingHuman,
            StatusExtra {
                assignee: Some(Some("human".to_string())),
                hold_reason: Some(Some(format!(
                    "the agent asked and is waiting on you: {short_q}"
                ))),
                ..Default::default()
            },
            now,
        ) {
            let out = task_to_json(state, &updated);
            state.broadcast(&json!({ "type": "task.changed", "task": out }));
        }
    }
    Ok(json!({
        "ok": true,
        "path": canonical_str,
        "created": false,
        "restarted": false,
        "questionId": q.id,
        "reply": format!(
            "Requested operator confirmation to attach '{canonical_str}'. STOP HERE until the operator answers."
        ),
    }))
}

fn rpc_agent_add_directory(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let asked = req_str(params, "path")?.trim();
    let reason = opt_str(params, "reason")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Needed for this task");
    let create = opt_bool(params, "create").unwrap_or(true);
    let restart = opt_bool(params, "restart").unwrap_or(false);
    let state_note = opt_str(params, "state")
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some((run_id, task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({
            "ok": false,
            "reply": "This session is not working on a task, so it cannot add a directory.",
        }));
    };
    if asked.is_empty() {
        return Ok(json!({ "ok": false, "reply": "Directory path must not be empty." }));
    }
    if !Path::new(asked).is_absolute() {
        return Ok(json!({
            "ok": false,
            "reply": format!("'{asked}' is not an absolute path."),
        }));
    }

    let canonical = canonical_path(asked);
    let canonical_str = canonical.to_string_lossy().into_owned();
    let existed = match fs::metadata(&canonical) {
        Ok(meta) if meta.is_dir() => true,
        Ok(_) => {
            return Ok(json!({
                "ok": false,
                "reply": format!("'{canonical_str}' exists and is not a directory."),
            }));
        }
        Err(_) => false,
    };

    if !existed && !create {
        return Ok(json!({
            "ok": false,
            "reply": format!("Directory '{canonical_str}' does not exist and create is false."),
        }));
    }

    let task = state
        .db
        .get_task(&task_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{task_id}' not found"))?;
    let now = now_ms();

    if directory_access_mode(state) != "trust" {
        // Confirm mode: never create the missing folder on disk before operator approval.
        let mut action = json!({
            "kind": "directory",
            "path": canonical_str,
            "why": reason,
            "create": create && !existed,
            "restart": restart,
        });
        if let Some(note) = state_note {
            action["state"] = Value::String(note.to_string());
        }
        let options = json!([
            { "id": GRANT_ID, "label": if existed { "Grant access" } else { "Create & grant access" } },
            { "id": REFUSE_ID, "label": "Refuse" }
        ]);
        let prompt = if existed {
            format!("Allow access to '{canonical_str}'?\n\nReason: {reason}")
        } else {
            format!("Create and allow access to '{canonical_str}'?\n\nReason: {reason}")
        };
        let q = create_question_with_timing(
            &state.db,
            NewQuestionInput {
                id: None,
                session_id: session_id.to_string(),
                run_id: Some(run_id.clone()),
                task_id: Some(task_id.clone()),
                project_id: task.project_id.clone(),
                origin: "request_directory".to_string(),
                kind: "choice".to_string(),
                question: prompt,
                header: Some(format!("t{}: add folder?", task.seq)),
                options_json: Some(options.to_string()),
                wait_ms: None,
                action_json: Some(action.to_string()),
            },
            None,
            Some(now),
            now,
        )
        .map_err(err_str)?;

        let rendered = super::workflow::render_question_ask(
            q.header.as_deref(),
            &q.question,
            options.as_array().map(Vec::as_slice).unwrap_or(&[]),
        );
        let _ = append_task_message(&state.db, &task_id, "agent", &rendered, Some(&run_id), None, None, now);

        let q_val = super::workflow::question_record_to_json(&q);
        state.broadcast(&json!({ "type": "question.opened", "question": q_val.clone() }));
        state.broadcast(&json!({ "type": "question.parked", "question": q_val }));
        if task.status == "running" {
            let short_q = super::workflow::truncate_chars(&q.question, 300);
            if let Ok(updated) = set_status(
                &state.db,
                &task_id,
                TaskStatus::AwaitingHuman,
                StatusExtra {
                    assignee: Some(Some("human".to_string())),
                    hold_reason: Some(Some(format!(
                        "the agent asked and is waiting on you: {short_q}"
                    ))),
                    ..Default::default()
                },
                now,
            ) {
                let out = task_to_json(state, &updated);
                state.broadcast(&json!({ "type": "task.changed", "task": out }));
            }
        }
        return Ok(json!({
            "ok": true,
            "path": canonical_str,
            "created": false,
            "restarted": false,
            "questionId": q.id,
            "reply": format!(
                "Requested operator confirmation to add '{canonical_str}'. STOP HERE until the operator answers."
            ),
        }));
    }

    let mut created = false;
    if !existed && create {
        fs::create_dir_all(&canonical).map_err(err_str)?;
        created = true;
    }

    let attached = attach_folder(state, &task_id, &canonical_str, now)?;
    if created || attached {
        let msg = if created {
            format!("Folder created and attached (trust mode): {canonical_str}")
        } else {
            format!("Folder attached (trust mode): {canonical_str}")
        };
        append_task_message(
            &state.db,
            &task_id,
            "system",
            &msg,
            Some(&run_id),
            Some("directory_granted"),
            Some(reason),
            now,
        )
        .map_err(err_str)?;
        let out = task_to_json(state, &task);
        state.broadcast(&json!({ "type": "task.changed", "task": out }));
    }

    Ok(json!({
        "ok": true,
        "path": canonical_str,
        "created": created,
        "restarted": false,
        "reply": if created {
            format!("Created and attached '{canonical_str}'.")
        } else {
            format!("Attached '{canonical_str}'.")
        },
    }))
}

fn rpc_agent_project_add(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_run_id, _task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({
            "ok": false,
            "reason": "This session is not working on a task",
        }));
    };

    let raw_root = req_str(params, "root")?.trim();
    if raw_root.is_empty() || !Path::new(raw_root).is_absolute() {
        return Ok(json!({
            "ok": false,
            "reason": format!("'{raw_root}' must be an absolute directory path"),
        }));
    }

    let create_directory = opt_bool(params, "createDirectory").unwrap_or(false);
    let init_git = opt_bool(params, "initGit").unwrap_or(false);
    let canonical = canonical_path(raw_root);
    let root_str = canonical.to_string_lossy().into_owned();

    match fs::metadata(&canonical) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Ok(json!({
                "ok": false,
                "reason": format!("'{root_str}' exists and is not a directory"),
            }));
        }
        Err(_) => {
            if create_directory {
                if let Err(err) = fs::create_dir_all(&canonical) {
                    return Ok(json!({
                        "ok": false,
                        "reason": format!("could not create directory '{root_str}': {err}"),
                    }));
                }
            } else {
                return Ok(json!({
                    "ok": false,
                    "reason": format!("Directory '{root_str}' does not exist (pass createDirectory: true to create it)"),
                }));
            }
        }
    }

    let existing_rows = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, root, archived_at from projects where deleted_at is null",
            )?;
            let mut list = Vec::new();
            let mut iter = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                ))
            })?;
            for item in &mut iter {
                list.push(item?);
            }
            Ok(list)
        })
        .map_err(err_str)?;

    for (eid, eroot, archived_at) in existing_rows {
        if same_path(&eroot, &root_str) {
            if archived_at.is_none() {
                return Ok(json!({
                    "ok": false,
                    "reason": format!("project already registered at '{eroot}' ({eid})"),
                }));
            }
            let mut proj = state
                .db
                .get_project(&eid)
                .map_err(err_str)?
                .ok_or_else(|| format!("project '{eid}' not found"))?;
            proj.archived_at = None;
            if let Some(name) = opt_str(params, "name").map(str::trim).filter(|s| !s.is_empty()) {
                proj.name = name.to_string();
            }
            state.db.update_project(&proj).map_err(err_str)?;
            let out = project_to_json(&proj);
            state.broadcast(&json!({ "type": "project.changed", "project": out }));
            return Ok(json!({
                "ok": true,
                "restored": true,
                "project": out,
            }));
        }
    }

    if init_git && !canonical.join(".git").exists() {
        let out = run_git(&canonical, &["init"])?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Ok(json!({
                "ok": false,
                "reason": format!("git init failed: {}", stderr.trim()),
            }));
        }
    }

    let (mut config_val, config_path) = load_project_config(&canonical);
    if !config_val.is_object() {
        config_val = json!({});
    }
    let config_name = config_val
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned);

    if let Some(obj) = config_val.as_object_mut() {
        if let Some(checks) = params.and_then(|p| p.get("checks")).and_then(Value::as_array) {
            obj.insert("checks".to_string(), Value::Array(checks.clone()));
        }
        if let Some(policy) = params.and_then(|p| p.get("policy")).and_then(Value::as_object) {
            let entry = obj.entry("policy".to_string()).or_insert_with(|| json!({}));
            if let Some(existing_policy) = entry.as_object_mut() {
                for (k, v) in policy {
                    existing_policy.insert(k.clone(), v.clone());
                }
            }
        }
        if let Some(pool_size) = opt_u64(params, "poolSize") {
            if pool_size > 0 {
                obj.insert("poolSize".to_string(), json!(pool_size));
            }
        }
    }

    let name = opt_str(params, "name")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or(config_name)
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

    let mut project = state
        .db
        .insert_project(&NewProject {
            id,
            name,
            root: root_str,
            vcs,
            created_at: now_ms(),
        })
        .map_err(err_str)?;

    project.config_json = serde_json::to_string(&config_val).unwrap_or_else(|_| "{}".into());
    if let Some(cp) = config_path {
        project.config_path = Some(cp.to_string_lossy().into_owned());
    }
    state.db.update_project(&project).map_err(err_str)?;

    let out = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(json!({
        "ok": true,
        "restored": false,
        "project": out,
    }))
}

fn rpc_agent_project_update_settings(
    state: &RpcState,
    params: Option<&Value>,
) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_run_id, task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({
            "ok": false,
            "reason": "This session is not working on a task",
        }));
    };

    let mut project = if let Some(proj_ref) = opt_str(params, "project").filter(|s| !s.trim().is_empty()) {
        match resolve_active_project(state, proj_ref)? {
            Ok(p) => p,
            Err(reason) => return Ok(json!({ "ok": false, "reason": reason })),
        }
    } else {
        let task = state
            .db
            .get_task(&task_id)
            .map_err(err_str)?
            .ok_or_else(|| format!("task '{task_id}' not found"))?;
        let Some(pid) = task.project_id else {
            return Ok(json!({
                "ok": false,
                "reason": "This task has no project; pass 'project' explicitly",
            }));
        };
        match state.db.get_project(&pid).map_err(err_str)? {
            Some(p) if p.deleted_at.is_none() => p,
            _ => {
                return Ok(json!({
                    "ok": false,
                    "reason": format!("project '{pid}' not found"),
                }));
            }
        }
    };

    // Atomic validation before mutating any field.
    let new_name = if let Some(raw) = opt_str(params, "name") {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(json!({ "ok": false, "reason": "project name cannot be empty" }));
        }
        Some(trimmed.to_string())
    } else {
        None
    };

    if let Some(pool_size) = opt_u64(params, "poolSize") {
        if pool_size == 0 {
            return Ok(json!({ "ok": false, "reason": "poolSize must be at least 1" }));
        }
    }

    let policy_obj = params.and_then(|p| p.get("policy")).and_then(Value::as_object);
    let requested_target = opt_str(params, "landingTarget")
        .or_else(|| {
            policy_obj
                .and_then(|m| m.get("landingTarget"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(target) = requested_target {
        let repo_root = Path::new(&project.root);
        if project.vcs == "git" && repo_root.join(".git").exists() && !git_ref_exists(repo_root, target)? {
            return Ok(json!({
                "ok": false,
                "reason": format!("landing target branch '{target}' does not exist in {}", project.name),
            }));
        }
    }

    let mut config: Value =
        serde_json::from_str(&project.config_json).unwrap_or_else(|_| json!({}));
    if !config.is_object() {
        config = json!({});
    }
    if let Some(obj) = config.as_object_mut() {
        if let Some(checks) = params.and_then(|p| p.get("checks")) {
            obj.insert("checks".to_string(), checks.clone());
        }
        if let Some(post_landing) = params.and_then(|p| p.get("postLanding")) {
            obj.insert("postLanding".to_string(), post_landing.clone());
        }
        if let Some(pool_size) = opt_u64(params, "poolSize") {
            obj.insert("poolSize".to_string(), json!(pool_size));
        }
        if let Some(model) = opt_str(params, "defaultModel") {
            obj.insert("defaultModel".to_string(), json!(model));
        }
        if let Some(effort) = opt_str(params, "defaultEffort") {
            obj.insert("defaultEffort".to_string(), json!(effort));
        }
        if let Some(fp) = opt_str(params, "finishPolicy") {
            obj.insert("finishPolicy".to_string(), json!(fp));
        }
        if let Some(target) = requested_target {
            obj.insert("landingTarget".to_string(), json!(target));
        }
        if let Some(policy) = policy_obj {
            let entry = obj.entry("policy".to_string()).or_insert_with(|| json!({}));
            if !entry.is_object() {
                *entry = json!({});
            }
            if let Some(existing) = entry.as_object_mut() {
                for (k, v) in policy {
                    existing.insert(k.clone(), v.clone());
                }
            }
        }
    }

    if let Some(name) = new_name {
        project.name = name;
    }
    project.config_json = serde_json::to_string(&config).map_err(err_str)?;
    state.db.update_project(&project).map_err(err_str)?;

    let out = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(json!({
        "ok": true,
        "project": out,
    }))
}

fn rpc_agent_subtask_brief(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let include_closed = opt_bool(params, "includeClosed").unwrap_or(false);
    let Some((_run_id, parent_task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({
            "ok": false,
            "reply": "This session is not working on a task, so it has no subtasks.",
        }));
    };

    let children = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, seq, title, status, handoff_note
                   from tasks
                  where parent_task_id = ? and deleted_at is null
                  order by seq asc",
            )?;
            let mut rows = Vec::new();
            let mut iter = stmt.query_map((&parent_task_id,), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?;
            for item in &mut iter {
                rows.push(item?);
            }
            Ok(rows)
        })
        .map_err(err_str)?;

    let total = children.len();
    let mut open = 0usize;
    let mut running = 0usize;
    let mut waiting = 0usize;
    let mut completed = 0usize;
    let mut failed = 0usize;
    let mut cancelled = 0usize;
    let mut lines = Vec::new();
    let mut child_json = Vec::new();

    for (id, seq, title, status, handoff_note) in &children {
        let is_closed = matches!(status.as_str(), "completed" | "failed" | "cancelled");
        match status.as_str() {
            "running" | "assigned" => running += 1,
            "blocked" | "awaiting_human" | "paused_user" | "paused_quota" => {
                open += 1;
                waiting += 1;
            }
            "ready" | "scheduled" | "landing_queued" | "cancelling" => open += 1,
            "completed" => completed += 1,
            "failed" => failed += 1,
            "cancelled" => cancelled += 1,
            _ => open += 1,
        }
        if include_closed || !is_closed {
            lines.push(format!("- t{seq} [{status}] {title}"));
            child_json.push(json!({
                "id": id,
                "seq": seq,
                "title": title,
                "status": status,
                "handoffNote": handoff_note,
            }));
        }
    }

    let headline = format!(
        "{total} subtask(s): {running} running, {open} open, {waiting} waiting, {completed} completed, {failed} failed, {cancelled} cancelled"
    );
    let body = if lines.is_empty() {
        if total == 0 {
            "No child subtasks filed.".to_string()
        } else {
            "All subtasks are settled (pass includeClosed: true to list them).".to_string()
        }
    } else {
        lines.join("\n")
    };
    let reply = format!("{headline}\n{body}");
    let alarm = load_subtask_alarm(state, &parent_task_id)?;

    Ok(json!({
        "ok": true,
        "headline": headline,
        "body": body,
        "reply": reply,
        "counts": {
            "total": total,
            "open": open,
            "running": running,
            "waiting": waiting,
            "completed": completed,
            "failed": failed,
            "cancelled": cancelled,
        },
        "children": child_json,
        "alarm": alarm,
    }))
}

fn rpc_agent_subtask_brief_alarm(
    state: &RpcState,
    params: Option<&Value>,
) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((_run_id, parent_task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({
            "ok": false,
            "reply": "This session is not working on a task, so it cannot configure a subtask brief alarm.",
        }));
    };

    let enabled = opt_bool(params, "enabled").unwrap_or(true);
    let raw_interval = opt_i64(params, "intervalMinutes").unwrap_or(DEFAULT_ALARM_INTERVAL_MINUTES);
    let interval_minutes = raw_interval.clamp(MIN_ALARM_INTERVAL_MINUTES, MAX_ALARM_INTERVAL_MINUTES);
    let early_on_settle = opt_bool(params, "earlyOnSettle").unwrap_or(true);
    let now = now_ms();
    let next_brief_at = now + interval_minutes * 60_000;

    let settled_ids: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from tasks
                  where parent_task_id = ?
                    and deleted_at is null
                    and status in ('completed', 'failed', 'cancelled')
                  order by seq asc",
            )?;
            let mut out = Vec::new();
            let mut iter = stmt.query_map((&parent_task_id,), |r| r.get::<_, String>(0))?;
            for item in &mut iter {
                out.push(item?);
            }
            Ok(out)
        })
        .map_err(err_str)?;
    let settled_json = serde_json::to_string(&settled_ids).unwrap_or_else(|_| "[]".to_string());
    let enabled_int = if enabled { 1i64 } else { 0i64 };
    let early_int = if early_on_settle { 1i64 } else { 0i64 };

    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into delegation_brief_alarms
                    (task_id, enabled, interval_minutes, early_on_settle, last_brief_at,
                     next_brief_at, reported_settled_json, created_at, updated_at)
                 values (?, ?, ?, ?, null, ?, ?, ?, ?)
                 on conflict(task_id) do update set
                     enabled = excluded.enabled,
                     interval_minutes = excluded.interval_minutes,
                     early_on_settle = excluded.early_on_settle,
                     next_brief_at = excluded.next_brief_at,
                     reported_settled_json = excluded.reported_settled_json,
                     updated_at = excluded.updated_at",
                (
                    &parent_task_id,
                    enabled_int,
                    interval_minutes,
                    early_int,
                    next_brief_at,
                    &settled_json,
                    now,
                    now,
                ),
            )?;
            Ok(())
        })
        .map_err(err_str)?;

    let alarm = load_subtask_alarm(state, &parent_task_id)?;
    let reply = if enabled {
        format!("Subtask brief alarm set to every {interval_minutes} minute(s) (earlyOnSettle: {early_on_settle}).")
    } else {
        "Subtask brief alarm disabled.".to_string()
    };

    Ok(json!({
        "ok": true,
        "reply": reply,
        "alarm": alarm,
    }))
}

fn rpc_agent_debate_round(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((run_id, parent_task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({
            "ok": false,
            "reply": "This session is not working on a task, so it cannot run a debate round.",
        }));
    };

    let mut parent = state
        .db
        .get_task(&parent_task_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{parent_task_id}' not found"))?;

    if parent.kind != "debate" || parent.debate_json.is_none() {
        return Ok(json!({
            "ok": false,
            "reply": format!("t{} is not a Debate task. This tool is only for a debate's organizer.", parent.seq),
        }));
    }

    let wants_continue = opt_bool(params, "continue").unwrap_or(false);
    let wants_converge = opt_bool(params, "converged").unwrap_or(false);
    if wants_continue == wants_converge {
        return Ok(json!({
            "ok": false,
            "reply": "call this with exactly one of `continue` or `converged`, not both and not neither.",
        }));
    }

    let mut debate: Value = parent
        .debate_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| json!({ "round": 1 }));
    let current_round = debate.get("round").and_then(Value::as_i64).unwrap_or(1);
    let max_rounds = debate
        .get("maxRounds")
        .or_else(|| debate.get("rounds"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let exchange = debate
        .get("exchange")
        .and_then(Value::as_str)
        .unwrap_or("digest");
    let roster_len = debate
        .get("seats")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let now = now_ms();

    let mut seats = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, seq from tasks where parent_task_id = ? and deleted_at is null order by seq asc",
            )?;
            let mut out = Vec::new();
            let mut iter = stmt.query_map((&parent.id,), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?;
            for item in &mut iter {
                out.push(item?);
            }
            Ok(out)
        })
        .map_err(err_str)?;
    if roster_len > 0 && seats.len() > roster_len {
        seats.truncate(roster_len);
    }

    if wants_continue {
        if max_rounds > 0 && current_round >= max_rounds {
            return Ok(json!({
                "ok": false,
                "reply": format!("Maximum debate rounds ({max_rounds}) reached; call with converged."),
            }));
        }
        if seats.is_empty() {
            return Ok(json!({
                "ok": false,
                "reply": "No debate seats found for this task.",
            }));
        }

        let prior_positions: Vec<Option<String>> = seats
            .iter()
            .map(|(seat_id, _)| {
                state
                    .db
                    .read(|conn| {
                        let mut stmt = conn.prepare(
                            "select text from task_messages
                              where task_id = ? and role = 'agent'
                              order by ts desc, id desc limit 1",
                        )?;
                        let mut rows = stmt.query((seat_id,))?;
                        match rows.next()? {
                            Some(r) => Ok(Some(r.get::<_, String>(0)?)),
                            None => Ok(None),
                        }
                    })
                    .ok()
                    .flatten()
            })
            .collect();

        let new_round = current_round + 1;
        let briefs = params.and_then(|p| p.get("briefs")).and_then(Value::as_array);

        for (idx, (seat_id, seat_seq)) in seats.iter().enumerate() {
            let brief_text = briefs
                .and_then(|arr| {
                    arr.iter()
                        .find(|item| {
                            item.get("seat").and_then(Value::as_i64) == Some((idx + 1) as i64)
                                || item.get("taskId").and_then(Value::as_str)
                                    == Some(seat_id.as_str())
                                || item.get("seq").and_then(Value::as_i64) == Some(*seat_seq)
                        })
                        .or_else(|| arr.get(idx))
                })
                .and_then(|item| {
                    item.as_str()
                        .or_else(|| item.get("brief").and_then(Value::as_str))
                        .or_else(|| item.get("prompt").and_then(Value::as_str))
                        .or_else(|| item.get("text").and_then(Value::as_str))
                })
                .map(str::trim)
                .filter(|s| !s.is_empty());

            let mut msg_parts = vec![match brief_text {
                Some(text) => format!("Round {new_round} brief:\n{text}"),
                None => format!("Round {new_round} is open. Share your updated position."),
            }];
            if let Some(own) = prior_positions.get(idx).and_then(Option::as_deref) {
                msg_parts.push(format!(
                    "Your own position from the previous round, verbatim:\n{own}"
                ));
            }
            if exchange == "full" {
                let others: Vec<String> = seats
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != idx)
                    .map(|(j, (_, other_seq))| {
                        let body = prior_positions
                            .get(j)
                            .and_then(Option::as_deref)
                            .unwrap_or("(no position recorded)");
                        format!("--- Seat {} (t{other_seq}) said:\n{body}", j + 1)
                    })
                    .collect();
                if !others.is_empty() {
                    msg_parts.push(format!(
                        "What the others argued, verbatim and unedited:\n\n{}",
                        others.join("\n\n")
                    ));
                }
            }
            let msg = msg_parts.join("\n\n");
            append_task_message(&state.db, seat_id, "human", &msg, Some(&run_id), Some("debate_brief"), None, now)
                .map_err(err_str)?;
            let updated_seat = set_status(
                &state.db,
                seat_id,
                TaskStatus::Ready,
                StatusExtra::default(),
                now,
            )
            .map_err(err_str)?;
            // Ensure the organizer remains blocked until every seat settles, and wakes automatically
            // via `set_status` -> `admit_dependents`.
            let _ = add_dependency(
                &state.db,
                &parent.id,
                seat_id,
                DependencyRequirement::Settled,
            );
            let seat_out = task_to_json(state, &updated_seat);
            state.broadcast(&json!({ "type": "task.changed", "task": seat_out }));
        }

        if let Some(obj) = debate.as_object_mut() {
            obj.insert("round".to_string(), json!(new_round));
        }
        parent.debate_json = Some(serde_json::to_string(&debate).map_err(err_str)?);
        parent.updated_at = now;
        state.db.update_task(&parent).map_err(err_str)?;

        let updated_parent = set_status(
            &state.db,
            &parent.id,
            TaskStatus::Blocked,
            StatusExtra {
                hold_reason: Some(Some(format!("Waiting for debate round {new_round}"))),
                ..Default::default()
            },
            now,
        )
        .map_err(err_str)?;
        let parent_out = task_to_json(state, &updated_parent);
        state.broadcast(&json!({ "type": "task.changed", "task": parent_out }));
        state.nudge_scheduler();

        return Ok(json!({
            "ok": true,
            "round": new_round,
            "reply": format!(
                "Round {new_round} is open: every seat has your brief and is answering it. STOP NOW — you will be restarted when every seat answers."
            ),
        }));
    }

    // wants_converge == true
    let agreement = opt_str(params, "agreement").unwrap_or("").trim();
    if agreement.is_empty() {
        return Ok(json!({
            "ok": false,
            "reply": "agreement cannot be empty when converging a debate.",
        }));
    }
    let dissent = opt_str(params, "dissent").unwrap_or("").trim();
    let confidence = opt_str(params, "confidence").unwrap_or("").trim();
    let unresolved = opt_str(params, "unresolved").unwrap_or("").trim();

    let mut sections = vec![format!("## Agreement\n{agreement}")];
    if !dissent.is_empty() {
        sections.push(format!("## Dissent\n{dissent}"));
    }
    if !confidence.is_empty() {
        sections.push(format!("## Confidence\n{confidence}"));
    }
    if !unresolved.is_empty() {
        sections.push(format!("## Unresolved\n{unresolved}"));
    }
    let rendered = sections.join("\n\n");

    append_task_message(&state.db, &parent.id, "agent", &rendered, Some(&run_id), Some("debate_agreement"), None, now)
        .map_err(err_str)?;

    let options: Vec<Value> = DEBATE_VERDICTS
        .iter()
        .map(|(id, label, detail)| json!({ "id": id, "label": label, "detail": detail }))
        .collect();

    let q = create_question_with_timing(
        &state.db,
        NewQuestionInput {
            id: None,
            session_id: session_id.to_string(),
            run_id: Some(run_id),
            task_id: Some(parent.id.clone()),
            project_id: parent.project_id.clone(),
            origin: "debate".to_string(),
            kind: "choice".to_string(),
            question: format!(
                "{} agent(s) debated over {current_round} round(s). The organizer reports:\n\n{rendered}\n\nChoose what happens next. Nothing is built and nothing is landed until you do.",
                seats.len()
            ),
            header: Some(format!("t{}: the debate has an answer — what now?", parent.seq)),
            options_json: Some(Value::Array(options).to_string()),
            wait_ms: None,
            action_json: None,
        },
        None,
        Some(now),
        now,
    )
    .map_err(err_str)?;

    let q_val = super::workflow::question_record_to_json(&q);
    state.broadcast(&json!({ "type": "question.opened", "question": q_val.clone() }));
    state.broadcast(&json!({ "type": "question.parked", "question": q_val }));
    if parent.status == "running" {
        let short_q = super::workflow::truncate_chars(&q.question, 300);
        if let Ok(updated) = set_status(
            &state.db,
            &parent.id,
            TaskStatus::AwaitingHuman,
            StatusExtra {
                assignee: Some(Some("human".to_string())),
                hold_reason: Some(Some(format!(
                    "the agent asked and is waiting on you: {short_q}"
                ))),
                ..Default::default()
            },
            now,
        ) {
            let out = task_to_json(state, &updated);
            state.broadcast(&json!({ "type": "task.changed", "task": out }));
        }
    }
    Ok(json!({
        "ok": true,
        "questionId": q.id,
        "reply": "Your agreement is on the thread and the operator has the five-way card. STOP HERE.",
    }))
}

fn rpc_agent_land(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((run_id, task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({
            "ok": false,
            "reason": "this session is not working on a task",
        }));
    };

    let mut task = state
        .db
        .get_task(&task_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{task_id}' not found"))?;

    if task.kind != "conversation" {
        return Ok(json!({
            "ok": false,
            "reason": format!("t{} is not a conversation; use task_complete to finish a work task", task.seq),
        }));
    }

    let Some(project_id) = task.project_id.as_deref() else {
        return Ok(json!({ "ok": false, "reason": "task has no project attached" }));
    };
    let Some(project) = state.db.get_project(project_id).map_err(err_str)? else {
        return Ok(json!({ "ok": false, "reason": format!("project '{project_id}' not found") }));
    };
    let Some(branch) = task.branch.clone().filter(|b| !b.trim().is_empty()) else {
        return Ok(json!({ "ok": false, "reason": "conversation has no task branch to land" }));
    };

    let repo_root = Path::new(&project.root);
    if !repo_root.join(".git").exists() {
        return Ok(json!({ "ok": false, "reason": "project root is not a git repository" }));
    }

    let branch_ref = format!("refs/heads/{branch}");
    if !run_git(repo_root, &["rev-parse", "--verify", "--quiet", &branch_ref])?.status.success() {
        return Ok(json!({
            "ok": false,
            "reason": format!("branch '{branch}' does not exist in {}", project.name),
        }));
    }

    let target = task
        .landing_target
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| project_landing_target(&project));

    if !git_ref_exists(repo_root, &target)? {
        return Ok(json!({
            "ok": false,
            "reason": format!("landing target '{target}' does not exist in {}", project.name),
        }));
    }

    // Refuse landing if any completed delegated child branch is neither merged nor set aside.
    let set_aside: HashSet<String> = params
        .and_then(|p| p.get("setAside"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.as_i64()
                        .map(|n| format!("t{n}"))
                        .or_else(|| v.as_str().map(|s| s.trim().to_ascii_lowercase()))
                })
                .collect()
        })
        .unwrap_or_default();

    let children = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select seq, branch from tasks
                  where parent_task_id = ? and deleted_at is null and status = 'completed' and branch is not null",
            )?;
            let mut out = Vec::new();
            let mut iter = stmt.query_map((&task.id,), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for item in &mut iter {
                out.push(item?);
            }
            Ok(out)
        })
        .map_err(err_str)?;

    for (child_seq, child_branch) in children {
        let key_t = format!("t{child_seq}");
        let key_num = child_seq.to_string();
        if set_aside.contains(&key_t) || set_aside.contains(&key_num) {
            continue;
        }
        let is_ancestor = run_git(
            repo_root,
            &["merge-base", "--is-ancestor", &child_branch, &branch],
        )?
        .status
        .success();
        if !is_ancestor {
            return Ok(json!({
                "ok": false,
                "reason": format!("completed delegated piece t{child_seq} ({child_branch}) is not merged into {branch}; merge it or pass setAside"),
            }));
        }
    }

    let range = format!("{target}..{branch}");
    let count_out = run_git(repo_root, &["rev-list", "--count", &range])?;
    if !count_out.status.success() {
        let stderr = String::from_utf8_lossy(&count_out.stderr);
        return Ok(json!({
            "ok": false,
            "reason": format!("could not compare {branch} against {target}: {}", stderr.trim()),
        }));
    }
    let commits_ahead: i64 = String::from_utf8_lossy(&count_out.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    if commits_ahead <= 0 {
        return Ok(json!({
            "ok": false,
            "reason": format!("branch '{branch}' has no commits ahead of '{target}' to land"),
        }));
    }

    let base_sha = String::from_utf8_lossy(&run_git(repo_root, &["merge-base", &target, &branch])?.stdout)
        .trim()
        .to_string();
    let head_sha = String::from_utf8_lossy(&run_git(repo_root, &["rev-parse", &branch])?.stdout)
        .trim()
        .to_string();

    let finish_policy = opt_str(params, "finishPolicy")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(task.finish_policy.as_str())
        .to_string();

    match finish_policy.as_str() {
        "local-merge" => {
            let status_out = run_git(repo_root, &["status", "--porcelain"])?;
            if !status_out.stdout.is_empty() {
                return Ok(json!({
                    "ok": false,
                    "reason": "project working tree is dirty; commit or stash changes before local-merge",
                }));
            }
            let checkout = run_git(repo_root, &["checkout", &target])?;
            if !checkout.status.success() {
                let stderr = String::from_utf8_lossy(&checkout.stderr);
                return Ok(json!({
                    "ok": false,
                    "reason": format!("git checkout {target} failed: {}", stderr.trim()),
                }));
            }
            let merge = run_git(repo_root, &["merge", "--no-edit", &branch])?;
            if !merge.status.success() {
                let _ = run_git(repo_root, &["merge", "--abort"]);
                let stderr = String::from_utf8_lossy(&merge.stderr);
                return Ok(json!({
                    "ok": false,
                    "reason": format!("merge conflict merging {branch} into {target}: {}", stderr.trim()),
                }));
            }
        }
        "branch-only" | "report-only" => {}
        "pull-request" | "merge-and-push" => {
            return Ok(json!({
                "ok": false,
                "reason": format!("finishPolicy '{finish_policy}' requires explicit operator remote push approval"),
            }));
        }
        other => {
            return Ok(json!({
                "ok": false,
                "reason": format!("unsupported finishPolicy '{other}'"),
            }));
        }
    }

    let now = now_ms();
    task.landed_base_sha = Some(base_sha.clone());
    task.landed_head_sha = Some(head_sha.clone());
    task.updated_at = now;
    state.db.update_task(&task).map_err(err_str)?;

    if let Some(summary) = opt_str(params, "summary").map(str::trim).filter(|s| !s.is_empty()) {
        append_task_message(&state.db, &task.id, "agent", summary, Some(&run_id), Some("landed"), None, now)
            .map_err(err_str)?;
    }

    let out = task_to_json(state, &task);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    Ok(json!({
        "ok": true,
        "branch": branch,
        "target": target,
        "baseSha": base_sha,
        "headSha": head_sha,
        "commitsAhead": commits_ahead,
        "finishPolicy": finish_policy,
    }))
}

// =========================================================================== B. session.* (4)

fn rpc_session_write(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let data = req_str(params, "data")?;
    state
        .sessions
        .write_input(id, data.as_bytes())
        .map_err(err_str)?;
    Ok(json!({ "ok": true, "id": id, "bytes": data.len() }))
}

fn rpc_session_resize(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let cols_raw = opt_u64(params, "cols")
        .ok_or_else(|| "missing or invalid 'cols' param".to_string())?;
    let rows_raw = opt_u64(params, "rows")
        .ok_or_else(|| "missing or invalid 'rows' param".to_string())?;
    if cols_raw == 0 || rows_raw == 0 {
        return Err("'cols' and 'rows' must be positive integers".to_string());
    }
    let cols = cols_raw.min(u16::MAX as u64) as u16;
    let rows = rows_raw.min(u16::MAX as u64) as u16;
    state.sessions.resize(id, cols, rows).map_err(err_str)?;
    Ok(json!({ "ok": true, "id": id, "cols": cols, "rows": rows }))
}

fn rpc_session_streamlog(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let live = state.sessions.get(id);
    let db_row = if live.is_none() {
        state.db.get_session(id).map_err(err_str)?
    } else {
        None
    };

    if live.is_none() && db_row.is_none() {
        return Err(format!("session '{id}' not found"));
    }

    let base_ts = live
        .as_ref()
        .map(|s| s.started_at)
        .or_else(|| db_row.as_ref().map(|s| s.started_at))
        .unwrap_or_else(now_ms);

    let mut lines = Vec::new();
    let mut seq = 0u64;

    if let Some(scroll) = state.sessions.scrollback(id) {
        for raw in scroll.lines() {
            if !raw.is_empty() {
                seq += 1;
                lines.push(json!({
                    "seq": seq,
                    "ts": base_ts,
                    "kind": "output",
                    "text": raw,
                }));
            }
        }
    }

    if let Some(diag) = state.sessions.diagnostics(id) {
        for raw in diag.lines() {
            if !raw.is_empty() {
                seq += 1;
                lines.push(json!({
                    "seq": seq,
                    "ts": base_ts,
                    "kind": "diagnostic",
                    "text": raw,
                }));
            }
        }
    }

    if lines.is_empty() {
        if let Some(run_id) = live.as_ref().and_then(|s| s.run_id.as_deref()) {
            let activity: Option<String> = state
                .db
                .read(|conn| {
                    let mut stmt = conn.prepare("select activity_json from runs where id = ?")?;
                    let mut rows = stmt.query((run_id,))?;
                    match rows.next()? {
                        Some(r) => Ok(r.get::<_, Option<String>>(0)?),
                        None => Ok(None),
                    }
                })
                .ok()
                .flatten();
            if let Some(raw_json) = activity {
                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&raw_json) {
                    for entry in arr {
                        seq += 1;
                        let ts = entry.get("ts").and_then(Value::as_i64).unwrap_or(base_ts);
                        let text = entry
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        lines.push(json!({
                            "seq": seq,
                            "ts": ts,
                            "kind": "activity",
                            "text": text,
                        }));
                    }
                }
            }
        }
    }

    Ok(json!({ "id": id, "lines": lines }))
}

fn rpc_session_attach(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    if let Some(rec) = state.sessions.get(id) {
        return Ok(session_record_to_json(&rec, true));
    }
    let Some(row) = state.db.get_session(id).map_err(err_str)? else {
        return Err(format!("session '{id}' not found"));
    };
    if row.state == "closed" && row.vendor_session_id.is_none() {
        return Err(format!("session '{id}' is closed and cannot be attached"));
    }
    let mut out = db_session_to_json(&row);
    out["attached"] = Value::Bool(true);
    Ok(out)
}

// =========================================================================== C. approval.* (3)

fn rpc_approval_request(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = opt_str(params, "sessionId").unwrap_or("");
    let tool = req_str(params, "tool")?;
    let origin_explicit = opt_str(params, "origin");
    let origin = origin_explicit.unwrap_or("tool_gate").to_string();
    let target = opt_str(params, "target")
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let summary = opt_str(params, "summary")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| match target.as_deref() {
            Some(t) => format!("{tool} {t}"),
            None => tool.to_string(),
        });

    let open_run = if session_id.is_empty() {
        None
    } else {
        open_run_for_session(state, session_id)?
    };
    let run_id = opt_str(params, "runId")
        .map(ToOwned::to_owned)
        .or_else(|| open_run.as_ref().map(|(rid, _, _)| rid.clone()));
    let task_id = opt_str(params, "taskId")
        .map(ToOwned::to_owned)
        .or_else(|| open_run.as_ref().map(|(_, tid, _)| tid.clone()));
    let project_id = opt_str(params, "projectId")
        .map(ToOwned::to_owned)
        .or_else(|| {
            task_id
                .as_deref()
                .and_then(|tid| state.db.get_task(tid).ok().flatten())
                .and_then(|t| t.project_id)
        });
    let workspace_root = opt_str(params, "workspaceRoot")
        .map(ToOwned::to_owned)
        .or_else(|| {
            project_id
                .as_deref()
                .and_then(|pid| state.db.get_project(pid).ok().flatten())
                .map(|p| p.root)
        });

    let eval = super::workflow::evaluate_approval(
        state,
        project_id.as_deref(),
        tool,
        target.as_deref(),
        workspace_root.as_deref(),
    )?;

    let now = now_ms();
    let rec = record_approval(
        &state.db,
        NewApprovalInput {
            id: None,
            session_id: session_id.to_string(),
            run_id,
            task_id,
            project_id,
            origin,
            tool: tool.to_string(),
            target,
            summary,
            policy_result: eval.effect,
            matched_rule: eval.matched_rule.clone(),
            deadline_at: None,
            escalate_after_ms: DEFAULT_ESCALATE_AFTER_MS,
        },
        now,
    )
    .map_err(err_str)?;

    match eval.effect {
        RuleEffect::Allow => {
            let _ = answer_approval(&state.db, &rec.id, "allow", "policy", now);
            let answered_val = super::workflow::get_approval_record(state, &rec.id)?
                .and_then(|r| serde_json::to_value(r).ok())
                .unwrap_or_else(|| serde_json::to_value(&rec).unwrap_or_else(|_| json!({})));
            state.broadcast(&json!({ "type": "approval.opened", "approval": answered_val.clone() }));
            state.broadcast(&json!({
                "type": "approval.answered",
                "approval": answered_val,
                "id": rec.id,
                "answer": "allow",
                "decision": "allow",
            }));
            Ok(json!({
                "decision": "allow",
                "approvalId": rec.id,
                "matchedRule": eval.matched_rule,
            }))
        }
        RuleEffect::Deny => {
            let _ = answer_approval(&state.db, &rec.id, "deny", "policy", now);
            let answered_val = super::workflow::get_approval_record(state, &rec.id)?
                .and_then(|r| serde_json::to_value(r).ok())
                .unwrap_or_else(|| serde_json::to_value(&rec).unwrap_or_else(|_| json!({})));
            state.broadcast(&json!({ "type": "approval.opened", "approval": answered_val.clone() }));
            state.broadcast(&json!({
                "type": "approval.answered",
                "approval": answered_val,
                "id": rec.id,
                "answer": "deny",
                "decision": "deny",
            }));
            let reason = match eval.matched_rule.as_deref() {
                Some(rule_id) => format!("Denied by approval rule {rule_id}"),
                None => "Denied by approval policy".to_string(),
            };
            Ok(json!({
                "decision": "deny",
                "reason": reason,
                "approvalId": rec.id,
                "matchedRule": eval.matched_rule,
            }))
        }
        RuleEffect::Ask => {
            let rec_val = serde_json::to_value(&rec).map_err(err_str)?;
            let should_wait = opt_bool(params, "wait").unwrap_or(origin_explicit.is_some());

            if !should_wait || !super::workflow::can_block_wait() {
                state.broadcast(&json!({
                    "type": "approval.opened",
                    "approval": rec_val.clone(),
                }));
                state.broadcast(&json!({
                    "type": "approval.asked",
                    "approval": rec_val,
                }));
                return Ok(json!({
                    "decision": "ask",
                    "pending": true,
                    "reason": "Pending operator approval",
                    "approvalId": rec.id,
                    "matchedRule": eval.matched_rule,
                }));
            }

            let waiter_key = format!("{}{}", super::workflow::APPROVAL_WAITER_PREFIX, rec.id);
            let (tx, rx) = oneshot::channel::<Value>();
            if let Ok(mut waiters) = state.question_waiters.lock() {
                waiters.insert(waiter_key.clone(), tx);
            }
            state.broadcast(&json!({
                "type": "approval.opened",
                "approval": rec_val.clone(),
            }));
            state.broadcast(&json!({
                "type": "approval.asked",
                "approval": rec_val,
            }));

            let timeout_ms = opt_u64(params, "waitTimeoutMs").unwrap_or(DEFAULT_APPROVAL_WAIT_MS);
            let outcome = super::workflow::wait_on_oneshot(
                state,
                &waiter_key,
                rx,
                Duration::from_millis(timeout_ms),
            );

            match outcome {
                super::workflow::WaitOutcome::Answered(val) => {
                    let decision = val
                        .get("decision")
                        .and_then(Value::as_str)
                        .unwrap_or("deny");
                    if decision == "deny" {
                        Ok(json!({
                            "decision": "deny",
                            "reason": "Warmstart policy or the operator declined.",
                            "approvalId": rec.id,
                        }))
                    } else {
                        Ok(json!({
                            "decision": "allow",
                            "approvalId": rec.id,
                        }))
                    }
                }
                super::workflow::WaitOutcome::TimedOut
                | super::workflow::WaitOutcome::Shutdown => {
                    let _ = answer_approval(&state.db, &rec.id, "deny", "timeout", now_ms());
                    let answered_val = super::workflow::get_approval_record(state, &rec.id)?
                        .and_then(|r| serde_json::to_value(r).ok())
                        .unwrap_or_else(|| json!({ "id": rec.id, "answer": "deny" }));
                    state.broadcast(&json!({
                        "type": "approval.answered",
                        "approval": answered_val,
                        "id": rec.id,
                        "answer": "deny",
                        "decision": "deny",
                    }));
                    Ok(json!({
                        "decision": "deny",
                        "reason": "Warmstart policy or the operator declined.",
                        "approvalId": rec.id,
                    }))
                }
            }
        }
    }
}

fn rpc_approval_rules(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = opt_str(params, "projectId").filter(|s| !s.trim().is_empty());
    let rules = list_rules(&state.db, project_id).map_err(err_str)?;
    serde_json::to_value(rules).map_err(err_str)
}

fn rpc_approval_remove_rule(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let removed = remove_rule(&state.db, id).map_err(err_str)?;
    if !removed {
        return Err(format!("approval rule '{id}' not found"));
    }
    state.broadcast(&json!({ "type": "approval.ruleRemoved", "id": id }));
    Ok(json!({ "ok": true, "id": id, "removed": true }))
}

// =========================================================================== D. worker.* (2)

fn rpc_worker_set_credits_intent(
    state: &RpcState,
    params: Option<&Value>,
) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let asked = params
        .and_then(|p| p.get("asked"))
        .and_then(Value::as_bool)
        .ok_or_else(|| "missing or invalid boolean 'asked' param".to_string())?;

    let mut worker = state
        .db
        .get_worker(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("worker '{id}' not found"))?;
    let now = now_ms();
    let intent = json!({ "asked": asked, "at": now });
    worker.credits_intent_json = Some(intent.to_string());
    state.db.update_worker(&worker).map_err(err_str)?;

    let mut out = worker_to_json(&worker);
    out["creditsIntent"] = intent;
    state.broadcast(&json!({ "type": "worker.changed", "worker": out }));
    Ok(out)
}

fn rpc_worker_reorder(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let raw_ids = params
        .and_then(|p| p.get("ids"))
        .and_then(Value::as_array)
        .ok_or_else(|| "missing array 'ids' param".to_string())?;

    let existing_ids = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from workers where retired_at is null order by sort_order asc, created_at asc",
            )?;
            let mut out = Vec::new();
            let mut iter = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for item in &mut iter {
                out.push(item?);
            }
            Ok(out)
        })
        .map_err(err_str)?;

    let valid: HashSet<&str> = existing_ids.iter().map(String::as_str).collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut ordered: Vec<String> = Vec::with_capacity(existing_ids.len());

    for val in raw_ids {
        if let Some(id) = val.as_str() {
            if valid.contains(id) && seen.insert(id.to_string()) {
                ordered.push(id.to_string());
            }
        }
    }
    for id in existing_ids {
        if seen.insert(id.clone()) {
            ordered.push(id);
        }
    }

    state
        .db
        .write(|tx| {
            for (idx, id) in ordered.iter().enumerate() {
                tx.execute(
                    "update workers set sort_order = ? where id = ?",
                    (idx as i64, id),
                )?;
            }
            Ok(())
        })
        .map_err(err_str)?;

    let mut out = Vec::with_capacity(ordered.len());
    for id in &ordered {
        if let Some(w) = state.db.get_worker(id).map_err(err_str)? {
            out.push(worker_to_json(&w));
        }
    }

    state.broadcast(&json!({ "type": "workers.reordered", "ids": ordered }));
    Ok(Value::Array(out))
}

// =========================================================================== E. log.* (2)

fn rpc_log_files(state: &RpcState) -> Result<Value, String> {
    let logs_dir = DaemonPaths::new(state.data_dir.clone()).logs();
    let dir_str = logs_dir.to_string_lossy().into_owned();
    let files: Vec<Value> = list_log_file_entries(&logs_dir)
        .into_iter()
        .map(|(name, path, bytes, modified_at)| {
            json!({
                "name": name,
                "path": path.to_string_lossy().into_owned(),
                "bytes": bytes,
                "modifiedAt": modified_at,
            })
        })
        .collect();
    Ok(json!({ "directory": dir_str, "files": files }))
}

fn rpc_log_tail(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let limit = opt_u64(params, "limit")
        .map(|n| (n as usize).clamp(1, MAX_LOG_LIMIT))
        .unwrap_or(DEFAULT_LOG_LIMIT);
    let min_rank = match opt_str(params, "level").filter(|s| !s.trim().is_empty()) {
        Some(lvl) => match log_level_rank(lvl) {
            Some(r) => Some(r),
            None => {
                return Err(format!(
                    "invalid log level '{lvl}'; expected debug, info, warn, or error"
                ));
            }
        },
        None => None,
    };

    let logs_dir = DaemonPaths::new(state.data_dir.clone()).logs();
    let target_path = if let Some(requested_file) = opt_str(params, "file") {
        if requested_file.is_empty()
            || requested_file.contains('\0')
            || requested_file.contains('/')
            || requested_file.contains('\\')
            || requested_file.contains("..")
            || Path::new(requested_file).is_absolute()
        {
            return Err("invalid log file path".to_string());
        }
        if !logs_dir.exists() {
            return Err("invalid log file path".to_string());
        }
        let logs_canon = canonical_path(&logs_dir);
        let candidate = logs_dir.join(requested_file);
        let candidate_canon = canonical_path(&candidate);
        if !within_path(&logs_canon, &candidate_canon) || same_path(&logs_canon, &candidate_canon) {
            return Err("invalid log file path".to_string());
        }
        if !candidate_canon.is_file() {
            return Err(format!("log file '{requested_file}' not found"));
        }
        candidate_canon
    } else {
        let entries = list_log_file_entries(&logs_dir);
        let chosen = entries
            .iter()
            .find(|(name, _, _, _)| name.eq_ignore_ascii_case("orchestratord.log"))
            .or_else(|| entries.first());
        let Some((_, path, _, _)) = chosen else {
            return Ok(json!([]));
        };
        path.clone()
    };

    let fallback_ts = fs::metadata(&target_path)
        .and_then(|m| m.modified())
        .map(system_time_to_ms)
        .unwrap_or(0);
    let content = fs::read_to_string(&target_path).map_err(err_str)?;

    let mut parsed: Vec<Value> = Vec::new();
    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let (ts, level, message) = parse_log_line(line, fallback_ts);
        if let Some(min_r) = min_rank {
            let entry_r = log_level_rank(&level).unwrap_or(1);
            if entry_r < min_r {
                continue;
            }
        }
        parsed.push(json!({
            "ts": ts,
            "level": level,
            "message": message,
        }));
    }

    if parsed.len() > limit {
        let start = parsed.len() - limit;
        parsed.drain(0..start);
    }
    Ok(Value::Array(parsed))
}

// =========================================================================== F. misc (4)

fn rpc_question_for_task(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let task_id = req_str(params, "taskId")?;
    let records = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, session_id, run_id, task_id, project_id, origin, kind, question,
                        header, options_json, asked_at, deadline_at, answered_at, answer_json,
                        answered_by, parked_at, action_json
                   from questions
                  where task_id = ?
                  order by asked_at desc, rowid desc",
            )?;
            let mut out = Vec::new();
            let mut rows = stmt.query((task_id,))?;
            while let Some(row) = rows.next()? {
                out.push(QuestionRecord {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    run_id: row.get(2)?,
                    task_id: row.get(3)?,
                    project_id: row.get(4)?,
                    origin: row.get(5)?,
                    kind: row.get(6)?,
                    question: row.get(7)?,
                    header: row.get(8)?,
                    options_json: row.get(9)?,
                    asked_at: row.get(10)?,
                    deadline_at: row.get(11)?,
                    answered_at: row.get(12)?,
                    answer_json: row.get(13)?,
                    answered_by: row.get(14)?,
                    parked_at: row.get(15)?,
                    action_json: row.get(16)?,
                });
            }
            Ok(out)
        })
        .map_err(err_str)?;
    let out: Vec<Value> = records
        .iter()
        .map(super::workflow::question_record_to_json)
        .collect();
    Ok(Value::Array(out))
}

fn rpc_tool_detect() -> Result<Value, String> {
    let tools = [
        ("git", "Git", "required"),
        ("gh", "GitHub CLI", "pull-request"),
        ("tailscale", "Tailscale", "remote"),
    ];
    let out: Vec<Value> = tools
        .iter()
        .map(|(id, label, need)| {
            let found = which(id);
            json!({
                "id": id,
                "label": label,
                "need": need,
                "found": found.is_some(),
                "path": found.map(|p| p.to_string_lossy().into_owned()),
            })
        })
        .collect();
    Ok(Value::Array(out))
}

fn rpc_delivery_pending(state: &RpcState) -> Result<Value, String> {
    let rows = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, task_id, project_id, provider, url, target, branch, head_sha,
                        state, merge_sha, observed_at, observation_error, reconciled_at,
                        retire_blocked, created_at, updated_at
                   from task_deliveries
                  where state = 'open'
                  order by created_at desc",
            )?;
            let mut out = Vec::new();
            let mut iter = stmt.query_map([], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "taskId": r.get::<_, String>(1)?,
                    "projectId": r.get::<_, String>(2)?,
                    "provider": r.get::<_, String>(3)?,
                    "url": r.get::<_, String>(4)?,
                    "target": r.get::<_, String>(5)?,
                    "branch": r.get::<_, String>(6)?,
                    "headSha": r.get::<_, String>(7)?,
                    "state": r.get::<_, String>(8)?,
                    "mergeSha": r.get::<_, Option<String>>(9)?,
                    "observedAt": r.get::<_, Option<i64>>(10)?,
                    "observationError": r.get::<_, Option<String>>(11)?,
                    "reconciledAt": r.get::<_, Option<i64>>(12)?,
                    "retireBlocked": r.get::<_, Option<String>>(13)?,
                    "createdAt": r.get::<_, i64>(14)?,
                    "updatedAt": r.get::<_, i64>(15)?,
                }))
            })?;
            for item in &mut iter {
                out.push(item?);
            }
            Ok(out)
        })
        .map_err(err_str)?;
    Ok(Value::Array(rows))
}
