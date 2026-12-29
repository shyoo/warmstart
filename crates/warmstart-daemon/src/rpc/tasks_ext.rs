//! Extended `task.*` RPC handlers (Wave 6 — all 30 methods).
//!
//! Mirrors `src/daemon/api/tasks.ts`, `src/daemon/api/quality.ts`, `src/daemon/tasks.ts`,
//! `src/daemon/resolutions.ts`, `src/daemon/upstream.ts`, `src/daemon/taskdiff.ts`, and
//! `src/daemon/debate.ts`.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use serde_json::{json, Map, Value};
use warmstart_cost::{PriceVerdict, RunUsage};
use warmstart_db::{Project, Task};
use warmstart_protocol::{Objective, ObjectivePreset, TaskStatus};
use warmstart_scheduler::objective::normalise_objective;
use warmstart_vcs::{
    commits_only_on, git, landed_ref, origin_refusal, GitBackend, OriginAction, OriginApproval,
    RepoTrust, VcsBackend,
};
use warmstart_workflow::lifecycle::{
    admit, append_task_message, attach_dependency, create_task, detach_dependency, restore_task,
    resume_task, set_status, DependencyRequirement, StatusExtra, TaskCreateInput,
};
use warmstart_workflow::questions::void_for_task;
use warmstart_workflow::parse_status;

use super::active_time::timing_for_tasks;
use super::tasks::{resolve_adapter_model_spec, task_to_json};
use super::{err_str, opt_bool, opt_i64, opt_str, opt_u64, req_str, RpcState};
use crate::performance::now_ms;

const MAX_DIFF_FILES: usize = 500;
const MAX_PATCH_BYTES: usize = 256 * 1024;
const QUOTA_OVERRIDE_FALLBACK_MS: i64 = 60 * 60 * 1_000;
const MIN_DEBATE_SEATS: usize = 2;
const MAX_DEBATE_SEATS: usize = 5;
const MIN_DEBATE_ROUNDS: i64 = 1;
const MAX_DEBATE_ROUNDS: i64 = 5;

const VALID_FINISH_POLICIES: [&str; 8] = [
    "await-human",
    "commit-only",
    "commit-and-verify",
    "commit-and-merge",
    "commit-and-push",
    "pull-request",
    "custom",
    "report-only",
];

const VIEW_ACTIVE: [&str; 6] = [
    "ready",
    "scheduled",
    "assigned",
    "running",
    "landing_queued",
    "cancelling",
];
const VIEW_NEEDS_YOU: [&str; 2] = ["awaiting_human", "paused_user"];
const VIEW_BLOCKED: [&str; 2] = ["blocked", "paused_quota"];
const VIEW_DONE: [&str; 1] = ["completed"];

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        "task.page" => rpc_task_page(state, params),
        "task.pendingWork" => rpc_task_pending_work(state, params),
        "task.commitDiff" => rpc_task_commit_diff(state, params),
        "task.commitFile" => rpc_task_commit_file(state, params),
        "task.commitConversation" => rpc_task_commit_conversation(state, params),
        "task.overrideQuota" => rpc_task_override_quota(state, params),
        "task.restore" => rpc_task_restore(state, params),
        "task.startNow" => rpc_task_start_now(state, params),
        "task.addDependency" => rpc_task_add_dependency(state, params),
        "task.removeDependency" => rpc_task_remove_dependency(state, params),
        "task.setFinishPolicy" => rpc_task_set_finish_policy(state, params),
        "task.setModel" => rpc_task_set_model(state, params),
        "task.setWorker" => rpc_task_set_worker(state, params),
        "task.setPriority" => rpc_task_set_priority(state, params),
        "task.setSessionSharing" => rpc_task_set_session_sharing(state, params),
        "task.setAutoCompact" => rpc_task_set_auto_compact(state, params),
        "task.setEpochPolicy" => rpc_task_set_epoch_policy(state, params),
        "task.rolloutEpoch" => rpc_task_rollout_epoch(state, params),
        "task.setStatsExcluded" => rpc_task_set_stats_excluded(state, params),
        "task.setWorkspaceMode" => rpc_task_set_workspace_mode(state, params),
        "task.setCompletionMode" => rpc_task_set_completion_mode(state, params),
        "task.setObjective" => rpc_task_set_objective(state, params),
        "task.land" => rpc_task_land(state, params),
        "task.upstreamPreview" => rpc_task_upstream_preview(state, params),
        "task.proposeUpstream" => rpc_task_propose_upstream(state, params),
        "task.resolveConflict" => rpc_task_resolve_conflict(state, params),
        "task.resolveRetry" => rpc_task_resolve_retry(state, params),
        "task.resolveChecks" => rpc_task_resolve_checks(state, params),
        "task.resolveCommit" => rpc_task_resolve_commit(state, params),
        "task.debate" => rpc_task_debate(state, params),
        "task.debateState" => rpc_task_debate_state(state, params),
        "task.estimatePreview" => rpc_task_estimate_preview(state, params),
        other => Err(format!("unknown extended task method '{other}'")),
    }
}

// --------------------------------------------------------------------------- shared helpers

fn resolve_task(state: &RpcState, id_or_seq: &str) -> Result<Task, String> {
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

fn task_json(state: &RpcState, t: &Task) -> Value {
    task_to_json(state, t)
}

pub(crate) fn broadcast_task(state: &RpcState, t: &Task) -> Value {
    let out = task_json(state, t);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    out
}

fn dependencies_for(state: &RpcState, task_id: &str) -> Result<Vec<Value>, String> {
    let tasks: Vec<Task> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select t.*
                   from task_deps d
                   join tasks t on t.id = d.depends_on
                  where d.task_id = ?
                  order by t.seq asc",
            )?;
            let mut iter = stmt.query_map((task_id,), Task::from_row)?;
            let mut out = Vec::new();
            for item in &mut iter {
                out.push(item?);
            }
            Ok(out)
        })
        .map_err(err_str)?;

    Ok(super::tasks::tasks_to_json(state, &tasks))
}

fn project_for_task(state: &RpcState, task: &Task) -> Result<Option<Project>, String> {
    let Some(pid) = task.project_id.as_deref() else {
        return Ok(None);
    };
    state.db.get_project(pid).map_err(err_str)
}

fn project_config(project: &Project) -> Value {
    serde_json::from_str(&project.config_json).unwrap_or_else(|_| json!({}))
}

fn project_uses_git_branches(project: &Project) -> bool {
    let root = Path::new(&project.root);
    matches!(project.vcs.as_str(), "git" | "jj") || root.join(".git").exists()
}

fn project_trunk_only(project: &Project) -> bool {
    let cfg = project_config(project);
    let pool = cfg
        .get("workspaces")
        .and_then(|w| w.get("poolSize"))
        .and_then(Value::as_u64)
        .or_else(|| cfg.get("poolSize").and_then(Value::as_u64));
    pool == Some(0)
}

fn normalize_finish_policy(raw: &str) -> Result<String, String> {
    let mapped = match raw {
        "leave-branch" => "await-human",
        "auto-land" => "commit-and-push",
        other => other,
    };
    if VALID_FINISH_POLICIES.contains(&mapped) {
        Ok(mapped.to_string())
    } else {
        Err(format!("invalid finishPolicy '{raw}'"))
    }
}

pub(crate) fn normalize_finish_policy_choice(raw: &str) -> Result<String, String> {
    if raw == "inherit" {
        return Ok("inherit".to_string());
    }
    normalize_finish_policy(raw)
}

pub(crate) fn effective_finish_policy(
    override_choice: Option<&str>,
    task: Option<&Task>,
    project: Option<&Project>,
) -> String {
    if let Some(c) = override_choice {
        if c != "inherit" {
            if let Ok(norm) = normalize_finish_policy(c) {
                return norm;
            }
        }
    }
    if let Some(t) = task {
        if t.finish_policy != "inherit" {
            if let Ok(norm) = normalize_finish_policy(&t.finish_policy) {
                return norm;
            }
        }
    }
    if let Some(p) = project {
        let cfg = project_config(p);
        let raw = cfg
            .get("landing")
            .and_then(|l| l.get("finish").or_else(|| l.get("strategy")))
            .and_then(Value::as_str)
            .or_else(|| cfg.get("finish").and_then(Value::as_str));
        if let Some(r) = raw {
            if r != "inherit" {
                if let Ok(norm) = normalize_finish_policy(r) {
                    return norm;
                }
            }
        }
    }
    "await-human".to_string()
}

pub(crate) fn effective_workspace_mode(
    override_mode: Option<&str>,
    task: Option<&Task>,
    project: Option<&Project>,
) -> &'static str {
    let choice = override_mode
        .filter(|m| *m != "inherit")
        .or_else(|| task.map(|t| t.workspace_mode.as_str()).filter(|m| *m != "inherit"));
    match choice {
        Some("trunk") => return "trunk",
        Some("worktree") => return "worktree",
        _ => {}
    }
    if let Some(p) = project {
        let cfg = project_config(p);
        let ws_mode = cfg
            .get("workspaces")
            .and_then(|w| w.get("mode"))
            .and_then(Value::as_str)
            .or_else(|| cfg.get("workspaceMode").and_then(Value::as_str));
        if ws_mode == Some("trunk") || project_trunk_only(p) {
            return "trunk";
        }
    }
    "worktree"
}

pub(crate) fn trunk_policy_conflict(policy: &str) -> Option<&'static str> {
    if policy == "pull-request" {
        Some(
            "a pull request needs a branch, and a trunk task commits straight onto the landing target. Run it in a worktree, or pick a finish policy that does not open a pull request.",
        )
    } else {
        None
    }
}

fn landing_target_for(task: &Task, project: &Project) -> String {
    if let Some(t) = task.landing_target.as_deref().filter(|s| !s.trim().is_empty()) {
        return t.to_string();
    }
    let cfg = project_config(project);
    cfg.get("landing")
        .and_then(|l| l.get("target"))
        .and_then(Value::as_str)
        .or_else(|| cfg.get("landingTarget").and_then(Value::as_str))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("main")
        .to_string()
}

