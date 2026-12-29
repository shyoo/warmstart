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
use warmstart_workflow::lifecycle::{append_task_message, set_status, StatusExtra};
use warmstart_workflow::questions::{
    create_question_with_timing, NewQuestionInput, QuestionRecord,
};

use super::projects::{
    apply_project_policy_patch, detect_vcs, load_effective_project_config, load_project_config,
    project_to_json, sanitize_check_groups, sanitize_string_list, sync_workspace_pool_size,
    write_project_config_atomic,
};
use super::tasks::task_to_json;
use super::{err_str, opt_bool, opt_i64, opt_str, opt_u64, req_str, RpcState};
use crate::paths::DaemonPaths;
use crate::performance::now_ms;

const GRANT_ID: &str = "grant";
const REFUSE_ID: &str = "refuse";
const DEFAULT_LOG_LIMIT: usize = 500;
const MAX_LOG_LIMIT: usize = 2_000;
const DEFAULT_ESCALATE_AFTER_MS: i64 = 5 * 60 * 1_000;
const DEFAULT_APPROVAL_WAIT_MS: u64 = 10 * 60 * 1_000;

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

pub(crate) fn resolve_active_project(state: &RpcState, query: &str) -> Result<Result<Project, String>, String> {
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
    Ok(
        crate::runtime::subtask_brief::get_subtask_brief_alarm(&state.db, task_id)?
            .map(|a| a.to_json()),
    )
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
    let fail = |msg: String| Ok(json!({ "ok": false, "reason": msg, "reply": msg }));
    let session_id = req_str(params, "sessionId")?;
    let Some((_run_id, _task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return fail("This session is not working on a task".to_string());
    };

    let raw_root = req_str(params, "root")?.trim();
    if raw_root.is_empty() || !Path::new(raw_root).is_absolute() {
        return fail(format!("'{raw_root}' must be an absolute directory path"));
    }

    let create_directory = opt_bool(params, "createDirectory").unwrap_or(false);
    let init_git = opt_bool(params, "initGit").unwrap_or(false);
    let init_vcs = opt_str(params, "initVcs").map(str::trim);
    let canonical = canonical_path(raw_root);
    let root_str = canonical.to_string_lossy().into_owned();

    match fs::metadata(&canonical) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return fail(format!("'{root_str}' exists and is not a directory"));
        }
        Err(_) => {
            if create_directory {
                if let Err(err) = fs::create_dir_all(&canonical) {
                    return fail(format!("could not create directory '{root_str}': {err}"));
                }
            } else {
                return fail(format!(
                    "Directory '{root_str}' does not exist (pass createDirectory: true to create it)"
                ));
            }
        }
    }

    // Validate checks/check and policy before mutating disk or database.
    let checks_param = match (
        params.and_then(|p| p.get("checks")),
        params.and_then(|p| p.get("check")),
    ) {
        (Some(_), Some(_)) => {
            return fail("pass either 'checks' or 'check', not both".to_string());
        }
        (Some(v), None) | (None, Some(v)) => match sanitize_string_list(v, "check") {
            Ok(list) => Some(list),
            Err(err) => return fail(err),
        },
        (None, None) => None,
    };
    let post_landing_param = match params.and_then(|p| p.get("postLanding")) {
        Some(v) => match sanitize_string_list(v, "postLanding") {
            Ok(list) => Some(list),
            Err(err) => return fail(err),
        },
        None => None,
    };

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
                return fail(format!("project already registered at '{eroot}' ({eid})"));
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
            let reply = format!("Restored project '{}' at '{}'.", proj.name, proj.root);
            state.broadcast(&json!({ "type": "project.changed", "project": out }));
            return Ok(json!({
                "ok": true,
                "restored": true,
                "project": out,
                "reply": reply,
            }));
        }
    }

    let desired_vcs = match init_vcs {
        Some("git") => "git",
        Some("jj") => "jj",
        Some("none") | Some("") => "",
        Some(other) => {
            return fail(format!("initVcs must be 'none', 'git', or 'jj', got '{other}'"));
        }
        None if init_git => "git",
        None => "",
    };

    if (desired_vcs == "git" || desired_vcs == "jj") && !canonical.join(".git").exists() {
        let out = run_git(&canonical, &["init"])?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return fail(format!("git init failed: {}", stderr.trim()));
        }
    }
    if desired_vcs == "jj" && !canonical.join(".jj").exists() {
        if which("jj").is_none() {
            return fail("jj executable not found on PATH".to_string());
        }
        let _ = warmstart_vcs::prepare_windows_junction_excludes(&canonical);
        let mut cmd = Command::new("jj");
        cmd.args(["--no-pager", "git", "init", "--colocate", "."])
            .current_dir(&canonical);
        warmstart_os::hide_window(&mut cmd);
        match cmd.output() {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return fail(format!("jj git init failed: {}", stderr.trim()));
            }
            Err(e) => return fail(format!("jj git init failed: {e}")),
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

    let mut wrote_config = false;
    let mut pool_size_opt: Option<usize> = None;

    if let Some(checks) = checks_param {
        let obj = config_val.as_object_mut().expect("object guaranteed");
        obj.insert("check".to_string(), json!(checks));
        obj.remove("checks");
        wrote_config = true;
    }
    if let Some(post_landing) = post_landing_param {
        config_val
            .as_object_mut()
            .expect("object guaranteed")
            .insert("postLanding".to_string(), json!(post_landing));
        wrote_config = true;
    }
    let mut policy_patch = serde_json::Map::new();
    if let Some(Value::Object(policy_obj)) = params.and_then(|p| p.get("policy")) {
        for (k, v) in policy_obj {
            policy_patch.insert(k.clone(), v.clone());
        }
    }
    if let Some(Value::Object(top)) = params {
        for key in ["workspaceLocation", "workspaceRoot", "poolSize", "loomfs"] {
            if let Some(val) = top.get(key) {
                policy_patch.insert(key.to_string(), val.clone());
            }
        }
        // Top-level workspaceLocation: "managed" overrides a nested policy.workspaceRoot.
        if top.get("workspaceLocation").and_then(Value::as_str) == Some("managed")
            && !top.contains_key("workspaceRoot")
        {
            policy_patch.remove("workspaceRoot");
        }
    }
    if !policy_patch.is_empty() {
        match apply_project_policy_patch(&canonical, &mut config_val, &policy_patch) {
            Ok(outcome) => {
                if outcome.pool_size.is_some() {
                    pool_size_opt = outcome.pool_size;
                }
                wrote_config = true;
            }
            Err(err) => return fail(err),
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
    if wrote_config {
        if let Err(err) = write_project_config_atomic(&mut project, &config_val) {
            return fail(format!("failed to write project.json: {err}"));
        }
    }
    state.db.update_project(&project).map_err(err_str)?;

    if let Some(size) = pool_size_opt {
        if let Err(err) = sync_workspace_pool_size(state, &project, size) {
            return fail(err);
        }
    }

    let out = project_to_json(&project);
    let reply = format!("Registered project '{}' at '{}'.", project.name, project.root);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(json!({
        "ok": true,
        "restored": false,
        "project": out,
        "reply": reply,
    }))
}

fn rpc_agent_project_update_settings(
    state: &RpcState,
    params: Option<&Value>,
) -> Result<Value, String> {
    let fail = |msg: String| Ok(json!({ "ok": false, "reason": msg, "reply": msg }));
    let session_id = req_str(params, "sessionId")?;
    let Some((_run_id, task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return fail("This session is not working on a task".to_string());
    };
    let own_task = state
        .db
        .get_task(&task_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("task '{task_id}' not found"))?;

    let mut project =
        if let Some(proj_ref) = opt_str(params, "project").filter(|s| !s.trim().is_empty()) {
            match resolve_active_project(state, proj_ref)? {
                Ok(p) => p,
                Err(reason) => return fail(reason),
            }
        } else {
            let Some(pid) = own_task.project_id.as_deref() else {
                return fail("This task has no project; pass 'project' explicitly".to_string());
            };
            match state.db.get_project(pid).map_err(err_str)? {
                Some(p) if p.deleted_at.is_none() => p,
                _ => return fail(format!("project '{pid}' not found")),
            }
        };

    if let Some(reason) =
        super::agent::project_allowed_by_mandate(state, &own_task, Some(&project.id))
    {
        return fail(reason);
    }

    // Atomic validation before mutating any field or writing disk.
    let new_name = if let Some(raw) = opt_str(params, "name") {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return fail("project name cannot be empty".to_string());
        }
        Some(trimmed.to_string())
    } else {
        None
    };

    let checks_opt = match (
        params.and_then(|p| p.get("checks")),
        params.and_then(|p| p.get("check")),
    ) {
        (Some(_), Some(_)) => {
            return fail("pass either 'checks' or 'check', not both".to_string());
        }
        (Some(v), None) | (None, Some(v)) => match sanitize_string_list(v, "check") {
            Ok(list) => Some(list),
            Err(err) => return fail(err),
        },
        (None, None) => None,
    };

    let check_groups_opt = match params
        .and_then(|p| p.get("checkGroups").or_else(|| p.get("check_groups")))
    {
        Some(v) => match sanitize_check_groups(v) {
            Ok(groups) => Some(groups),
            Err(err) => return fail(err),
        },
        None => None,
    };

    let post_landing_opt = match params
        .and_then(|p| p.get("postLanding").or_else(|| p.get("post_landing")))
    {
        Some(v) => match sanitize_string_list(v, "postLanding") {
            Ok(list) => Some(list),
            Err(err) => return fail(err),
        },
        None => None,
    };

    let mut policy_patch = serde_json::Map::new();
    if let Some(Value::Object(policy_obj)) = params.and_then(|p| p.get("policy")) {
        for (k, v) in policy_obj {
            policy_patch.insert(k.clone(), v.clone());
        }
    }
    const TOP_LEVEL_POLICY_KEYS: &[&str] = &[
        "finish",
        "finishPolicy",
        "landingTarget",
        "pushRemote",
        "upstreamRemote",
        "forkOnly",
        "finishInstruction",
        "sessionShare",
        "completion",
        "epoch",
        "workspaceMode",
        "poolSize",
        "workspaceRoot",
        "workspaceLocation",
        "pruneOnRelease",
        "prepare",
        "quotaAutoResume",
        "promptOrientation",
        "promptSeed",
        "dependencyStore",
        "cow",
        "loomfs",
    ];
    if let Some(Value::Object(top)) = params {
        for key in TOP_LEVEL_POLICY_KEYS {
            if let Some(val) = top.get(*key) {
                policy_patch.insert((*key).to_string(), val.clone());
            }
        }
    }

    if new_name.is_none()
        && checks_opt.is_none()
        && check_groups_opt.is_none()
        && post_landing_opt.is_none()
        && policy_patch.is_empty()
    {
        return fail("No settings provided to update.".to_string());
    }

    if let Some(target_val) = policy_patch.get("landingTarget") {
        let Some(target) = target_val.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return fail("landingTarget must be a non-empty string".to_string());
        };
        let repo_root = Path::new(&project.root);
        if repo_root.join(".git").exists() {
            let has_head = run_git(repo_root, &["rev-parse", "--verify", "--quiet", "HEAD"])?
                .status
                .success();
            if has_head && !git_ref_exists(repo_root, target)? {
                return fail(format!(
                    "landing target branch '{target}' does not exist in {}",
                    project.name
                ));
            }
        }
    }

    let (mut config, _) = load_effective_project_config(&project);
    let mut updated: Vec<String> = Vec::new();
    let mut pool_size_opt: Option<usize> = None;
    let mut config_changed = false;

    if !policy_patch.is_empty() {
        let outcome =
            match apply_project_policy_patch(Path::new(&project.root), &mut config, &policy_patch) {
                Ok(out) => out,
                Err(err) => return fail(err),
            };
        for f in outcome.updated_fields {
            if !updated.iter().any(|u| u == &f) {
                updated.push(f);
            }
        }
        pool_size_opt = outcome.pool_size;
        config_changed = true;
    }

    if let Some(cmds) = checks_opt {
        let obj = config.as_object_mut().expect("object guaranteed");
        obj.insert("check".to_string(), json!(cmds));
        obj.remove("checks");
        if !updated.iter().any(|u| u == "check") {
            updated.push("check".to_string());
        }
        config_changed = true;
    }

    if let Some(maybe_groups) = check_groups_opt {
        let obj = config.as_object_mut().expect("object guaranteed");
        if let Some(groups) = maybe_groups {
            obj.insert("checkGroups".to_string(), json!(groups));
        } else {
            obj.remove("checkGroups");
        }
        if !updated.iter().any(|u| u == "checkGroups") {
            updated.push("checkGroups".to_string());
        }
        config_changed = true;
    }

    if let Some(cmds) = post_landing_opt {
        config
            .as_object_mut()
            .expect("object guaranteed")
            .insert("postLanding".to_string(), json!(cmds));
        if !updated.iter().any(|u| u == "postLanding") {
            updated.push("postLanding".to_string());
        }
        config_changed = true;
    }

    if let Some(name) = new_name {
        project.name = name;
        updated.push("name".to_string());
    }

    if config_changed {
        if let Err(err) = write_project_config_atomic(&mut project, &config) {
            return fail(format!("failed to write project.json: {err}"));
        }
    }

    state.db.update_project(&project).map_err(err_str)?;

    if let Some(size) = pool_size_opt {
        if let Err(err) = sync_workspace_pool_size(state, &project, size) {
            return fail(err);
        }
    }

    let out = project_to_json(&project);
    let reply = if config_changed {
        let path_str = project.config_path.as_deref().unwrap_or(".warmstart/project.json");
        format!(
            "Updated project '{}' ({}) and saved to {path_str}.",
            project.name,
            updated.join(", ")
        )
    } else {
        format!("Renamed project to '{}'.", project.name)
    };
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(json!({
        "ok": true,
        "project": out,
        "updated": updated,
        "reply": reply,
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
            "blocked" | "awaiting_human" | "idle" | "waiting_workers" | "paused_user"
            | "paused_quota" => {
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

    let enabled = opt_bool(params, "enabled");
    if enabled == Some(false)
        && crate::runtime::subtask_brief::get_subtask_brief_alarm(&state.db, &parent_task_id)?
            .is_some_and(|alarm| alarm.enabled && alarm.worker_watch)
    {
        return Ok(json!({
            "ok": false,
            "reply": "A worker watch is active. Use wait_workers with interval_minutes: 0 to turn off periodic updates while keeping settlement notifications.",
        }));
    }
    let now = now_ms();
    let alarm = crate::runtime::subtask_brief::set_subtask_brief_alarm(
        &state.db,
        &parent_task_id,
        crate::runtime::subtask_brief::SetSubtaskBriefAlarmOptions {
            enabled,
            interval_minutes: opt_i64(params, "intervalMinutes"),
            early_on_settle: opt_bool(params, "earlyOnSettle"),
        },
        now,
    )?;

    if let Ok(Some(parent_task)) = state.db.get_task(&parent_task_id) {
        let out = task_to_json(state, &parent_task);
        state.broadcast(&json!({ "type": "task.changed", "task": out }));
    }

    let reply = if alarm.enabled && alarm.interval_minutes == 0 {
        "Periodic updates are off. The worker watch is active.".to_string()
    } else if alarm.enabled {
        format!(
            "Subtask brief alarm set to every {} minute(s) (earlyOnSettle: {}).",
            alarm.interval_minutes, alarm.early_on_settle
        )
    } else {
        "Subtask brief alarm disabled.".to_string()
    };

    Ok(json!({
        "ok": true,
        "reply": reply,
        "alarm": alarm.to_json(),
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

    let wants_continue = opt_bool(params, "continue").unwrap_or(false);
    let wants_converge = opt_bool(params, "converged").unwrap_or(false);
    if wants_continue == wants_converge {
        return Ok(json!({
            "ok": false,
            "reply": "call this with exactly one of `continue` or `converged`, not both and not neither.",
        }));
    }

    let now = now_ms();

    if wants_continue {
        let briefs: Vec<crate::runtime::debate::DebateBriefInput> = params
            .and_then(|p| p.get("briefs"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|item| {
                        let seat = item.get("seat").and_then(Value::as_i64);
                        let task_id = item
                            .get("taskId")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                        let seq = item.get("seq").and_then(Value::as_i64);
                        let text = item
                            .as_str()
                            .or_else(|| item.get("brief").and_then(Value::as_str))
                            .or_else(|| item.get("prompt").and_then(Value::as_str))
                            .or_else(|| item.get("text").and_then(Value::as_str))
                            .unwrap_or("")
                            .to_string();
                        crate::runtime::debate::DebateBriefInput {
                            seat,
                            task_id,
                            seq,
                            text,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();

        return crate::runtime::debate::apply_debate_continue(
            state,
            &state.runtime_tracker,
            session_id,
            &run_id,
            &parent_task_id,
            &briefs,
            now,
        );
    }

    let agreement = opt_str(params, "agreement").unwrap_or("");
    let dissent = opt_str(params, "dissent").unwrap_or("");
    let confidence = opt_str(params, "confidence").unwrap_or("");
    let unresolved = opt_str(params, "unresolved").unwrap_or("");

    crate::runtime::debate::apply_debate_converge(
        state,
        &state.runtime_tracker,
        session_id,
        &run_id,
        &parent_task_id,
        agreement,
        dissent,
        confidence,
        unresolved,
        now,
    )
}

fn rpc_agent_land(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let session_id = req_str(params, "sessionId")?;
    let Some((run_id, task_id, _worker_id)) = open_run_for_session(state, session_id)? else {
        return Ok(json!({
            "ok": false,
            "reason": "this session is not working on a task",
        }));
    };

    let task = state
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

    let set_aside: Vec<String> = params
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

    let finish_policy = opt_str(params, "finishPolicy")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| Some(task.finish_policy.clone()));

    let opts = crate::runtime::auto_land::ConversationLandOptions {
        finish_policy,
        target: opt_str(params, "target").map(ToOwned::to_owned),
        summary: opt_str(params, "summary").map(ToOwned::to_owned),
        run_id: Some(run_id),
        set_aside,
        record_failure_on_task: false,
        allow_non_landing_policies: true,
        check_delegated_children: true,
        check_timeout_ms: crate::scheduler_loop::DEFAULT_CHECK_TIMEOUT_MS,
    };
    crate::runtime::auto_land::land_conversation_task(
        state,
        &state.runtime_tracker,
        &state.check_cache,
        &task.id,
        opts,
        now_ms(),
    )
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
    let lines = state.sessions.stream_log(id);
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

    let mut out = super::workers::worker_to_json_with_adapters(&worker, &state.adapters);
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
            out.push(super::workers::worker_to_json_with_adapters(&w, &state.adapters));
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