fn upstream_remote_for(project: &Project) -> Option<String> {
    let cfg = project_config(project);
    cfg.get("landing")
        .and_then(|l| l.get("upstreamRemote"))
        .and_then(Value::as_str)
        .or_else(|| cfg.get("upstreamRemote").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn fork_only_paths(project: &Project) -> Vec<String> {
    let cfg = project_config(project);
    cfg.get("landing")
        .and_then(|l| l.get("forkOnly"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn configured_trust(project: &Project) -> RepoTrust {
    let cfg = project_config(project);
    let perm = cfg
        .get("landing")
        .and_then(|l| l.get("upstreamPermission").or_else(|| l.get("originPermission")))
        .and_then(Value::as_str);
    if perm.is_some() {
        return RepoTrust::from_viewer_permission(perm);
    }
    match cfg
        .get("landing")
        .and_then(|l| l.get("repoTrust"))
        .and_then(Value::as_str)
    {
        Some("own") => RepoTrust::Own,
        Some("external") => RepoTrust::External,
        _ => RepoTrust::Unknown,
    }
}

fn parse_constraints_map(task: &Task) -> Map<String, Value> {
    serde_json::from_str::<Value>(&task.constraints_json)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn validate_constraints_map(
    state: &RpcState,
    raw: &Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    let mut normalized = raw.clone();

    let mut resolved_adapter = raw
        .get("adapterId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let mut resolved_worker = None;

    if let Some(worker_id) = raw.get("workerId").and_then(Value::as_str) {
        let worker = state
            .db
            .get_worker(worker_id)
            .map_err(err_str)?
            .ok_or_else(|| format!("unknown worker '{worker_id}'"))?;
        if worker.retired_at.is_some() {
            return Err(format!("worker '{worker_id}' is retired"));
        }
        normalized.insert(
            "adapterId".to_string(),
            Value::String(worker.adapter_id.clone()),
        );
        resolved_adapter = Some(worker.adapter_id.clone());
        resolved_worker = Some(worker);
    }

    if let Some(model_id) = raw.get("model").and_then(Value::as_str) {
        let adapter_id = resolved_adapter
            .as_deref()
            .ok_or_else(|| "model pin requires a workerId or adapterId".to_string())?;
        let ad = state
            .adapters
            .get(adapter_id)
            .map_err(|e| format!("unknown adapter '{adapter_id}': {e}"))?;
        let info = ad.info();
        let spec = resolve_adapter_model_spec(state, adapter_id, resolved_worker.as_ref(), model_id)?;
        if let Some(effort) = raw.get("effort").and_then(Value::as_str) {
            if !info.capabilities.selectable_effort.value {
                return Err(format!(
                    "{} has no effort level flag for '{model_id}'",
                    info.label
                ));
            }
            if spec.effort_levels.is_empty() || !spec.effort_levels.iter().any(|e| e == effort) {
                return Err(format!(
                    "model '{model_id}' has no effort level '{effort}'"
                ));
            }
        }
    } else if let Some(effort) = raw.get("effort").and_then(Value::as_str) {
        if let Some(adapter_id) = resolved_adapter.as_deref() {
            if let Ok(ad) = state.adapters.get(adapter_id) {
                if !ad.info().capabilities.selectable_effort.value {
                    return Err(format!(
                        "{} has no effort level flag '{effort}'",
                        ad.info().label
                    ));
                }
            }
        }
    }

    Ok(normalized)
}

fn asked_tags(params: Option<&Value>) -> Result<Option<Vec<String>>, String> {
    if let Some(p) = params {
        if let Some(v) = p.get("modelTags") {
            if v.is_null() {
                return Ok(Some(Vec::new()));
            }
            let arr = v
                .as_array()
                .ok_or_else(|| "modelTags must be an array of strings or null".to_string())?;
            let mut tags = Vec::new();
            for item in arr {
                let s = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "modelTags entries must be non-empty strings".to_string())?;
                tags.push(s.to_string());
            }
            return Ok(Some(tags));
        }
        if let Some(v) = p.get("modelClass") {
            if v.is_null() {
                return Ok(Some(Vec::new()));
            }
            if let Some(s) = v.as_str() {
                let tag = match s {
                    "high" | "med" | "medium" | "low" => warmstart_core::modeltags::as_tier_tag(s),
                    other => other.to_string(),
                };
                return Ok(Some(vec![tag]));
            }
        }
    }
    Ok(None)
}

pub(super) fn is_sha40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_generated_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    matches!(
        file,
        "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock" | "cargo.lock"
    ) || lower.ends_with(".min.js")
        || lower.ends_with(".min.css")
        || lower.ends_with(".map")
        || lower.starts_with("dist/")
        || lower.starts_with("out/")
}

pub(super) fn try_git_text(root: &Path, args: &[&str]) -> Option<String> {
    git(root, args)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

fn parse_github_repo(url: &str) -> Option<(String, String)> {
    let trimmed = url.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let path = if let Some(rest) = trimmed.strip_prefix("https://github.com/") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("http://github.com/") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("git@github.com:") {
        rest
    } else {
        trimmed.strip_prefix("ssh://git@github.com/")?
    };
    let mut parts = path.split('/');
    let owner = parts.next()?.trim();
    let repo = parts.next()?.trim();
    if owner.is_empty() || repo.is_empty() || parts.next().is_some() {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

pub(super) fn task_commit_shas(state: &RpcState, task_id: &str) -> Result<Vec<String>, String> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select sha from task_commits where task_id = ? order by coalesce(position, 0) asc, coalesce(authored_at, recorded_at) asc, recorded_at asc",
            )?;
            let mut rows = stmt.query((task_id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .map_err(err_str)
}

pub(super) fn no_diff_summary(reason: &str) -> Value {
    json!({
        "ok": false,
        "reason": reason,
        "base": Value::Null,
        "head": Value::Null,
        "from": Value::Null,
        "separateCommits": 0,
        "files": [],
        "insertions": 0,
        "deletions": 0,
        "filesTruncated": false,
        "uncommittedFiles": 0,
        "unlandedCommits": 0,
        "workspaceReadable": false,
    })
}

fn no_diff_file(path: &str, reason: &str) -> Value {
    json!({
        "ok": false,
        "reason": reason,
        "path": path,
        "patch": "",
        "truncated": false,
        "bytes": 0,
    })
}

pub(super) fn cut_patch(path: &str, full: &str) -> Value {
    let bytes = full.len();
    if bytes <= MAX_PATCH_BYTES {
        return json!({
            "ok": true,
            "reason": "",
            "path": path,
            "patch": full,
            "truncated": false,
            "bytes": bytes,
        });
    }
    let slice = &full[..MAX_PATCH_BYTES];
    let cut_at = slice.rfind('\n').unwrap_or(MAX_PATCH_BYTES);
    json!({
        "ok": true,
        "reason": "",
        "path": path,
        "patch": &full[..cut_at],
        "truncated": true,
        "bytes": bytes,
    })
}

pub(super) fn parse_numstat(output: &str) -> (Vec<Value>, i64, i64, bool) {
    let mut files = Vec::new();
    let mut insertions = 0i64;
    let mut deletions = 0i64;
    let mut truncated = false;

    for line in output.lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(add_s), Some(del_s), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        let binary = add_s == "-" || del_s == "-";
        let added = if binary {
            0
        } else {
            add_s.parse::<i64>().unwrap_or(0)
        };
        let removed = if binary {
            0
        } else {
            del_s.parse::<i64>().unwrap_or(0)
        };
        insertions += added;
        deletions += removed;
        if files.len() < MAX_DIFF_FILES {
            files.push(json!({
                "path": path,
                "added": added,
                "removed": removed,
                "binary": binary,
                "generated": is_generated_path(path),
            }));
        } else {
            truncated = true;
        }
    }
    (files, insertions, deletions, truncated)
}

fn commit_numstat(root: &Path, head: &str, has_parent: bool) -> Result<String, String> {
    let out = if has_parent {
        git(root, &["diff", "--numstat", &format!("{head}^!")])
    } else {
        git(root, &["show", "--numstat", "--format=", head])
    }
    .map_err(err_str)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn commit_patch(root: &Path, head: &str, has_parent: bool, path: &str) -> Result<String, String> {
    let out = if has_parent {
        git(root, &["diff", &format!("{head}^!"), "--", path])
    } else {
        git(root, &["show", "--format=", head, "--", path])
    }
    .map_err(err_str)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn view_of_status(status: &str) -> &'static str {
    if VIEW_ACTIVE.contains(&status) {
        "active"
    } else if VIEW_NEEDS_YOU.contains(&status) {
        "needs_you"
    } else if VIEW_BLOCKED.contains(&status) {
        "blocked"
    } else if VIEW_DONE.contains(&status) {
        "done"
    } else {
        "failed"
    }
}

fn validate_view(view: &str) -> Result<&'static str, String> {
    match view {
        "active" => Ok("active"),
        "needs_you" => Ok("needs_you"),
        "blocked" => Ok("blocked"),
        "done" => Ok("done"),
        "failed" => Ok("failed"),
        other => Err(format!("unknown task view '{other}'")),
    }
}

fn is_resting_status(status: TaskStatus) -> bool {
    !matches!(status, TaskStatus::Running | TaskStatus::Assigned)
}

pub(crate) fn is_auto_resolve_retry_enabled(state: &RpcState) -> bool {
    if let Ok(Some((val, _))) = state.db.get_setting::<Value>("autoResolveRetry") {
        if let Some(enabled) = val.as_bool() {
            return enabled;
        }
    }
    if let Ok(Some((Value::Object(map), _))) = state.db.get_setting::<Value>("settings") {
        if let Some(enabled) = map.get("autoResolveRetry").and_then(Value::as_bool) {
            return enabled;
        }
    }
    true
}

fn project_check_commands(project: &Project) -> Vec<String> {
    let cfg = project_config(project);
    if let Some(groups) = cfg.get("checkGroups").and_then(Value::as_array) {
        let cmds: Vec<String> = groups
            .iter()
            .filter_map(Value::as_array)
            .flat_map(|group| group.iter())
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        if !cmds.is_empty() {
            return cmds;
        }
    }
    match cfg.get("check") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Vec::new()
            } else {
                vec![trimmed.to_string()]
            }
        }
        _ => Vec::new(),
    }
}

fn requeue_task(state: &RpcState, task: &Task, now: i64) -> Result<Task, String> {
    let current = parse_status(&task.status).map_err(err_str)?;
    let updated = match current {
        TaskStatus::PausedUser
        | TaskStatus::Cancelled
        | TaskStatus::PausedQuota
        | TaskStatus::Failed
        | TaskStatus::AwaitingHuman => resume_task(&state.db, &task.id, now).map_err(err_str)?,
        TaskStatus::Completed | TaskStatus::LandingQueued => {
            set_status(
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
            admit(&state.db, &task.id, now).map_err(err_str)?;
            state
                .db
                .get_task(&task.id)
                .map_err(err_str)?
                .unwrap_or_else(|| task.clone())
        }
        _ => task.clone(),
    };
    state.nudge_scheduler();
    Ok(updated)
}

pub(crate) fn is_trunk_blocked_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("trunk is not ready")
        || lower.contains("trunk checkout")
        || lower.contains("trunk has uncommitted")
        || (lower.contains("trunk has ") && lower.contains("uncommitted"))
        || lower.contains("trunk is on")
        || lower.contains("held by another trunk task")
}

fn is_trunk_lease_reason(reason: &str) -> bool {
    reason
        .to_ascii_lowercase()
        .contains("held by another trunk task")
}

pub(crate) fn classify_resolve_retry_cause(hold_reason: Option<&str>) -> Option<&'static str> {
    let reason = hold_reason.unwrap_or("");
    if is_trunk_blocked_reason(reason) {
        return if is_trunk_lease_reason(reason) {
            None
        } else {
            Some("trunkBlocked")
        };
    }
    let lower = reason.to_ascii_lowercase();
    let first_line = lower.lines().next().unwrap_or("");
    if first_line.starts_with("check failed")
        || first_line.starts_with("checks failed")
        || first_line.starts_with("verification failed")
        || first_line.starts_with("command timed out")
    {
        return Some("checksFailed");
    }
    if lower.contains("conflict") {
        Some("conflicted")
    } else if lower.contains("check failed")
        || lower.contains("checks failed")
        || lower.contains("verification failed")
        || lower.contains("timed out")
    {
        Some("checksFailed")
    } else if lower.contains("uncommitted")
        || lower.contains("cannot be asked after its turn ends")
        || lower.contains("rescue")
        || lower.contains("stash")
    {
        Some("uncommitted")
    } else if lower.contains("trunk moved") && lower.contains("branch is empty") {
        Some("trunkMoved")
    } else {
        None
    }
}

fn status_sort_rank(status: &str) -> u8 {
    parse_status(status).map(TaskStatus::sort_rank).unwrap_or(0)
}

// --------------------------------------------------------------------------- 1. task.page

fn rpc_task_page(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_filter: Option<Option<String>> = match params.and_then(|p| p.get("projectId")) {
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) => Some(Some(s.clone())),
        _ => None,
    };
    let include_deleted = opt_bool(params, "includeDeleted").unwrap_or(false);
    let sort = opt_str(params, "sort").unwrap_or("seq");
    let asc = opt_bool(params, "asc").unwrap_or(false);
    let limit = opt_u64(params, "limit").unwrap_or(50).clamp(1, 500) as usize;
    let offset = opt_u64(params, "offset").unwrap_or(0) as usize;
    let query = opt_str(params, "query")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let mut allowed_views: HashSet<&'static str> = HashSet::new();
    if let Some(arr) = params.and_then(|p| p.get("views")).and_then(Value::as_array) {
        for v in arr {
            let s = v
                .as_str()
                .ok_or_else(|| "views entries must be strings".to_string())?;
            allowed_views.insert(validate_view(s)?);
        }
    }

    let all_tasks: Vec<Task> = state
        .db
        .read(|conn| {
            let mut sql = String::from("select * from tasks where 1=1");
            if !include_deleted {
                sql.push_str(" and deleted_at is null");
            }
            match &project_filter {
                Some(None) => sql.push_str(" and project_id is null"),
                Some(Some(_)) => sql.push_str(" and project_id = ?"),
                None => {}
            }
            let mut stmt = conn.prepare(&sql)?;
            let mut mapped = Vec::new();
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
            Ok(mapped)
        })
        .map_err(err_str)?;

    // Unfiltered bucket counts across the project/deleted scope (ignoring views & query).
    let mut c_active = 0usize;
    let mut c_needs_you = 0usize;
    let mut c_blocked = 0usize;
    let mut c_done = 0usize;
    let mut c_failed = 0usize;
    for t in &all_tasks {
        match view_of_status(&t.status) {
            "active" => c_active += 1,
            "needs_you" => c_needs_you += 1,
            "blocked" => c_blocked += 1,
            "done" => c_done += 1,
            _ => c_failed += 1,
        }
    }

    let mut filtered: Vec<Task> = all_tasks
        .into_iter()
        .filter(|t| {
            if !allowed_views.is_empty() && !allowed_views.contains(view_of_status(&t.status)) {
                return false;
            }
            if let Some(ref q) = query {
                let seq_str = t.seq.to_string();
                let tseq_str = format!("t{}", t.seq);
                let title_hit = t.title.to_ascii_lowercase().contains(q);
                let branch_hit = t
                    .branch
                    .as_deref()
                    .is_some_and(|b| b.to_ascii_lowercase().contains(q));
                let seq_hit = seq_str == *q || tseq_str == *q || tseq_str.contains(q);
                if !title_hit && !branch_hit && !seq_hit {
                    return false;
                }
            }
            true
        })
        .collect();

    let prices = crate::pricing::snapshot(state);
    let sort_by_price = sort == "price";
    let now = now_ms();
    let timings = (sort == "took").then(|| {
        let ids: Vec<&str> = filtered.iter().map(|task| task.id.as_str()).collect();
        timing_for_tasks(state, &ids, now)
    });
    let live_activity = (sort == "updated")
        .then(|| state.sessions.peephole.last_activity_timestamps());

    filtered.sort_by(|a, b| {
        if let Some(timings) = &timings {
            let active = |task: &Task| {
                timings
                    .get(&task.id)
                    .copied()
                    .unwrap_or_default()
                    .total_at(now)
            };
            let (a_ms, b_ms) = (active(a), active(b));
            // Untimed tasks follow measured ones in either direction.
            return (a_ms == 0).cmp(&(b_ms == 0)).then_with(|| {
                if asc {
                    a_ms.cmp(&b_ms).then_with(|| a.seq.cmp(&b.seq))
                } else {
                    b_ms.cmp(&a_ms).then_with(|| b.seq.cmp(&a.seq))
                }
            });
        }
        if sort_by_price {
            let pa = prices.task_usd(&a.id);
            let pb = prices.task_usd(&b.id);
            return match (pa, pb) {
                (None, None) => {
                    if asc {
                        a.seq.cmp(&b.seq)
                    } else {
                        b.seq.cmp(&a.seq)
                    }
                }
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(va), Some(vb)) => {
                    let ord = va.total_cmp(&vb);
                    if asc {
                        ord.then_with(|| a.seq.cmp(&b.seq))
                    } else {
                        ord.reverse().then_with(|| b.seq.cmp(&a.seq))
                    }
                }
            };
        }
        let ord = match sort {
            "title" => a.title.to_ascii_lowercase().cmp(&b.title.to_ascii_lowercase()),
            "kind" => a.kind.cmp(&b.kind),
            "from" => a.created_by_json.cmp(&b.created_by_json),
            "worker" => a
                .assignee
                .as_deref()
                .unwrap_or("")
                .cmp(b.assignee.as_deref().unwrap_or("")),
            "dep" => a.parent_task_id.cmp(&b.parent_task_id),
            "quality" => a
                .quality_review_score
                .unwrap_or(-1.0)
                .total_cmp(&b.quality_review_score.unwrap_or(-1.0)),
            "created" => a.created_at.cmp(&b.created_at),
            "updated" => {
                let eff = |t: &Task| -> i64 {
                    if matches!(t.status.as_str(), "running" | "assigned") {
                        if let Some(ts) =
                            live_activity.as_ref().and_then(|m| m.get(&t.id)).copied()
                        {
                            return t.updated_at.max(ts);
                        }
                    }
                    t.updated_at
                };
                eff(a).cmp(&eff(b))
            }
            "status" => status_sort_rank(&a.status).cmp(&status_sort_rank(&b.status)),
            _ => a.seq.cmp(&b.seq),
        };
        if asc {
            ord.then_with(|| a.seq.cmp(&b.seq))
        } else {
            ord.reverse().then_with(|| b.seq.cmp(&a.seq))
        }
    });

    let total = filtered.len();
    let page_tasks: Vec<Task> = filtered.into_iter().skip(offset).take(limit).collect();
    let page = super::tasks::tasks_to_json_with_prices(state, &page_tasks, &prices, timings);

    Ok(json!({
        "tasks": page,
        "total": total,
        "counts": {
            "active": c_active,
            "needs_you": c_needs_you,
            "blocked": c_blocked,
            "done": c_done,
            "failed": c_failed,
        }
    }))
}

// --------------------------------------------------------------------------- 2. task.pendingWork

pub(super) fn compute_pending_work(state: &RpcState, task: &Task) -> Result<Value, String> {
    let none = |reason: &str| {
        json!({
            "supported": false,
            "reason": reason,
            "branch": task.branch,
            "unclaimed": false,
            "dirtyFiles": 0,
            "untrackedFiles": 0,
            "unlandedCommits": 0,
            "hasDiff": false,
            "uncommittedArtifacts": [],
        })
    };

    let Some(project) = project_for_task(state, task)? else {
        return Ok(none("this task has no project, so there is nothing to commit"));
    };
    if !project_uses_git_branches(&project) {
        return Ok(none(
            "this task has no git project, so there is nothing to commit",
        ));
    }

    let root = Path::new(&project.root);
    let backend = GitBackend;
    let target = landing_target_for(task, &project);
    let in_trunk = effective_workspace_mode(None, Some(task), Some(&project)) == "trunk";

    let (work_path, unclaimed, branch_opt) = if in_trunk {
        let cur = backend.current_branch(root).ok().flatten();
        if cur.as_deref() != Some(target.as_str()) {
            return Ok(json!({
                "supported": true,
                "reason": format!("trunk checkout is not on '{target}'"),
                "branch": cur,
                "unclaimed": false,
                "dirtyFiles": 0,
                "untrackedFiles": 0,
                "unlandedCommits": 0,
                "hasDiff": false,
                "trunkOffTarget": { "branch": cur, "target": target },
                "uncommittedArtifacts": [],
            }));
        }
        (root.to_path_buf(), false, cur)
    } else if let Some(ref br) = task.branch {
        let wt = backend
            .list_workspaces(root)
            .ok()
            .and_then(|list| list.into_iter().find(|e| e.branch.as_deref() == Some(br.as_str())));
        if let Some(entry) = wt {
            (entry.path, true, Some(br.clone()))
        } else if !backend.branch_exists(root, br).unwrap_or(false) {
            return Ok(json!({
                "supported": true,
                "reason": "",
                "branch": br,
                "unclaimed": false,
                "dirtyFiles": 0,
                "untrackedFiles": 0,
                "unlandedCommits": 0,
                "hasDiff": false,
                "uncommittedArtifacts": [],
            }));
        } else {
            let unlanded = commits_only_on(&backend, root, br, &target, &[]).unwrap_or(0);
            return Ok(json!({
                "supported": true,
                "reason": "",
                "branch": br,
                "unclaimed": false,
                "dirtyFiles": 0,
                "untrackedFiles": 0,
                "unlandedCommits": unlanded,
                "hasDiff": false,
                "uncommittedArtifacts": [],
            }));
        }
    } else {
        (root.to_path_buf(), false, None)
    };

    let changes = backend.changes(&work_path).map_err(err_str)?;
    let dirty_files = changes.dirty_files.len();
    let untracked_files = changes.untracked_files.len();
    let mut artifacts: BTreeSet<String> = BTreeSet::new();
    for p in changes
        .dirty_files
        .iter()
        .chain(changes.untracked_files.iter())
    {
        let s = p.to_string_lossy().replace('\\', "/");
        if s.to_ascii_lowercase().ends_with(".md") {
            artifacts.insert(s);
        }
    }
    let unlanded_commits = match branch_opt.as_deref() {
        Some(br) => commits_only_on(&backend, root, br, &target, &[]).unwrap_or(0),
        None => 0,
    };

    Ok(json!({
        "supported": true,
        "reason": "",
        "branch": branch_opt,
        "unclaimed": unclaimed,
        "dirtyFiles": dirty_files,
        "untrackedFiles": untracked_files,
        "unlandedCommits": unlanded_commits,
        "hasDiff": dirty_files > 0 || untracked_files > 0,
        "uncommittedArtifacts": artifacts.into_iter().collect::<Vec<_>>(),
    }))
}

fn rpc_task_pending_work(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task(state, id)?;
    compute_pending_work(state, &task)
}

// --------------------------------------------------------------------------- 3 & 4. commitDiff / commitFile

fn locate_recorded_commit(
    state: &RpcState,
    task_id: &str,
    sha: &str,
) -> Result<(Project, String, Option<String>), String> {
    if !is_sha40(sha) {
        return Err("that commit is not one this task landed".to_string());
    }
    let recorded = task_commit_shas(state, task_id)?
        .into_iter()
        .find(|s| s.eq_ignore_ascii_case(sha))
        .ok_or_else(|| "that commit is not one this task landed".to_string())?;
    let task = state
        .db
        .get_task(task_id)
        .map_err(err_str)?
        .ok_or_else(|| "no such task".to_string())?;
    let project = project_for_task(state, &task)?
        .ok_or_else(|| "this task has no project, so there is no diff to show".to_string())?;
    if !project_uses_git_branches(&project) {
        return Err("this project is not a git repository, so there is no diff to show".to_string());
    }
    let root = Path::new(&project.root);
    let head = try_git_text(root, &["rev-parse", &format!("{recorded}^{{commit}}")])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "that commit no longer resolves in this repository".to_string())?;
    let base = try_git_text(root, &["rev-parse", "--verify", "--quiet", &format!("{head}^")])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Ok((project, head, base))
}

fn rpc_task_commit_diff(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let sha = req_str(params, "sha")?;
    let task = match resolve_task(state, id) {
        Ok(t) => t,
        Err(_) => return Ok(no_diff_summary("no such task")),
    };
    let (project, head, base) = match locate_recorded_commit(state, &task.id, sha) {
        Ok(found) => found,
        Err(reason) => return Ok(no_diff_summary(&reason)),
    };
    let root = Path::new(&project.root);
    let numstat = match commit_numstat(root, &head, base.is_some()) {
        Ok(s) => s,
        Err(reason) => return Ok(no_diff_summary(&reason)),
    };
    let (files, insertions, deletions, files_truncated) = parse_numstat(&numstat);

    Ok(json!({
        "ok": true,
        "reason": "",
        "base": base,
        "head": head,
        "from": "commit",
        "separateCommits": 0,
        "files": files,
        "insertions": insertions,
        "deletions": deletions,
        "filesTruncated": files_truncated,
        "uncommittedFiles": 0,
        "unlandedCommits": 0,
        "workspaceReadable": false,
    }))
}

fn rpc_task_commit_file(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let sha = req_str(params, "sha")?;
    let path = req_str(params, "path")?;
    let task = match resolve_task(state, id) {
        Ok(t) => t,
        Err(_) => return Ok(no_diff_file(path, "no such task")),
    };
    let (project, head, base) = match locate_recorded_commit(state, &task.id, sha) {
        Ok(found) => found,
        Err(reason) => return Ok(no_diff_file(path, &reason)),
    };
    let root = Path::new(&project.root);
    let numstat = match commit_numstat(root, &head, base.is_some()) {
        Ok(s) => s,
        Err(reason) => return Ok(no_diff_file(path, &reason)),
    };
    let (files, _, _, _) = parse_numstat(&numstat);
    let Some(entry) = files
        .iter()
        .find(|e| e.get("path").and_then(Value::as_str) == Some(path))
    else {
        return Ok(no_diff_file(path, "that file is not part of this commit"));
    };
    if entry.get("binary").and_then(Value::as_bool) == Some(true) {
        return Ok(no_diff_file(
            path,
            "this file is binary, so there is nothing to show",
        ));
    }
    if entry.get("generated").and_then(Value::as_bool) == Some(true) {
        return Ok(no_diff_file(
            path,
            "this file is generated, so it is counted but not shown",
        ));
    }
    let patch = match commit_patch(root, &head, base.is_some(), path) {
        Ok(s) => s,
        Err(reason) => return Ok(no_diff_file(path, &reason)),
    };
    Ok(cut_patch(path, &patch))
}

// --------------------------------------------------------------------------- 5. task.commitConversation

fn rpc_task_commit_conversation(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let policy_raw = req_str(params, "finishPolicy")?;
    let finish_policy = normalize_finish_policy(policy_raw)?;
    let mut task = resolve_task(state, id)?;

    let Some(project) = project_for_task(state, &task)? else {
        return Ok(json!({ "ok": false, "reason": "this task has no project" }));
    };
    if !project_uses_git_branches(&project) {
        return Ok(json!({ "ok": false, "reason": "this project is not a git repository" }));
    }
    let in_trunk = effective_workspace_mode(None, Some(&task), Some(&project)) == "trunk";
    if in_trunk {
        if let Some(conflict) = trunk_policy_conflict(&finish_policy) {
            return Ok(json!({
                "ok": false,
                "reason": format!("this conversation works in the trunk: {conflict}"),
            }));
        }
    }

    let pending = compute_pending_work(state, &task)?;
    let supported = pending
        .get("supported")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_diff = pending
        .get("hasDiff")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let unlanded = pending
        .get("unlandedCommits")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if supported && !has_diff && unlanded > 0 {
        return Ok(json!({
            "ok": false,
            "reason": "nothing uncommitted to commit; use Land to land the existing commits",
        }));
    }

    let now = now_ms();
    task.finish_policy = finish_policy.clone();
    task.land_after_turn = Some(finish_policy.clone());
    task.updated_at = now;
    state.db.update_task(&task).map_err(err_str)?;

    let target = landing_target_for(&task, &project);
    let branch = task.branch.as_deref().unwrap_or(&target);
    let instruction = format!(
        "Please review and commit all intended changes on `{branch}` (target finish policy: `{finish_policy}`), then report the task complete."
    );
    append_task_message(&state.db, &task.id, "human", &instruction, None, None, None, now)
        .map_err(err_str)?;

    let updated = requeue_task(state, &task, now)?;
    broadcast_task(state, &updated);
    Ok(json!({ "ok": true }))
}

// --------------------------------------------------------------------------- 6. task.overrideQuota

fn rpc_task_override_quota(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut task = resolve_task(state, id)?;
    let now = now_ms();

    if let Some(action) = opt_str(params, "preemptionAction") {
        if action != "compact" && action != "handoff" {
            return Err(format!(
                "invalid preemptionAction '{action}'; expected 'compact' or 'handoff'"
            ));
        }
        if task.status != "running" {
            return Err("this task has no live preemption decision".to_string());
        }
        let mut warning = task
            .quota_preempt_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .filter(Value::is_object)
            .ok_or_else(|| "this task has no live preemption decision".to_string())?;

        if action == "compact"
            && warning.get("canCompact").and_then(Value::as_bool) != Some(true)
        {
            return Err("this worker cannot compact its conversation".to_string());
        }

        let has_redirect_key = params.is_some_and(|p| p.get("reassignWorkerId").is_some());
        if has_redirect_key && action != "handoff" {
            return Err("only a hand-off can be redirected to another worker".to_string());
        }

        let redirect_worker = params
            .and_then(|p| p.get("reassignWorkerId"))
            .and_then(Value::as_str);
        if let Some(wid) = redirect_worker {
            let mut check_map = Map::new();
            check_map.insert("workerId".to_string(), Value::String(wid.to_string()));
            if let Some(m) = opt_str(params, "reassignModel") {
                check_map.insert("model".to_string(), Value::String(m.to_string()));
            }
            if let Some(e) = opt_str(params, "reassignEffort") {
                check_map.insert("effort".to_string(), Value::String(e.to_string()));
            }
            validate_constraints_map(state, &check_map)?;
        } else if !has_redirect_key
            && (params.is_some_and(|p| p.get("reassignModel").is_some())
                || params.is_some_and(|p| p.get("reassignEffort").is_some())
                || params.is_some_and(|p| p.get("reassignModelPolicy").is_some())
                || params.is_some_and(|p| p.get("reassignModelTags").is_some()))
        {
            return Err("model and effort require a hand-off redirect".to_string());
        } else if has_redirect_key
            && (opt_str(params, "reassignModel").is_some()
                || opt_str(params, "reassignEffort").is_some())
        {
            return Err("choose a worker before choosing a model or effort".to_string());
        }

        let resume_at = warning
            .get("resumeAt")
            .and_then(Value::as_i64)
            .unwrap_or(now + QUOTA_OVERRIDE_FALLBACK_MS);
        if let Some(obj) = warning.as_object_mut() {
            obj.insert("action".to_string(), Value::String(action.to_string()));
            if action == "handoff" && has_redirect_key {
                obj.insert(
                    "reassignWorkerId".to_string(),
                    redirect_worker
                        .map(|s| Value::String(s.to_string()))
                        .unwrap_or(Value::Null),
                );
                if let Some(wid) = redirect_worker {
                    let _ = wid;
                    if let Some(v) = params.and_then(|p| p.get("reassignModel")) {
                        obj.insert("reassignModel".to_string(), v.clone());
                    }
                    if let Some(v) = params.and_then(|p| p.get("reassignModelPolicy")) {
                        obj.insert("reassignModelPolicy".to_string(), v.clone());
                    }
                    if let Some(v) = params.and_then(|p| p.get("reassignModelTags")) {
                        obj.insert("reassignModelTags".to_string(), v.clone());
                    }
                    if let Some(v) = params.and_then(|p| p.get("reassignEffort")) {
                        obj.insert("reassignEffort".to_string(), v.clone());
                    }
                }
            }
        }
        task.quota_preempt_json = Some(serde_json::to_string(&warning).map_err(err_str)?);
        task.updated_at = now;
        state.db.update_task(&task).map_err(err_str)?;
        let out = broadcast_task(state, &task);
        let reason = if has_redirect_key && action == "handoff" {
            "will hand off, then reassign instead of waiting for this account's window".to_string()
        } else {
            format!("will {action} when the preemption countdown expires")
        };
        return Ok(json!({
            "task": out,
            "until": resume_at,
            "applies": true,
            "reason": reason,
        }));
    }

    if params.is_some_and(|p| p.get("until").is_some_and(Value::is_null)) {
        task.quota_override_until = None;
        task.updated_at = now;
        state.db.update_task(&task).map_err(err_str)?;
        let out = broadcast_task(state, &task);
        return Ok(json!({
            "task": out,
            "until": Value::Null,
            "applies": false,
            "reason": "the override is withdrawn; the usual quota gate applies again",
        }));
    }

    let preempt_resume = task
        .quota_preempt_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.get("resumeAt").and_then(Value::as_i64));
    let until = opt_i64(params, "until")
        .or(preempt_resume)
        .or(task.hold_until)
        .or(task.not_before)
        .unwrap_or(now + QUOTA_OVERRIDE_FALLBACK_MS);

    let prev_status = task.status.clone();
    let prev_hold_reason = task.hold_reason.clone();
    let prev_hold_until = task.hold_until;
    let has_preempt = task.quota_preempt_json.is_some();

    task.quota_override_until = Some(until);
    task.updated_at = now;
    state.db.update_task(&task).map_err(err_str)?;

    let mut resumed = false;
    if prev_status == "paused_quota" {
        task = resume_task(&state.db, &task.id, now).map_err(err_str)?;
        state.nudge_scheduler();
        resumed = true;
    }

    let applies = (prev_status == "ready" && prev_hold_until.is_some_and(|h| h > now))
        || resumed
        || has_preempt;
    let reason = if applies {
        let what = prev_hold_reason
            .as_deref()
            .unwrap_or(if resumed {
                "preemption paused_quota"
            } else {
                "the quota gate"
            });
        format!("{what} — overridden until {until}")
    } else {
        "nothing is holding this task on quota right now; the override is recorded and will apply if something does before it expires".to_string()
    };

    append_task_message(
        &state.db,
        &task.id,
        "system",
        "Quota gate overridden",
        None,
        None,
        Some(&reason),
        now,
    )
    .map_err(err_str)?;

    let fresh = state.db.get_task(&task.id).map_err(err_str)?.unwrap_or(task);
    let out = broadcast_task(state, &fresh);
    Ok(json!({
        "task": out,
        "until": until,
        "applies": applies,
        "reason": reason,
    }))
}

// --------------------------------------------------------------------------- 7. task.restore

fn rpc_task_restore(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task(state, id)?;
    let now = now_ms();
    restore_task(&state.db, &task.id, now).map_err(err_str)?;
    admit(&state.db, &task.id, now).map_err(err_str)?;
    let fresh = state.db.get_task(&task.id).map_err(err_str)?.unwrap_or(task);
    let out = broadcast_task(state, &fresh);
    state.nudge_scheduler();
    Ok(out)
}

// --------------------------------------------------------------------------- 8. task.startNow

fn rpc_task_start_now(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut task = resolve_task(state, id)?;
    let now = now_ms();
    let has_pending_schedule =
        task.status == "scheduled" || task.not_before.is_some_and(|t| t > now);
    if !has_pending_schedule {
        return Ok(task_json(state, &task));
    }

    let was_not_before = task.not_before;
    task.not_before = None;
    task.updated_at = now;
    state.db.update_task(&task).map_err(err_str)?;

    let detail = match was_not_before {
        Some(ts) => format!(
            "It was scheduled for epoch ms {ts}. It is queued now and the scheduler dispatches it when a worker can take it."
        ),
        None => "It is queued now and the scheduler dispatches it when a worker can take it.".to_string(),
    };
    append_task_message(
        &state.db,
        &task.id,
        "system",
        "Schedule cancelled: started now",
        None,
        None,
        Some(&detail),
        now,
    )
    .map_err(err_str)?;

    admit(&state.db, &task.id, now).map_err(err_str)?;
    let fresh = state.db.get_task(&task.id).map_err(err_str)?.unwrap_or(task);
    let out = broadcast_task(state, &fresh);
    state.nudge_scheduler();
    Ok(out)
}

// --------------------------------------------------------------------------- 9 & 10. dependencies

fn rpc_task_add_dependency(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let depends_on = req_str(params, "dependsOn")?;
    let require = match opt_str(params, "require") {
        Some(raw) => DependencyRequirement::parse(raw).map_err(err_str)?,
        None => DependencyRequirement::Completed,
    };
    let task = resolve_task(state, id)?;
    let prereq = resolve_task(state, depends_on)?;
    let now = now_ms();

    attach_dependency(&state.db, &task.id, &prereq.id, require, now).map_err(err_str)?;
    let fresh = state.db.get_task(&task.id).map_err(err_str)?.unwrap_or(task);
    let out = broadcast_task(state, &fresh);
    let dependencies = dependencies_for(state, &fresh.id)?;
    Ok(json!({ "task": out, "dependencies": dependencies }))
}

fn rpc_task_remove_dependency(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let depends_on = req_str(params, "dependsOn")?;
    let task = resolve_task(state, id)?;
    let prereq = resolve_task(state, depends_on)?;
    let now = now_ms();

    detach_dependency(&state.db, &task.id, &prereq.id, now).map_err(err_str)?;
    let fresh = state.db.get_task(&task.id).map_err(err_str)?.unwrap_or(task);
    let out = broadcast_task(state, &fresh);
    let dependencies = dependencies_for(state, &fresh.id)?;
    state.nudge_scheduler();
    Ok(json!({ "task": out, "dependencies": dependencies }))
}

// --------------------------------------------------------------------------- 11. task.setFinishPolicy

fn rpc_task_set_finish_policy(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let policy_raw = req_str(params, "finishPolicy")?;
    let finish_policy = normalize_finish_policy_choice(policy_raw)?;
    let mut task = resolve_task(state, id)?;
    let prev_status = task.status.clone();
    let project = project_for_task(state, &task)?;
    let in_trunk = project
        .as_ref()
        .is_some_and(|p| effective_workspace_mode(None, Some(&task), Some(p)) == "trunk");

    if in_trunk && task.kind != "conversation" {
        let resolved = effective_finish_policy(Some(&finish_policy), Some(&task), project.as_ref());
        if let Some(conflict) = trunk_policy_conflict(&resolved) {
            return Err(format!("t{} works in the trunk: {conflict}", task.seq));
        }
    }

    task.finish_policy = finish_policy.clone();
    task.updated_at = now_ms();
    state.db.update_task(&task).map_err(err_str)?;

    let wants_landing = matches!(
        finish_policy.as_str(),
        "commit-and-merge" | "commit-and-push" | "pull-request"
    );
    if !wants_landing || prev_status != "awaiting_human" || (task.branch.is_none() && !in_trunk) {
        let out = broadcast_task(state, &task);
        return Ok(json!({ "task": out, "landed": false }));
    }

    attempt_land_task(state, &task)
}

// --------------------------------------------------------------------------- 12. task.setModel

pub(crate) fn rpc_task_set_model(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut task = resolve_task(state, id)?;
    let mut map = parse_constraints_map(&task);

    let asked = asked_tags(params)?;
    let mut model: Option<String> = map
        .get("model")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let mut model_policy: Option<String> = map
        .get("modelPolicy")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let mut model_tags: Option<Vec<String>> = map
        .get("modelTags")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        });
    let mut effort: Option<String> = match params.and_then(|v| v.get("effort")) {
        Some(v) if v.is_null() => None,
        Some(v) => v
            .as_str()
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        None => map
            .get("effort")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    };

    if let Some(p) = params.and_then(|v| v.get("modelPolicy")) {
        if p.is_null() {
            model_policy = None;
        } else if let Some(s) = p.as_str() {
            if s != "auto" && s != "inherit" && s != "smart" {
                return Err(format!("invalid modelPolicy '{s}'"));
            }
            model_policy = Some(s.to_string());
        } else {
            return Err("modelPolicy must be 'auto', 'inherit', 'smart', or null".to_string());
        }
    }
    if let Some(ref tags) = asked {
        model_tags = if tags.is_empty() {
            None
        } else {
            Some(tags.clone())
        };
    }

    if let Some(raw_model) = params.and_then(|v| v.get("model")) {
        if raw_model.is_null() {
            model = None;
            if params.and_then(|v| v.get("modelPolicy")).is_none() {
                model_policy = Some("inherit".to_string());
            }
            if !(model_policy.as_deref() == Some("auto") && asked.is_some()) {
                model_tags = None;
            }
        } else if let Some(s) = raw_model.as_str() {
            if s == "__inherit__" || s == "policy:inherit" {
                model = None;
                model_policy = Some("inherit".to_string());
                model_tags = None;
            } else if s == "__auto__" || s == "policy:auto" {
                model = None;
                model_policy = Some("auto".to_string());
                if asked.is_none() {
                    model_tags = None;
                }
            } else if s == "__smart__" || s == "policy:smart" {
                model = None;
                model_policy = Some("smart".to_string());
                model_tags = None;
                effort = None;
                map.remove("workerId");
                map.remove("adapterId");
                map.remove("smartRoute");
            } else if let Some(tier) = s
                .strip_prefix("__auto__:")
                .or_else(|| s.strip_prefix("policy:auto:"))
            {
                if matches!(tier, "high" | "med" | "low") {
                    model = None;
                    model_policy = Some("auto".to_string());
                    model_tags = Some(vec![warmstart_core::modeltags::as_tier_tag(tier)]);
                } else {
                    return Err(format!("invalid auto model tier '{tier}'"));
                }
            } else if !s.is_empty() {
                model = Some(s.to_string());
                if params.and_then(|v| v.get("modelPolicy")).is_none() {
                    model_policy = None;
                }
                model_tags = None;
            } else {
                model = None;
                if params.and_then(|v| v.get("modelPolicy")).is_none() {
                    model_policy = Some("inherit".to_string());
                }
                model_tags = None;
            }
        } else {
            return Err("model must be a string or null".to_string());
        }
    }

    if let Some(ref m) = model {
        let is_orch = warmstart_core::orchestrator::is_orchestrator_model_id(Some(m));
        if is_orch {
            effort = None;
        }
        let worker_opt = map
            .get("workerId")
            .and_then(Value::as_str)
            .and_then(|wid| state.db.get_worker(wid).ok().flatten());
        let adapter_id = worker_opt
            .as_ref()
            .map(|w| w.adapter_id.as_str())
            .or_else(|| map.get("adapterId").and_then(Value::as_str));
        if let Some(adapter_id) = adapter_id {
            let spec = resolve_adapter_model_spec(state, adapter_id, worker_opt.as_ref(), m)?;
            if !is_orch {
                if let Some(ref eff) = effort {
                    if spec.effort_levels.is_empty() || !spec.effort_levels.iter().any(|e| e == eff)
                    {
                        effort = None;
                    }
                }
            }
        }
    }

    match model {
        Some(m) => {
            map.insert("model".to_string(), Value::String(m));
        }
        None => {
            map.remove("model");
        }
    }
    match model_policy {
        Some(mp) => {
            map.insert("modelPolicy".to_string(), Value::String(mp));
        }
        None => {
            map.remove("modelPolicy");
        }
    }
    match model_tags {
        Some(tags) => {
            map.insert(
                "modelTags".to_string(),
                Value::Array(tags.into_iter().map(Value::String).collect()),
            );
        }
        None => {
            map.remove("modelTags");
        }
    }
    match effort {
        Some(e) => {
            map.insert("effort".to_string(), Value::String(e));
        }
        None => {
            map.remove("effort");
        }
    }

    let validated = validate_constraints_map(state, &map)?;
    let mut validated = validated;
    if validated.get("modelPolicy").and_then(Value::as_str) != Some("smart") {
        validated.remove("smartRoute");
    } else if params.and_then(|v| v.get("modelPolicy")).and_then(Value::as_str) == Some("smart")
        || matches!(
            params.and_then(|v| v.get("model")).and_then(Value::as_str),
            Some("__smart__" | "policy:smart")
        )
    {
        validated.remove("smartRoute");
        validated.remove("modelTags");
    }
    task.constraints_json = serde_json::to_string(&Value::Object(validated)).map_err(err_str)?;
    let status = parse_status(&task.status).map_err(err_str)?;
    if is_resting_status(status) {
        task.hold_reason = None;
    }
    let now = now_ms();
    let _ = state.db.write(|tx| {
        tx.execute(
            "update consults
                set status = 'failed',
                    outcome = 'Dropped: assignment changed',
                    ended_at = coalesce(ended_at, ?)
              where kind = 'smart_route' and subject_id = ? and status = 'pending'",
            (now, &task.id),
        )?;
        Ok(())
    });
    task.updated_at = now;
    state.db.update_task(&task).map_err(err_str)?;
    if task.constraints_json.contains("\"smart\"") && status == TaskStatus::Ready {
        state.nudge_scheduler();
    }
    Ok(broadcast_task(state, &task))
}

// --------------------------------------------------------------------------- 13. task.setWorker

pub(crate) fn rpc_task_set_worker(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut task = resolve_task(state, id)?;
    let now = now_ms();
    let status = parse_status(&task.status).map_err(err_str)?;
    let resting = is_resting_status(status);
    let mut map = parse_constraints_map(&task);
    let asked = asked_tags(params)?;

    let worker_id_opt = match params.and_then(|p| p.get("workerId")) {
        Some(v) if v.is_null() => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| "workerId must be a string or null".to_string())?
                .to_string(),
        ),
        None => None,
    };

    let Some(worker_id) = worker_id_opt.filter(|s| !s.is_empty()) else {
        for key in [
            "workerId",
            "adapterId",
            "model",
            "effort",
            "modelPolicy",
            "workerIds",
            "smartRoute",
        ] {
            map.remove(key);
        }
        let asked_policy = opt_str(params, "modelPolicy");
        if asked_policy == Some("smart") {
            map.insert("modelPolicy".to_string(), Value::String("smart".to_string()));
            map.remove("modelTags");
        } else if asked_policy == Some("inherit") {
            map.insert("modelPolicy".to_string(), Value::String("inherit".to_string()));
            map.remove("modelTags");
        } else if let Some(tags) = asked {
            if tags.is_empty() {
                map.remove("modelTags");
            } else {
                map.insert(
                    "modelTags".to_string(),
                    Value::Array(tags.into_iter().map(Value::String).collect()),
                );
            }
        }
        let _ = state.db.write(|tx| {
            tx.execute(
                "update consults
                    set status = 'failed',
                        outcome = 'Dropped: assignment changed',
                        ended_at = coalesce(ended_at, ?)
                  where kind = 'smart_route' and subject_id = ? and status = 'pending'",
                (now, &task.id),
            )?;
            Ok(())
        });
        let _ = void_for_task(&state.db, &task.id, now);
        task.constraints_json = serde_json::to_string(&Value::Object(map)).map_err(err_str)?;
        if resting {
            task.hold_reason = None;
            task.assignee = None;
            task.assignee_hint = None;
        }
        task.updated_at = now;
        state.db.update_task(&task).map_err(err_str)?;
        if asked_policy == Some("smart") {
            state.nudge_scheduler();
        }
        return Ok(broadcast_task(state, &task));
    };

    let worker = state
        .db
        .get_worker(&worker_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("unknown worker '{worker_id}'"))?;
    if worker.retired_at.is_some() {
        return Err(format!("worker '{worker_id}' is retired"));
    }

    let prev_worker_id = map
        .get("workerId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    if prev_worker_id.as_deref() != Some(worker.id.as_str()) {
        let _ = void_for_task(&state.db, &task.id, now);
    }

    let prev_adapter = map
        .get("adapterId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let adapter_changed = prev_adapter
        .as_deref()
        .is_some_and(|a| a != worker.adapter_id);

    let has_model_choice = params.is_some_and(|p| {
        p.get("model").is_some()
            || p.get("modelPolicy").is_some()
            || p.get("effort").is_some()
            || p.get("modelClass").is_some()
            || p.get("modelTags").is_some()
    });

    let model: Option<String> = if has_model_choice {
        let requested = opt_str(params, "model")
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let Some(ref m) = requested {
            let _ = resolve_adapter_model_spec(state, &worker.adapter_id, Some(&worker), m)?;
        }
        requested
    } else if !adapter_changed {
        map.get("model")
            .and_then(Value::as_str)
            .filter(|existing| {
                resolve_adapter_model_spec(state, &worker.adapter_id, Some(&worker), existing).is_ok()
            })
            .map(ToOwned::to_owned)
    } else {
        None
    };

    let mut effort: Option<String> = if has_model_choice {
        opt_str(params, "effort")
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    } else if model.is_some() && !adapter_changed {
        map.get("effort")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    } else {
        None
    };

    if let (Some(ref m), Some(ref eff)) = (&model, &effort) {
        if warmstart_core::orchestrator::is_orchestrator_model_id(Some(m)) {
            effort = None;
        } else if let Ok(spec) =
            resolve_adapter_model_spec(state, &worker.adapter_id, Some(&worker), m)
        {
            if spec.effort_levels.is_empty() || !spec.effort_levels.iter().any(|e| e == eff) {
                effort = None;
            }
        }
    }

    let model_policy: Option<String> = if has_model_choice {
        opt_str(params, "modelPolicy")
            .map(ToOwned::to_owned)
            .or_else(|| {
                if model.is_some() {
                    None
                } else {
                    Some("inherit".to_string())
                }
            })
    } else if adapter_changed || model.is_none() {
        Some("inherit".to_string())
    } else {
        map.get("modelPolicy")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    };

    map.remove("workerIds");
    map.remove("smartRoute");
    let _ = state.db.write(|tx| {
        tx.execute(
            "update consults
                set status = 'failed',
                    outcome = 'Dropped: worker pinned manually',
                    ended_at = coalesce(ended_at, ?)
              where kind = 'smart_route' and subject_id = ? and status = 'pending'",
            (now, &task.id),
        )?;
        Ok(())
    });
    map.insert("workerId".to_string(), Value::String(worker.id.clone()));
    map.insert(
        "adapterId".to_string(),
        Value::String(worker.adapter_id.clone()),
    );
    match model {
        Some(m) => {
            map.insert("model".to_string(), Value::String(m));
        }
        None => {
            map.remove("model");
        }
    }
    match effort {
        Some(e) => {
            map.insert("effort".to_string(), Value::String(e));
        }
        None => {
            map.remove("effort");
        }
    }
    match model_policy {
        Some(mp) => {
            map.insert("modelPolicy".to_string(), Value::String(mp));
        }
        None => {
            map.remove("modelPolicy");
        }
    }
    if let Some(tags) = asked {
        if tags.is_empty() {
            map.remove("modelTags");
        } else {
            map.insert(
                "modelTags".to_string(),
                Value::Array(tags.into_iter().map(Value::String).collect()),
            );
        }
    } else if map.contains_key("model") {
        map.remove("modelTags");
    }

    let validated = validate_constraints_map(state, &map)?;
    task.constraints_json = serde_json::to_string(&Value::Object(validated)).map_err(err_str)?;
    if resting {
        task.hold_reason = None;
        task.assignee_hint = Some(worker.id);
    }
    task.updated_at = now;
    state.db.update_task(&task).map_err(err_str)?;
    Ok(broadcast_task(state, &task))
}

// --------------------------------------------------------------------------- 14..20. simple task setters

fn rpc_task_set_priority(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let priority = req_str(params, "priority")?;
    if !matches!(priority, "P0" | "P1" | "P2" | "P3") {
        return Err(format!("invalid priority '{priority}'; expected P0..P3"));
    }
    let mut task = resolve_task(state, id)?;
    task.priority = priority.to_string();
    task.updated_at = now_ms();
    state.db.update_task(&task).map_err(err_str)?;
    let out = broadcast_task(state, &task);
    state.nudge_scheduler();
    Ok(out)
}

pub(crate) fn rpc_task_set_session_sharing(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let sharing = req_str(params, "sessionSharing")?;
    if !matches!(sharing, "inherit" | "on" | "off") {
        return Err(format!(
            "invalid sessionSharing '{sharing}'; expected 'inherit', 'on', or 'off'"
        ));
    }
    let mut task = resolve_task(state, id)?;
    task.session_sharing = sharing.to_string();
    task.updated_at = now_ms();
    state.db.update_task(&task).map_err(err_str)?;
    Ok(broadcast_task(state, &task))
}

pub(crate) fn rpc_task_set_auto_compact(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mode = req_str(params, "autoCompact")?;
    if !matches!(mode, "inherit" | "on" | "off") {
        return Err(format!(
            "invalid autoCompact '{mode}'; expected 'inherit', 'on', or 'off'"
        ));
    }
    let mut task = resolve_task(state, id)?;
    task.auto_compact = mode.to_string();
    task.updated_at = now_ms();
    state.db.update_task(&task).map_err(err_str)?;
    Ok(broadcast_task(state, &task))
}

fn rpc_task_set_epoch_policy(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let raw_policy = params
        .and_then(|p| p.get("policy"))
        .unwrap_or(&Value::Null);
    let cleaned = crate::runtime::epoch::sanitize_task_epoch_policy_patch(raw_policy)?;
    let mut task = resolve_task(state, id)?;
    task.epoch_policy_json = cleaned
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(err_str)?;
    task.updated_at = now_ms();
    state.db.update_task(&task).map_err(err_str)?;
    Ok(broadcast_task(state, &task))
}

fn rpc_task_rollout_epoch(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task(state, id)?;
    let custom_brief = opt_str(params, "brief");
    let extra_instructions = opt_str(params, "instructions");
    let brief_mode_override = match opt_str(params, "briefMode") {
        Some("daemon") => Some(crate::runtime::epoch::EpochBriefMode::Daemon),
        Some("hybrid") => Some(crate::runtime::epoch::EpochBriefMode::Hybrid),
        Some(other) => return Err(format!("invalid briefMode '{other}'")),
        None => None,
    };
    crate::runtime::epoch::manual_rollout_epoch(
        state,
        &state.runtime_tracker,
        &task,
        custom_brief,
        extra_instructions,
        brief_mode_override,
        now_ms(),
    )
}

fn rpc_task_set_stats_excluded(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let excluded = opt_bool(params, "excluded")
        .ok_or_else(|| "missing boolean 'excluded' param".to_string())?;
    let mut task = resolve_task(state, id)?;
    task.stats_excluded = excluded;
    task.updated_at = now_ms();
    state.db.update_task(&task).map_err(err_str)?;
    Ok(broadcast_task(state, &task))
}

pub(crate) fn rpc_task_set_workspace_mode(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mode = req_str(params, "workspaceMode")?;
    if !matches!(mode, "inherit" | "worktree" | "trunk") {
        return Err(format!(
            "not a workspace mode: {mode}; expected 'inherit', 'worktree', or 'trunk'"
        ));
    }
    let mut task = resolve_task(state, id)?;
    let run_count: i64 = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select count(*) from runs where task_id = ?")?;
            let n: i64 = stmt.query_row([&task.id], |r| r.get(0))?;
            Ok(n)
        })
        .map_err(err_str)?;
    if run_count > 0 {
        return Err(format!(
            "t{} has already run; workspace mode cannot be changed after the first run",
            task.seq
        ));
    }
    if let Some(project) = project_for_task(state, &task)? {
        if mode == "worktree" && project_trunk_only(&project) {
            return Err(format!(
                "{} is trunk-only (no worktree pool): run t{} in the trunk, or raise the workspace pool in Project settings",
                project.name, task.seq
            ));
        }
        if effective_workspace_mode(Some(mode), Some(&task), Some(&project)) == "trunk"
            && task.kind != "conversation"
        {
            let policy = effective_finish_policy(None, Some(&task), Some(&project));
            if let Some(conflict) = trunk_policy_conflict(&policy) {
                return Err(format!("t{} cannot work in the trunk: {conflict}", task.seq));
            }
        }
    }
    task.workspace_mode = mode.to_string();
    let cleared_hold = task.status == "ready"
        && task
            .hold_reason
            .as_deref()
            .is_some_and(|r| r.starts_with("workspace held:"));
    let now = now_ms();
    if cleared_hold {
        crate::runtime::turn_handler::close_ended_sessions_for_task(state, &task.id, now);
        task.hold_reason = None;
        task.hold_until = None;
    }
    task.updated_at = now;
    state.db.update_task(&task).map_err(err_str)?;
    if cleared_hold {
        state.nudge_scheduler();
    }
    Ok(broadcast_task(state, &task))
}

pub(crate) fn rpc_task_set_completion_mode(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mode = req_str(params, "completionMode")?;
    if !matches!(mode, "inherit" | "autonomous" | "checkpointed") {
        return Err(format!(
            "invalid completionMode '{mode}'; expected 'inherit', 'autonomous', or 'checkpointed'"
        ));
    }
    let mut task = resolve_task(state, id)?;
    task.completion_mode = mode.to_string();
    task.updated_at = now_ms();
    state.db.update_task(&task).map_err(err_str)?;
    Ok(broadcast_task(state, &task))
}

pub(crate) fn rpc_task_set_objective(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let raw_obj = params
        .and_then(|p| p.get("objective"))
        .ok_or_else(|| "missing 'objective' param".to_string())?;
    let objective_json = if raw_obj.is_null() || raw_obj.as_str() == Some("inherit") {
        None
    } else if let Some(preset_str) = raw_obj.as_str() {
        let preset = match preset_str {
            "economy" => ObjectivePreset::Economy,
            "balanced" => ObjectivePreset::Balanced,
            "velocity" => ObjectivePreset::Velocity,
            "quality" => ObjectivePreset::Quality,
            other => return Err(format!("unknown objective preset '{other}'")),
        };
        let norm = preset.weights();
        Some(serde_json::to_string(&norm).map_err(err_str)?)
    } else if let Some(map) = raw_obj.as_object() {
        let cost = map
            .get("cost")
            .and_then(Value::as_f64)
            .ok_or_else(|| "objective.cost must be a finite number".to_string())?;
        let velocity = map
            .get("velocity")
            .and_then(Value::as_f64)
            .ok_or_else(|| "objective.velocity must be a finite number".to_string())?;
        let quality = map
            .get("quality")
            .and_then(Value::as_f64)
            .ok_or_else(|| "objective.quality must be a finite number".to_string())?;
        if !cost.is_finite()
            || !velocity.is_finite()
            || !quality.is_finite()
            || cost < 0.0
            || velocity < 0.0
            || quality < 0.0
            || (cost + velocity + quality) <= 0.0
        {
            return Err("objective weights must be finite, non-negative, and sum > 0".to_string());
        }
        let norm = normalise_objective(Objective {
            cost,
            velocity,
            quality,
        });
        Some(serde_json::to_string(&norm).map_err(err_str)?)
    } else {
        return Err("objective must be 'inherit', a preset name, or { cost, velocity, quality }".to_string());
    };

    let mut task = resolve_task(state, id)?;
    task.objective_json = objective_json;
    task.updated_at = now_ms();
    state.db.update_task(&task).map_err(err_str)?;
    Ok(broadcast_task(state, &task))
}

// --------------------------------------------------------------------------- 21. task.land

pub(crate) fn attempt_land_task(state: &RpcState, task: &Task) -> Result<Value, String> {
    let now = now_ms();
    let fail = |reason: String, t: &Task| -> Result<Value, String> {
        let mut updated = t.clone();
        updated.hold_reason = Some(format!("Retry landing failed: {reason}"));
        updated.updated_at = now;
        let _ = state.db.update_task(&updated);
        let _ = append_task_message(
            &state.db,
            &updated.id,
            "system",
            &format!("Retry did not land: {reason}"),
            None,
            Some("landing.failed"),
            Some(&reason),
            now,
        );
        let out = broadcast_task(state, &updated);
        Ok(json!({ "task": out, "landed": false, "reason": reason }))
    };

    let Some(project) = project_for_task(state, task)? else {
        return fail("this task belongs to no project".to_string(), task);
    };
    if !project_uses_git_branches(&project) {
        return fail("this project is not a git repository".to_string(), task);
    }
    let Some(branch) = task.branch.as_deref() else {
        return fail("this task has no branch to land".to_string(), task);
    };

    let cfg = project_config(&project);
    if crate::runtime::auto_land::resolve_strategy_for_task(state, task, &cfg)
        == warmstart_workflow::landing::LandingStrategy::MergeBranch
    {
        return match crate::runtime::auto_land::land_completed_task(
            state,
            &state.runtime_tracker,
            &state.check_cache,
            &task.id,
            crate::scheduler_loop::DEFAULT_CHECK_TIMEOUT_MS,
            now,
        ) {
            Ok(crate::runtime::auto_land::AutoLandResult::Landed { .. }) => {
                let fresh = state.db.get_task(&task.id).ok().flatten().unwrap_or_else(|| task.clone());
                Ok(json!({ "task": task_json(state, &fresh), "landed": true }))
            }
            Ok(crate::runtime::auto_land::AutoLandResult::Queued { reason, .. }) => {
                let fresh = state.db.get_task(&task.id).ok().flatten().unwrap_or_else(|| task.clone());
                Ok(json!({ "task": task_json(state, &fresh), "landed": false, "queued": true, "reason": reason }))
            }
            Ok(crate::runtime::auto_land::AutoLandResult::Held { reason, .. })
            | Ok(crate::runtime::auto_land::AutoLandResult::AutoRetried { reason, .. }) => {
                let fresh = state.db.get_task(&task.id).ok().flatten().unwrap_or_else(|| task.clone());
                Ok(json!({ "task": task_json(state, &fresh), "landed": false, "reason": reason }))
            }
            Ok(crate::runtime::auto_land::AutoLandResult::LeftOnBranch { .. }) => {
                let fresh = state.db.get_task(&task.id).ok().flatten().unwrap_or_else(|| task.clone());
                Ok(json!({ "task": task_json(state, &fresh), "landed": false }))
            }
            Err(err) => fail(err, task),
        };
    }

    match state
        .runtime_tracker
        .try_begin_project_landing(&project.id, &task.id, true)
    {
        Ok(true) => {}
        Ok(false) => {
            return Ok(json!({
                "task": task_json(state, task),
                "landed": false,
                "reason": "task is already landing"
            }));
        }
        Err(holder) => {
            let reason = crate::runtime::auto_land::format_landing_queue_reason(state, &holder);
            let queued_task = set_status(
                &state.db,
                &task.id,
                TaskStatus::LandingQueued,
                StatusExtra {
                    assignee: Some(None),
                    hold_reason: Some(Some(reason.clone())),
                    ..Default::default()
                },
                now,
            )
            .map_err(err_str)?;
            if task.status != "landing_queued" {
                let _ = append_task_message(
                    &state.db,
                    &task.id,
                    "system",
                    &reason,
                    None,
                    Some("landing_queued"),
                    None,
                    now,
                );
            }
            let out = broadcast_task(state, &queued_task);
            return Ok(json!({ "task": out, "landed": false, "queued": true, "reason": reason }));
        }
    }
    struct AttemptLandingGuard<'a> {
        state: &'a RpcState,
        project_id: &'a str,
        task_id: &'a str,
        armed: bool,
    }
    impl AttemptLandingGuard<'_> {
        fn release(&mut self) {
            if self.armed {
                self.armed = false;
                self.state
                    .runtime_tracker
                    .end_project_landing(self.project_id, self.task_id, true);
            }
        }
    }
    impl Drop for AttemptLandingGuard<'_> {
        fn drop(&mut self) {
            if self.armed {
                self.armed = false;
                self.state
                    .runtime_tracker
                    .end_project_landing(self.project_id, self.task_id, true);
                if let Ok(Some(fresh)) = self.state.db.get_task(self.task_id) {
                    broadcast_task(self.state, &fresh);
                }
                self.state.nudge_scheduler();
            }
        }
    }
    let mut landing_guard = AttemptLandingGuard {
        state,
        project_id: &project.id,
        task_id: &task.id,
        armed: true,
    };
    let fail_guarded = |reason: String, t: &Task, guard: &mut AttemptLandingGuard<'_>| {
        guard.release();
        let res = fail(reason, t);
        state.nudge_scheduler();
        res
    };
    broadcast_task(state, task);

    let root = Path::new(&project.root);
    let backend = GitBackend;
    let target = landing_target_for(task, &project);
    let ref_name = match landed_ref(&backend, root, &target) {
        Ok(r) => r,
        Err(e) => return fail_guarded(e.to_string(), task, &mut landing_guard),
    };
    let unique = match commits_only_on(&backend, root, branch, &target, &[]) {
        Ok(n) => n,
        Err(e) => return fail_guarded(e.to_string(), task, &mut landing_guard),
    };
    if unique == 0 {
        return fail_guarded(
            format!("branch '{branch}' has no commits beyond '{ref_name}'"),
            task,
            &mut landing_guard,
        );
    }

    let policy = effective_finish_policy(None, Some(task), Some(&project));
    if matches!(policy.as_str(), "commit-and-push" | "pull-request") {
        let trust = configured_trust(&project);
        if let Some(refusal) = origin_refusal(root, OriginAction::Push, |_| trust, None)
            .map_err(err_str)?
        {
            return fail_guarded(refusal, task, &mut landing_guard);
        }
    }

    // Refuse merging into a dirty trunk or a trunk sitting on another branch.
    let current = backend.current_branch(root).ok().flatten();
    if current.as_deref() != Some(target.as_str()) {
        return fail_guarded(
            format!(
                "trunk checkout is on '{}' instead of '{target}'",
                current.as_deref().unwrap_or("detached HEAD")
            ),
            task,
            &mut landing_guard,
        );
    }
    let changes = backend.changes(root).map_err(err_str)?;
    if !changes.dirty_files.is_empty() || !changes.untracked_files.is_empty() {
        return fail_guarded(
            format!(
                "trunk has {} uncommitted file(s); clean the trunk before landing",
                changes.dirty_files.len() + changes.untracked_files.len()
            ),
            task,
            &mut landing_guard,
        );
    }

    let base_sha = try_git_text(root, &["rev-parse", &target])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("target branch '{target}' not found"))?;
    let branch_shas: Vec<String> =
        try_git_text(root, &["rev-list", "--reverse", &format!("{base_sha}..{branch}")])
            .map(|s| {
                s.lines()
                    .map(str::trim)
                    .filter(|l| is_sha40(l))
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();

    if let Err(err) = git(root, &["merge", "--no-edit", branch]) {
        let conflicted = crate::runtime::auto_land::collect_conflicted_files(root);
        let _ = git(root, &["merge", "--abort"]);
        return fail_guarded(
            crate::runtime::auto_land::format_conflict_reason(
                "merge",
                branch,
                &target,
                &conflicted,
                &err,
            ),
            task,
            &mut landing_guard,
        );
    }

    let head_sha = try_git_text(root, &["rev-parse", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    // Record landed commits in `task_commits`.
    for (idx, sha) in branch_shas.iter().enumerate() {
        let subject = try_git_text(root, &["log", "-1", "--format=%s", sha])
            .map(|s| s.trim().to_string());
        let _ = state.db.write(|tx| {
            tx.execute(
                "insert or ignore into task_commits (task_id, sha, subject, authored_at, target, recorded_at, source, position)
                 values (?, ?, ?, ?, ?, ?, 'landing', ?)",
                (
                    &task.id,
                    sha,
                    &subject,
                    now,
                    &target,
                    now,
                    idx as i64,
                ),
            )?;
            Ok(())
        });
    }

    let mut updated = task.clone();
    updated.landed_base_sha = Some(base_sha);
    updated.landed_head_sha = head_sha.clone();
    updated.updated_at = now;
    state.db.update_task(&updated).map_err(err_str)?;

    let landed_task = set_status(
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

    let short = head_sha
        .as_deref()
        .map(|s| &s[..s.len().min(8)])
        .unwrap_or("head");
    append_task_message(
        &state.db,
        &task.id,
        "system",
        &format!("Landed as {short} on {target}"),
        None,
        Some("landing.landed"),
        Some(&format!(
            "Merged {unique} commit(s) from '{branch}' onto '{target}'."
        )),
        now,
    )
    .map_err(err_str)?;

    landing_guard.release();
    crate::runtime::delegation::on_task_settled(state, &task.id, now);
    let out = broadcast_task(state, &landed_task);
    state.nudge_scheduler();
    Ok(json!({ "task": out, "landed": true }))
}

fn rpc_task_land(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task(state, id)?;
    attempt_land_task(state, &task)
}

// --------------------------------------------------------------------------- 22 & 23. upstreamPreview / proposeUpstream

struct UpstreamContext {
    task: Task,
    project: Project,
    remote: String,
    upstream: String,
    fork_owner: String,
    target: String,
    fork_only: Vec<String>,
}

fn upstream_context(state: &RpcState, task_id: &str) -> Result<UpstreamContext, String> {
    let task = resolve_task(state, task_id)?;
    let project = project_for_task(state, &task)?
        .ok_or_else(|| "this task belongs to no project".to_string())?;
    let remote = upstream_remote_for(&project).ok_or_else(|| {
        "this project names no upstream. Propose upstream works once your fork is home — Project settings → Make my fork home.".to_string()
    })?;
    let root = Path::new(&project.root);
    let upstream_url = try_git_text(root, &["remote", "get-url", &remote])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let origin_url = try_git_text(root, &["remote", "get-url", "origin"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let upstream = upstream_url.as_deref().and_then(parse_github_repo);
    let fork = origin_url.as_deref().and_then(parse_github_repo);
    let (Some((up_owner, up_repo)), Some((fork_owner, _))) = (upstream, fork) else {
        return Err(format!(
            "a proposal needs `{remote}` and origin on github.com ({remote}: {}; origin: {})",
            upstream_url.as_deref().unwrap_or("missing"),
            origin_url.as_deref().unwrap_or("missing"),
        ));
    };
    let target = landing_target_for(&task, &project);
    let fork_only = fork_only_paths(&project);
    Ok(UpstreamContext {
        task,
        project,
        remote,
        upstream: format!("{up_owner}/{up_repo}"),
        fork_owner,
        target,
        fork_only,
    })
}

fn path_matches_fork_only(path: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pat| {
        let p = pat.trim_start_matches("./");
        if let Some(prefix) = p.strip_suffix("/**") {
            path == prefix || path.starts_with(&format!("{prefix}/"))
        } else if let Some(prefix) = p.strip_suffix("/*") {
            path.starts_with(&format!("{prefix}/")) && !path[prefix.len() + 1..].contains('/')
        } else {
            path == p
        }
    })
}

fn read_upstream_proposal(state: &RpcState, ctx: &UpstreamContext) -> Result<Value, String> {
    let root = Path::new(&ctx.project.root);
    let base_ref = format!("refs/remotes/{}/{}", ctx.remote, ctx.target);
    let base_sha = try_git_text(root, &["rev-parse", "--verify", "--quiet", &base_ref])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!(
                "`{}/{}` does not exist, so there is nothing to propose onto",
                ctx.remote, ctx.target
            )
        })?;

    let mut shas: Vec<String> = Vec::new();
    if let Some(branch) = ctx.task.branch.as_deref() {
        let br_ref = format!("refs/heads/{branch}");
        if try_git_text(root, &["rev-parse", "--verify", "--quiet", &br_ref]).is_some() {
            let mut args = vec!["rev-list", "--reverse", "--no-merges", branch, "--not", &base_sha];
            let origin_target = format!("origin/{}", ctx.target);
            let has_local_target = try_git_text(
                root,
                &["rev-parse", "--verify", "--quiet", &format!("{}^{{commit}}", ctx.target)],
            )
            .is_some();
            let has_origin_target = try_git_text(
                root,
                &["rev-parse", "--verify", "--quiet", &format!("{origin_target}^{{commit}}")],
            )
            .is_some();
            if has_local_target {
                args.push(&ctx.target);
            }
            if has_origin_target {
                args.push(&origin_target);
            }
            if let Some(list) = try_git_text(root, &args) {
                shas = list
                    .lines()
                    .map(str::trim)
                    .filter(|s| is_sha40(s))
                    .map(ToOwned::to_owned)
                    .collect();
            }
        }
    }
    if shas.is_empty() {
        let recorded = task_commit_shas(state, &ctx.task.id)?;
        for sha in recorded {
            if git(root, &["cat-file", "-e", &format!("{sha}^{{commit}}")]).is_ok() {
                shas.push(sha);
            }
        }
    }

    let own: Vec<String> = shas
        .into_iter()
        .filter(|sha| git(root, &["merge-base", "--is-ancestor", sha, &base_sha]).is_err())
        .collect();
    if own.is_empty() {
        return Err(format!(
            "t{} has no commits that `{}/{}` does not already have",
            ctx.task.seq, ctx.remote, ctx.target
        ));
    }

    let mut commits = Vec::with_capacity(own.len());
    let mut subjects = Vec::with_capacity(own.len());
    let mut sends_any = false;
    for sha in own {
        let subject = try_git_text(root, &["log", "-1", "--format=%s", &sha])
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let files: Vec<String> =
            try_git_text(root, &["show", "--name-only", "--format=", &sha])
                .map(|s| {
                    s.lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
        let fork_only_hits: Vec<String> = if ctx.fork_only.is_empty() {
            Vec::new()
        } else {
            files
                .iter()
                .filter(|f| path_matches_fork_only(f, &ctx.fork_only))
                .cloned()
                .collect()
        };
        if files.is_empty() || files.iter().any(|f| !fork_only_hits.contains(f)) {
            sends_any = true;
        }
        subjects.push(subject.clone());
        commits.push(json!({
            "sha": sha,
            "subject": subject,
            "files": files,
            "forkOnly": fork_only_hits,
        }));
    }
    if !sends_any {
        return Err(format!(
            "every file t{} changed is one of this fork's own (Project settings › Fork-only paths), so there is nothing to propose upstream",
            ctx.task.seq
        ));
    }

    // Never leak the raw task title/prompt into the suggested PR title/body (t847).
    let title = subjects.last().cloned().unwrap_or_default();
    let body = if subjects.len() <= 1 {
        String::new()
    } else {
        subjects
            .iter()
            .map(|s| format!("- {s}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let branch = format!("warmstart/up-t{}", ctx.task.seq);
    let trust = configured_trust(&ctx.project);
    let (trust_status, trust_reason) = match trust {
        RepoTrust::Own => ("own", "operator maintains the repository"),
        RepoTrust::External => ("external", "the operator does not maintain origin"),
        RepoTrust::Unknown => ("unknown", "the operator's permission on origin is unknown"),
    };

    Ok(json!({
        "upstream": ctx.upstream,
        "base": ctx.target,
        "baseSha": base_sha,
        "branch": branch,
        "head": format!("{}:{branch}", ctx.fork_owner),
        "commits": commits,
        "title": title,
        "body": body,
        "trust": {
            "status": trust_status,
            "checkedAt": now_ms(),
            "reason": trust_reason,
        },
    }))
}

fn rpc_task_upstream_preview(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let ctx = upstream_context(state, id)?;
    read_upstream_proposal(state, &ctx)
}

fn rpc_task_propose_upstream(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let req_base_sha = req_str(params, "baseSha")?;
    let title = req_str(params, "title")?.trim();
    if title.is_empty() {
        return Err("a pull request needs a title".to_string());
    }
    let _body = opt_str(params, "body").unwrap_or("");
    let req_commits: Vec<String> = params
        .and_then(|p| p.get("commits"))
        .and_then(Value::as_array)
        .ok_or_else(|| "missing array 'commits' param".to_string())?
        .iter()
        .filter_map(Value::as_str)
        .map(ToOwned::to_owned)
        .collect();

    let ctx = upstream_context(state, id)?;
    let root = Path::new(&ctx.project.root);
    let trust = configured_trust(&ctx.project);

    // Explicit approval gate: `origin_refusal` MUST run before pushing or opening a PR on any
    // repository the operator does not maintain (AGENTS.md invariant, t903).
    let confirmed = opt_bool(params, "confirmed").unwrap_or(false);
    let origin_url = try_git_text(root, &["remote", "get-url", "origin"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let approval_url = opt_str(params, "originApprovalUrl").or(origin_url.as_deref());
    let pr_approval = if confirmed {
        approval_url.map(|url| OriginApproval {
            url,
            action: OriginAction::PullRequest,
        })
    } else {
        None
    };
    if let Some(reason) = origin_refusal(
        root,
        OriginAction::PullRequest,
        |_| trust,
        pr_approval.as_ref(),
    )
    .map_err(err_str)?
    {
        return Err(reason);
    }

    let push_approval = if confirmed {
        approval_url.map(|url| OriginApproval {
            url,
            action: OriginAction::Push,
        })
    } else {
        None
    };
    if let Some(reason) = origin_refusal(
        root,
        OriginAction::Push,
        |_| trust,
        push_approval.as_ref(),
    )
    .map_err(err_str)?
    {
        return Err(reason);
    }

    let proposal = read_upstream_proposal(state, &ctx)?;
    let now_base = proposal
        .get("baseSha")
        .and_then(Value::as_str)
        .unwrap_or("");
    let now_commits: Vec<String> = proposal
        .get("commits")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c.get("sha").and_then(Value::as_str))
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if now_base != req_base_sha || now_commits != req_commits {
        return Err(format!(
            "what would be sent changed since you looked (`{}/{}` or this task's commits moved). Nothing was sent; open the preview again.",
            ctx.remote, ctx.target
        ));
    }

    if warmstart_os::which("gh").is_none() {
        return Err("the GitHub CLI (gh) is not on PATH".to_string());
    }

    Err(format!(
        "upstream pull request submission requires interactive remote execution for {} ({} commit(s) verified)",
        ctx.upstream,
        req_commits.len()
    ))
}

// --------------------------------------------------------------------------- 24..27. resolve*

fn resolve_conflict_inner(state: &RpcState, task: &Task) -> Result<Value, String> {
    let Some(branch) = task.branch.as_deref() else {
        return Ok(json!({
            "task": task_json(state, task),
            "started": false,
            "reason": "this task has no branch to rebase",
        }));
    };
    let Some(project) = project_for_task(state, task)? else {
        return Ok(json!({
            "task": task_json(state, task),
            "started": false,
            "reason": "not a git project",
        }));
    };
    if !project_uses_git_branches(&project) {
        return Ok(json!({
            "task": task_json(state, task),
            "started": false,
            "reason": "not a git project",
        }));
    }
    if matches!(task.status.as_str(), "running" | "assigned") {
        return Ok(json!({
            "task": task_json(state, task),
            "started": false,
            "reason": "this task is already running; it will be asked when it reports",
        }));
    }

    let now = now_ms();
    let target = landing_target_for(task, &project);
    let checks = project_check_commands(&project);
    let check_step = if checks.is_empty() {
        "Run the relevant project checks after the final commit state is ready, and fix any failure before reporting complete.".to_string()
    } else {
        let joined = checks
            .iter()
            .map(|c| format!("`{c}`"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "Run every project check ({joined}) after the final commit state is ready, and fix any failure before reporting complete."
        )
    };
    let instruction = if project.vcs == "jj" {
        format!(
            "The landing failed because `{branch}` does not rebase cleanly onto `{target}`. Run `jj rebase -b {branch} -d {target}`, resolve every stored conflict in the working files, and confirm `jj log -r 'conflicts()'` is empty. Keep both sides of the change wherever they are compatible — the other side is work that has already landed. Once conflicts are resolved, describe your work on `{branch}` (`jj describe -m \"<message>\"` and `jj bookmark set {branch} -r @`). Do not `jj abandon` commits already on `{target}`, force-push, or use a destructive reset. {check_step} Confirm zero stored conflicts remain, then report the task complete again."
        )
    } else {
        format!(
            "The landing failed because `{branch}` does not rebase cleanly onto `{target}`. Run `git rebase {target}`, resolve every conflict, and finish the rebase. Keep both sides of the change wherever they are compatible — the other side is work that has already landed. Do not rewrite commits already on `{target}`, force-push, or use a destructive reset. {check_step} Confirm there are no conflict markers and the tree is clean, commit or amend any fixes, then report the task complete again."
        )
    };
    append_task_message(&state.db, &task.id, "human", &instruction, None, None, None, now)
        .map_err(err_str)?;

    let mut updated = task.clone();
    updated.conflict_asked_at = Some(now);
    updated.updated_at = now;
    state.db.update_task(&updated).map_err(err_str)?;

    let resumed = requeue_task(state, &updated, now)?;
    let out = broadcast_task(state, &resumed);
    Ok(json!({ "task": out, "started": true }))
}

fn resolve_checks_inner(state: &RpcState, task: &Task) -> Result<Value, String> {
    let Some(project) = project_for_task(state, task)? else {
        return Ok(json!({
            "task": task_json(state, task),
            "started": false,
            "reason": "not a git project",
        }));
    };
    if !project_uses_git_branches(&project) {
        return Ok(json!({
            "task": task_json(state, task),
            "started": false,
            "reason": "not a git project",
        }));
    }
    if matches!(task.status.as_str(), "running" | "assigned") {
        return Ok(json!({
            "task": task_json(state, task),
            "started": false,
            "reason": "this task is already running; it will be asked when it reports",
        }));
    }

    let now = now_ms();
    let detail = task
        .hold_reason
        .as_deref()
        .unwrap_or("Project checks failed");
    let branch = task.branch.as_deref().unwrap_or("the task branch");
    let checks = project_check_commands(&project);
    let check_step = if checks.is_empty() {
        "Then rerun the failing command in full and do not report complete until it exits 0.".to_string()
    } else {
        let joined = checks
            .iter()
            .map(|c| format!("`{c}`"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "Then run every project check in full, exactly as written ({joined}), in this workspace, and do not report complete until each one exits 0."
        )
    };
    let instruction = format!(
        "The landing failed because project verification checks failed on `{branch}`:\n\n{detail}\n\nStart from the failure named above and fix the cause. {check_step} Commit or amend the fixes on `{branch}` only after the checks pass, then report the task complete again."
    );
    append_task_message(&state.db, &task.id, "human", &instruction, None, None, None, now)
        .map_err(err_str)?;
    let resumed = requeue_task(state, task, now)?;
    let out = broadcast_task(state, &resumed);
    Ok(json!({ "task": out, "started": true }))
}

fn resolve_commit_inner(state: &RpcState, task: &Task) -> Result<Value, String> {
    let Some(project) = project_for_task(state, task)? else {
        return Ok(json!({
            "task": task_json(state, task),
            "started": false,
            "reason": "not a git project",
        }));
    };
    if !project_uses_git_branches(&project) {
        return Ok(json!({
            "task": task_json(state, task),
            "started": false,
            "reason": "not a git project",
        }));
    }
    if matches!(task.status.as_str(), "running" | "assigned") {
        return Ok(json!({
            "task": task_json(state, task),
            "started": false,
            "reason": "this task is already running; it will be asked when it reports",
        }));
    }

    let now = now_ms();
    let mut updated = task.clone();
    updated.finish_asked_at = None;
    updated.updated_at = now;
    state.db.update_task(&updated).map_err(err_str)?;

    let detail = task
        .hold_reason
        .as_deref()
        .unwrap_or("Uncommitted changes remain");
    let branch = task.branch.as_deref().unwrap_or("the task branch");
    let instruction = if project.vcs == "jj" {
        format!(
            "The landing could not proceed because changes on `{branch}` are undescribed or uncommitted:\n\n{detail}\n\nWorking-copy edits in jj auto-snapshot into `@`, but undescribed work cannot land. Review your changes, describe them (`jj describe -m \"<message>\"`), and point bookmark `{branch}` (`jj bookmark set {branch} -r @`). Do not `jj abandon` commits already on the landing target, force-push, or use a destructive reset. Ensure all intended changes are described on `{branch}`, then report the task complete again."
        )
    } else {
        format!(
            "The landing could not proceed because changes on `{branch}` are uncommitted:\n\n{detail}\n\nCommit all intended changes on `{branch}`, then report the task complete again."
        )
    };
    append_task_message(&state.db, &task.id, "human", &instruction, None, None, None, now)
        .map_err(err_str)?;
    let resumed = requeue_task(state, &updated, now)?;
    let out = broadcast_task(state, &resumed);
    Ok(json!({ "task": out, "started": true }))
}

fn resolve_trunk_cause_inner(
    state: &RpcState,
    task: &Task,
    cause: &str,
    preserved_hold_reason: Option<&str>,
    now: i64,
) -> Result<Value, String> {
    let detail = preserved_hold_reason.unwrap_or(cause);
    let instruction = if cause == "trunkBlocked" {
        if let Ok(Some(project)) = project_for_task(state, task) {
            let target = landing_target_for(task, &project);
            let vcs_inspect = if project.vcs == "jj" {
                format!(
                    "`jj -R \"{}\" status`, `jj -R \"{}\" diff`, and `jj -R \"{}\" log -n 4`",
                    project.root, project.root, project.root
                )
            } else {
                format!(
                    "`git -C \"{}\" status` and `git -C \"{}\" diff`",
                    project.root, project.root
                )
            };
            let switch_cmd = format!(
                "`git -C \"{}\" switch {target}` (never `--force`)",
                project.root
            );
            format!(
                "The landing could not proceed because the trunk checkout (`{}`) is not ready to receive `{target}`:\n\n{detail}\n\nInspect `{}` first ({vcs_inspect}) and resolve safe blockers:\n- Stale generated/build/cache artifacts: remove them.\n- Wrong branch or detached HEAD with no real uncommitted edits: switch back to `{target}` with {switch_cmd}.\n- Real or ambiguous uncommitted work by a person: NEVER discard (`reset --hard`, `checkout --`, `jj abandon`), overwrite, or commit someone else's edits without permission; stop and ask via `ask_human` / `await_human`.\n\nVerify `{}` is clean and on `{target}` before reporting complete again.",
                project.root, project.root, project.root
            )
        } else {
            format!(
                "Retry landing failed: {detail}\n\nResolve the trunk blocker and report the task complete again."
            )
        }
    } else {
        format!(
            "Retry landing failed: {detail}\n\nResolve the trunk blocker and report the task complete again."
        )
    };
    append_task_message(&state.db, &task.id, "human", &instruction, None, None, None, now)
        .map_err(err_str)?;
    let resumed = requeue_task(state, task, now)?;
    let out = broadcast_task(state, &resumed);
    Ok(json!({ "task": out, "started": true }))
}

fn dispatch_resolve_cause(
    state: &RpcState,
    task: &Task,
    cause: &str,
    preserved_hold_reason: Option<&str>,
    now: i64,
) -> Result<Value, String> {
    match cause {
        "conflicted" => resolve_conflict_inner(state, task),
        "checksFailed" => resolve_checks_inner(state, task),
        "uncommitted" => resolve_commit_inner(state, task),
        "trunkMoved" | "trunkBlocked" => {
            resolve_trunk_cause_inner(state, task, cause, preserved_hold_reason, now)
        }
        _ => Ok(json!({
            "task": task_json(state, task),
            "started": false,
            "reason": "this landing failure needs human review",
        })),
    }
}

/// Automatically attempt one resolve-and-retry cycle for a freshly held failed landing.
///
/// Mirrors `resolveRetryOnTask(taskId, true)` in `src/daemon/resolutions.ts`:
/// - Honors `Settings.autoResolveRetry` (default `true`).
/// - Capped at one automatic retry per task via `tasks.resolve_retry_asked_at`.
/// - Persists `resolve_retry_asked_at` before dispatching so a failed dispatch still spends the
///   one automatic chance.
pub(crate) fn try_auto_resolve_retry(
    state: &RpcState,
    task_id: &str,
    now: i64,
) -> Result<Option<&'static str>, String> {
    let Some(mut task) = state.db.get_task(task_id).map_err(err_str)? else {
        return Ok(None);
    };
    if matches!(task.status.as_str(), "running" | "assigned") {
        return Ok(None);
    }
    if !is_auto_resolve_retry_enabled(state) || task.resolve_retry_asked_at.is_some() {
        return Ok(None);
    }
    let preserved_hold_reason = task.hold_reason.clone();
    let Some(cause) = classify_resolve_retry_cause(preserved_hold_reason.as_deref()) else {
        return Ok(None);
    };
    let Some(project) = project_for_task(state, &task)? else {
        return Ok(None);
    };
    if !project_uses_git_branches(&project) {
        return Ok(None);
    }
    if cause == "conflicted" && task.branch.is_none() {
        return Ok(None);
    }

    // Persist before invoking the resolver so a failed dispatch still spends the one automatic retry.
    task.resolve_retry_asked_at = Some(now);
    task.updated_at = now;
    state.db.update_task(&task).map_err(err_str)?;

    append_task_message(
        &state.db,
        &task.id,
        "system",
        "Retrying once automatically",
        None,
        None,
        Some("Retrying with the failure details. A second failure will wait for your review."),
        now,
    )
    .map_err(err_str)?;

    let res = dispatch_resolve_cause(state, &task, cause, preserved_hold_reason.as_deref(), now)?;
    if res.get("started").and_then(Value::as_bool) == Some(true) {
        Ok(Some(cause))
    } else {
        Ok(None)
    }
}

fn rpc_task_resolve_conflict(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task(state, id)?;
    resolve_conflict_inner(state, &task)
}

fn rpc_task_resolve_checks(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task(state, id)?;
    resolve_checks_inner(state, &task)
}

fn rpc_task_resolve_commit(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task(state, id)?;
    resolve_commit_inner(state, &task)
}

pub(crate) fn rpc_task_resolve_retry(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut task = resolve_task(state, id)?;
    let preserved_hold_reason = task.hold_reason.clone();

    if params.is_some_and(|p| p.get("workerId").is_some()) {
        let _ = rpc_task_set_worker(state, params)?;
        task = state
            .db
            .get_task(&task.id)
            .map_err(err_str)?
            .unwrap_or(task);
        // Preserve holdReason as the classifier's evidence across worker reassignment.
        task.hold_reason = preserved_hold_reason.clone();
        task.updated_at = now_ms();
        state.db.update_task(&task).map_err(err_str)?;
    }

    let cause = classify_resolve_retry_cause(preserved_hold_reason.as_deref());
    let Some(cause) = cause else {
        return Ok(json!({
            "task": task_json(state, &task),
            "started": false,
            "reason": "this landing failure needs human review",
        }));
    };

    let now = now_ms();
    dispatch_resolve_cause(state, &task, cause, preserved_hold_reason.as_deref(), now)
}

// --------------------------------------------------------------------------- 28..30. debate / debateState / estimatePreview

fn rpc_task_debate(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let title = req_str(params, "title")?.trim().to_string();
    if title.is_empty() {
        return Err("task title cannot be empty".to_string());
    }
    let seats = params
        .and_then(|p| p.get("seats"))
        .and_then(Value::as_array)
        .ok_or_else(|| "missing array 'seats' param".to_string())?;
    let rounds = opt_i64(params, "rounds").unwrap_or(0);
    let exchange = opt_str(params, "exchange").unwrap_or("");

    if seats.len() < MIN_DEBATE_SEATS {
        return Ok(json!({
            "ok": false,
            "reason": format!(
                "a debate needs at least {MIN_DEBATE_SEATS} seats; got {}. One agent answering a question on its own is an ordinary task, and cheaper.",
                seats.len()
            ),
        }));
    }
    if seats.len() > MAX_DEBATE_SEATS {
        return Ok(json!({
            "ok": false,
            "reason": format!(
                "{} seats exceeds this task's fan-out cap of {MAX_DEBATE_SEATS}.",
                seats.len()
            ),
        }));
    }
    if !(MIN_DEBATE_ROUNDS..=MAX_DEBATE_ROUNDS).contains(&rounds) {
        return Ok(json!({
            "ok": false,
            "reason": format!("rounds must be a whole number from {MIN_DEBATE_ROUNDS} to {MAX_DEBATE_ROUNDS}; got {rounds}"),
        }));
    }
    if exchange != "full" && exchange != "digest" {
        return Ok(json!({
            "ok": false,
            "reason": format!("'{exchange}' is not an exchange rule; use 'full' or 'digest'"),
        }));
    }

    let mut validated_seats = Vec::with_capacity(seats.len());
    for (idx, seat) in seats.iter().enumerate() {
        let Some(wid) = seat
            .get("workerId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(json!({
                "ok": false,
                "reason": format!("seat {} names no account, so nothing could be dispatched to it", idx + 1),
            }));
        };
        let worker = state
            .db
            .get_worker(wid)
            .map_err(err_str)?
            .ok_or_else(|| format!("unknown worker '{wid}'"))?;
        if worker.retired_at.is_some() {
            return Err(format!("worker '{wid}' is retired"));
        }
        let mut seat_map = Map::new();
        seat_map.insert("workerId".to_string(), Value::String(wid.to_string()));
        if let Some(m) = seat.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            seat_map.insert("model".to_string(), Value::String(m.to_string()));
        }
        if let Some(e) = seat.get("effort").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            seat_map.insert("effort".to_string(), Value::String(e.to_string()));
        }
        let _ = validate_constraints_map(state, &seat_map)?;
        validated_seats.push((
            worker,
            seat.get("model").and_then(Value::as_str).map(ToOwned::to_owned),
            seat.get("effort").and_then(Value::as_str).map(ToOwned::to_owned),
            seat.get("lens").and_then(Value::as_str).map(ToOwned::to_owned),
        ));
    }

    let project_id = opt_str(params, "projectId").map(ToOwned::to_owned);
    let priority = opt_str(params, "priority").unwrap_or("P2").to_string();
    let finish_policy = match opt_str(params, "finishPolicy") {
        Some(fp) => normalize_finish_policy_choice(fp)?,
        None => "inherit".to_string(),
    };
    let constraints_json = match params.and_then(|p| p.get("constraints")).and_then(Value::as_object) {
        Some(map) => serde_json::to_string(&Value::Object(validate_constraints_map(state, map)?))
            .map_err(err_str)?,
        None => "{}".to_string(),
    };
    let mandate_json = serde_json::to_string(&json!({
        "allowed": ["read", "write", "commit", "push", "spawn_tasks", "land"],
        "projectIds": "creator",
        "maxLineageDepth": 3,
        "maxChildren": seats.len().max(5),
    }))
    .map_err(err_str)?;
    let debate_json = serde_json::to_string(&json!({
        "seats": seats,
        "rounds": rounds,
        "exchange": exchange,
        "round": 1,
        "verdict": Value::Null,
    }))
    .map_err(err_str)?;
    let now = now_ms();

    let mut parent = create_task(
        &state.db,
        TaskCreateInput {
            title: title.clone(),
            project_id: project_id.clone(),
            kind: "debate".to_string(),
            priority: priority.clone(),
            mandate_json,
            constraints_json,
            finish_policy,
            not_before: opt_i64(params, "notBefore"),
            ..Default::default()
        },
        now,
    )
    .map_err(err_str)?;
    parent.debate_json = Some(debate_json);
    state.db.update_task(&parent).map_err(err_str)?;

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
        .unwrap_or(&parent.title);
    let opening_mid =
        append_task_message(&state.db, &parent.id, "human", initial_text, None, None, None, now)
            .map_err(err_str)?;
    super::tasks::anchor_thread_message(state, &parent.id, opening_mid);
    if !attachment_ids.is_empty() {
        super::tasks::bind_attachments_to_message(state, &parent.id, opening_mid, &attachment_ids)?;
    }

    let landing_target = match project_id.as_deref() {
        Some(pid) => state
            .db
            .get_project(pid)
            .ok()
            .flatten()
            .map(|p| landing_target_for(&parent, &p)),
        None => None,
    };

    let total_seats = validated_seats.len();
    let mut created_seat_ids: Vec<String> = Vec::with_capacity(total_seats);
    let mut seat_seqs = Vec::with_capacity(total_seats);
    let mut seat_labels = Vec::with_capacity(total_seats);
    let seat_setup: Result<(), String> = (|| {
        for (idx, (worker, model, effort, lens)) in validated_seats.into_iter().enumerate() {
            let mut seat_constraints = json!({
                "workerId": worker.id,
                "adapterId": worker.adapter_id,
                "workerIds": [worker.id],
            });
            if let Some(obj) = seat_constraints.as_object_mut() {
                if let Some(m) = model {
                    obj.insert("model".to_string(), Value::String(m));
                }
                if let Some(e) = effort {
                    obj.insert("effort".to_string(), Value::String(e));
                }
            }
            let lens_clean = lens.filter(|s| !s.trim().is_empty());
            let mut seat_title = format!(
                "Debate seat {}/{}: {}",
                idx + 1,
                total_seats,
                title
            );
            if let Some(ref l) = lens_clean {
                seat_title.push_str(&format!(" [{l}]"));
            }

            let mut seat_task = create_task(
                &state.db,
                TaskCreateInput {
                    title: seat_title,
                    project_id: project_id.clone(),
                    parent_task_id: Some(parent.id.clone()),
                    kind: "work".to_string(),
                    priority: priority.clone(),
                    lineage_depth: parent.lineage_depth + 1,
                    mandate_json: r#"{"allowed":["read"]}"#.to_string(),
                    constraints_json: serde_json::to_string(&seat_constraints).map_err(err_str)?,
                    finish_policy: "report-only".to_string(),
                    landing_target: landing_target.clone(),
                    ..Default::default()
                },
                now,
            )
            .map_err(err_str)?;
            created_seat_ids.push(seat_task.id.clone());
            seat_task.session_sharing = "off".to_string();
            seat_task.non_gradable = true;
            seat_task.assignee_hint = Some(worker.id.clone());
            state.db.update_task(&seat_task).map_err(err_str)?;

            let opening_seat_prompt = crate::runtime::debate::seat_prompt_for(
                initial_text,
                lens_clean.as_deref(),
                idx,
                total_seats,
            );
            let seat_mid = append_task_message(
                &state.db,
                &seat_task.id,
                "human",
                &opening_seat_prompt,
                None,
                None,
                None,
                now,
            )
            .map_err(err_str)?;
            super::tasks::anchor_thread_message(state, &seat_task.id, seat_mid);

            admit(&state.db, &seat_task.id, now).map_err(err_str)?;
            attach_dependency(
                &state.db,
                &parent.id,
                &seat_task.id,
                DependencyRequirement::Settled,
                now,
            )
            .map_err(err_str)?;

            seat_seqs.push(seat_task.seq);
            seat_labels.push(format!("t{}", seat_task.seq));
            let fresh_seat = state
                .db
                .get_task(&seat_task.id)
                .map_err(err_str)?
                .unwrap_or(seat_task);
            broadcast_task(state, &fresh_seat);
        }
        Ok(())
    })();
    if let Err(err) = seat_setup {
        for sid in created_seat_ids {
            let _ = set_status(
                &state.db,
                &sid,
                TaskStatus::Cancelled,
                StatusExtra {
                    hold_reason: Some(Some(
                        "the debate it belonged to could not be opened".to_string(),
                    )),
                    ..Default::default()
                },
                now,
            );
        }
        return Ok(json!({ "ok": false, "reason": err }));
    }

    append_task_message(
        &state.db,
        &parent.id,
        "system",
        &format!("Round 1 — {} seats, answering blind", seat_seqs.len()),
        None,
        None,
        Some(&format!(
            "{}. Each reads the repository and answers independently; none of them can see another's answer. This task waits for all of them to settle, then arbitrates.",
            seat_labels.join(", ")
        )),
        now,
    )
    .map_err(err_str)?;

    let fresh_parent = state
        .db
        .get_task(&parent.id)
        .map_err(err_str)?
        .unwrap_or(parent);
    let out = broadcast_task(state, &fresh_parent);
    state.nudge_scheduler();
    Ok(json!({
        "ok": true,
        "task": out,
        "seatSeqs": seat_seqs,
    }))
}

fn rpc_task_debate_state(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let task = resolve_task(state, id)?;
    let Some(debate_raw) = task.debate_json.as_deref() else {
        return Ok(Value::Null);
    };
    let debate: Value = serde_json::from_str(debate_raw).map_err(err_str)?;
    let workspace_root: Option<std::path::PathBuf> = task
        .project_id
        .as_deref()
        .and_then(|pid| state.db.get_project(pid).ok().flatten())
        .map(|p| std::path::PathBuf::from(p.root));
    let seat_rows = crate::runtime::debate::debate_seat_tasks(state, &task.id, &debate);
    let mut seats_out = Vec::with_capacity(seat_rows.len());
    for (sid, _, _) in &seat_rows {
        let Some(seat) = state.db.get_task(sid).map_err(err_str)? else {
            continue;
        };
        let cmap = parse_constraints_map(&seat);
        let worker_id = cmap
            .get("workerId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| seat.assignee.clone());
        let adapter_id = worker_id
            .as_deref()
            .and_then(|wid| state.db.get_worker(wid).ok().flatten())
            .map(|w| w.adapter_id)
            .or_else(|| cmap.get("adapterId").and_then(Value::as_str).map(ToOwned::to_owned));
        let model = cmap.get("model").and_then(Value::as_str).map(ToOwned::to_owned);

        let rounds: Vec<Value> = crate::runtime::debate::seat_positions_by_round(state, &seat.id)
            .into_iter()
            .enumerate()
            .map(|(i, text)| {
                let confidence = crate::runtime::debate::stated_confidence(&text);
                let citations =
                    crate::runtime::debate::citation_report(&text, workspace_root.as_deref());
                json!({
                    "round": i + 1,
                    "text": text,
                    "confidence": confidence,
                    "citations": citations,
                })
            })
            .collect();

        seats_out.push(json!({
            "taskId": seat.id,
            "seq": seat.seq,
            "status": seat.status,
            "workerId": worker_id,
            "adapterId": adapter_id,
            "model": model,
            "rounds": rounds,
        }));
    }

    let org_msgs: Vec<Value> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select text from task_messages where task_id = ? and role = 'agent' order by ts asc, id asc",
            )?;
            let mut rows = stmt.query((&task.id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(i, text)| json!({ "round": i + 1, "text": text }))
        .collect();

    Ok(json!({
        "debate": debate,
        "seats": seats_out,
        "organizer": org_msgs,
    }))
}

pub(crate) fn price_tokens_usd(
    state: &RpcState,
    worker_id: Option<&str>,
    model_id: Option<&str>,
    tokens: i64,
) -> Option<f64> {
    let wid = worker_id?;
    let worker = state.db.get_worker(wid).ok().flatten()?;
    let ad = state.adapters.get(&worker.adapter_id).ok()?;
    let cm = state.cost_models.get(&ad.info().policy.cost_model_id)?;
    let chosen_model = model_id
        .or(worker.default_model.as_deref())
        .or_else(|| cm.offered_model_ids().into_iter().next())?;
    let input_tokens = ((tokens as f64) * 0.75) as u64;
    let output_tokens = (tokens as u64).saturating_sub(input_tokens);
    match cm.list_price_usd(
        chosen_model,
        RunUsage {
            input_tokens,
            output_tokens,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        },
    ) {
        PriceVerdict::Priced { value, .. } => Some(value),
        PriceVerdict::Unpriced { .. } => None,
    }
}

fn rpc_task_estimate_preview(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let title = req_str(params, "title")?;
    let kind = opt_str(params, "kind").unwrap_or("work");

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

    let (base_tokens, confidence, basis) = if hist_tokens.len() >= 3 {
        let mut sorted = hist_tokens;
        sorted.sort_unstable();
        let med = sorted[sorted.len() / 2];
        (
            med,
            "medium",
            format!("median of {} completed fleet run(s)", sorted.len()),
        )
    } else {
        let base = if kind == "plan" { 12_000 } else { 25_000 };
        let title_bonus = (title.len() as i64).min(200) * 10;
        (
            base + title_bonus,
            "low",
            format!(
                "default {kind} heuristic (only {} completed metered run(s) recorded)",
                hist_tokens.len()
            ),
        )
    };

    let seats = params.and_then(|p| p.get("seats")).and_then(Value::as_array);
    let rounds = opt_i64(params, "rounds").unwrap_or(1).clamp(1, MAX_DEBATE_ROUNDS);

    let (seat_count, total_tokens, total_usd, per_seat_usd, adapter_spread, usd_confidence) =
        if let Some(seat_arr) = seats.filter(|a| !a.is_empty()) {
            let mut adapters = HashSet::new();
            let mut sum_seat_usd = 0.0;
            let mut all_priced = true;
            for seat in seat_arr {
                let wid = seat.get("workerId").and_then(Value::as_str);
                let model = seat.get("model").and_then(Value::as_str);
                if let Some(w) = wid.and_then(|id| state.db.get_worker(id).ok().flatten()) {
                    adapters.insert(w.adapter_id);
                }
                match price_tokens_usd(state, wid, model, base_tokens) {
                    Some(u) => sum_seat_usd += u * (rounds as f64),
                    None => all_priced = false,
                }
            }
            let org_wid = opt_str(params, "organizerWorkerId");
            let org_model = opt_str(params, "organizerModel");
            let org_turns = rounds;
            let org_tokens = base_tokens * org_turns;
            let total = base_tokens * (seat_arr.len() as i64) * rounds + org_tokens;
            let org_usd = price_tokens_usd(state, org_wid, org_model, org_tokens);
            let total_usd_opt = if all_priced && org_usd.is_some() {
                Some(sum_seat_usd + org_usd.unwrap_or(0.0))
            } else if all_priced && org_wid.is_none() {
                Some(sum_seat_usd)
            } else {
                None
            };
            let per_seat_usd_opt = if all_priced {
                Some(sum_seat_usd / ((seat_arr.len() as f64) * (rounds as f64)))
            } else {
                None
            };
            let usd_conf = if total_usd_opt.is_some() { "low" } else { "none" };
            (
                seat_arr.len(),
                total,
                total_usd_opt,
                per_seat_usd_opt,
                adapters.len(),
                usd_conf,
            )
        } else {
            let org_wid = opt_str(params, "organizerWorkerId");
            let org_model = opt_str(params, "organizerModel");
            let usd = price_tokens_usd(state, org_wid, org_model, base_tokens);
            let usd_conf = if usd.is_some() { "low" } else { "none" };
            (1, base_tokens, usd, usd, usize::from(org_wid.is_some()), usd_conf)
        };

    let multiple = if base_tokens > 0 {
        Some((total_tokens as f64) / (base_tokens as f64))
    } else {
        None
    };

    let pool_cap: Option<usize> = opt_str(params, "projectId")
        .and_then(|pid| state.db.get_project(pid).ok().flatten())
        .map(|proj| {
            let cfg: Value = serde_json::from_str(&proj.config_json).unwrap_or_else(|_| json!({}));
            if cfg
                .get("workspaces")
                .and_then(|w| w.get("mode"))
                .and_then(Value::as_str)
                == Some("trunk")
            {
                1
            } else {
                cfg.get("workspaces")
                    .and_then(|w| w.get("poolSize"))
                    .and_then(Value::as_i64)
                    .or_else(|| cfg.get("poolSize").and_then(Value::as_i64))
                    .unwrap_or(3)
                    .max(1) as usize
            }
        });
    let parallel_seats = if let Some(seat_arr) = seats.filter(|a| !a.is_empty()) {
        let mut worker_caps: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        let mut unassigned = 0usize;
        for seat in seat_arr {
            if let Some(wid) = seat.get("workerId").and_then(Value::as_str) {
                let cap = state
                    .db
                    .get_worker(wid)
                    .ok()
                    .flatten()
                    .map(|w| w.max_concurrent.max(1) as usize)
                    .unwrap_or(1);
                worker_caps.insert(wid.to_string(), cap);
            } else {
                unassigned += 1;
            }
        }
        let fleet_parallel = worker_caps.values().copied().sum::<usize>() + unassigned;
        let capped = match pool_cap {
            Some(p) => fleet_parallel.min(p),
            None => fleet_parallel,
        };
        capped.min(seat_count)
    } else {
        seat_count
    };

    Ok(json!({
        "perSeatTokens": base_tokens,
        "perSeatUsd": per_seat_usd,
        "totalTokens": total_tokens,
        "totalUsd": total_usd,
        "multiple": multiple,
        "usdConfidence": usd_confidence,
        "confidence": confidence,
        "basis": format!("{basis} ({seat_count} seat(s) × {rounds} round(s))"),
        "assumed": true,
        "adapterSpread": adapter_spread,
        "parallelSeats": parallel_seats,
        "seatCount": seat_count,
        "serializationNote": Value::Null,
    }))
}

#[cfg(test)]
mod tests {
    use super::classify_resolve_retry_cause;

    #[test]
    fn classify_resolve_retry_cause_treats_timeouts_as_checks_failed() {
        assert_eq!(
            classify_resolve_retry_cause(Some("command timed out after 300000ms: npm test")),
            Some("checksFailed")
        );
    }

    #[test]
    fn classify_resolve_retry_cause_prefers_check_failure_header_over_conflict_in_output_tail() {
        assert_eq!(
            classify_resolve_retry_cause(Some(
                "check failed (exit 1): npm test\nFAIL rebase_conflict_test"
            )),
            Some("checksFailed")
        );
        assert_eq!(
            classify_resolve_retry_cause(Some(
                "command timed out after 60000ms: npm test\nwaiting on conflict test"
            )),
            Some("checksFailed")
        );
    }

    #[test]
    fn classify_resolve_retry_cause_classifies_all_known_reasons() {
        assert_eq!(
            classify_resolve_retry_cause(Some(
                "rebase conflict landing 'warmstart/t1' onto 'main': error: could not apply abc"
            )),
            Some("conflicted")
        );
        assert_eq!(
            classify_resolve_retry_cause(Some(
                "trunk checkout has uncommitted changes; clean 'main' before landing"
            )),
            Some("trunkBlocked")
        );
        assert_eq!(
            classify_resolve_retry_cause(Some(
                "the workspace holding 'warmstart/t1' has uncommitted changes"
            )),
            Some("uncommitted")
        );
        assert_eq!(
            classify_resolve_retry_cause(Some(
                "empty_commit_guard: branch 'warmstart/t1' has no commits ahead of 'main'"
            )),
            None
        );
    }
}
