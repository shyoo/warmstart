//! Remote mobile RPC allowlist, per-project scoping, result filtering, event classification,
//! and event-socket bearer token extraction.
//!
//! Ported from `src/daemon/remote/policy.ts`.
//!
//! **Fail closed:** unknown RPC methods return `None` from [`remote_method_access`] and unknown
//! event types return [`RemoteEventClass::Never`].

use serde::{Deserialize, Serialize};
use serde_json::Value;
use warmstart_db::Db;

use crate::config::remote_projects;
use crate::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteAccess {
    Read,
    Write,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteScope {
    Fleet,
    Project { param: &'static str, required: bool },
    Task { param: &'static str },
    Question { param: &'static str },
    Approval { param: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteEventClass {
    Fleet,
    Task,
    Never,
}

/// Exhaustive method policy matching `REMOTE_METHODS` in `src/daemon/remote/policy.ts`
/// plus `daemon.stop`.
pub const ALL_KNOWN_METHODS: &[(&str, RemoteAccess)] = &[
    ("health", RemoteAccess::Read),
    ("adapter.list", RemoteAccess::Deny),
    ("adapter.detect", RemoteAccess::Deny),
    ("tool.detect", RemoteAccess::Read),
    ("fleet.list", RemoteAccess::Read),
    ("worker.create", RemoteAccess::Deny),
    ("worker.update", RemoteAccess::Deny),
    ("worker.setCreditsIntent", RemoteAccess::Deny),
    ("worker.reorder", RemoteAccess::Deny),
    ("worker.retire", RemoteAccess::Deny),
    ("worker.probe", RemoteAccess::Deny),
    ("worker.warmUsage", RemoteAccess::Deny),
    ("quota.resetSummary", RemoteAccess::Deny),
    ("costmodel.list", RemoteAccess::Deny),
    ("model.options", RemoteAccess::Read),
    ("daemon.shutdown", RemoteAccess::Deny),
    ("daemon.stop", RemoteAccess::Deny),
    ("doctor.run", RemoteAccess::Deny),
    ("diagnostics.performance", RemoteAccess::Deny),
    ("session.list", RemoteAccess::Deny),
    ("session.spawn", RemoteAccess::Deny),
    ("session.write", RemoteAccess::Deny),
    ("session.resize", RemoteAccess::Deny),
    ("session.close", RemoteAccess::Deny),
    ("session.backscroll", RemoteAccess::Deny),
    ("session.streamlog", RemoteAccess::Deny),
    ("session.attach", RemoteAccess::Deny),
    ("project.list", RemoteAccess::Read),
    ("project.activity", RemoteAccess::Read),
    ("project.add", RemoteAccess::Deny),
    ("project.relocate", RemoteAccess::Deny),
    ("project.inspect", RemoteAccess::Deny),
    ("project.workspaceRoot", RemoteAccess::Deny),
    ("project.docTemplates", RemoteAccess::Deny),
    ("project.create", RemoteAccess::Deny),
    ("project.cloneReadiness", RemoteAccess::Deny),
    ("project.clone", RemoteAccess::Deny),
    ("project.makeForkHome", RemoteAccess::Deny),
    ("project.syncUpstream", RemoteAccess::Deny),
    ("project.reload", RemoteAccess::Deny),
    ("project.migrateVcs", RemoteAccess::Deny),
    ("project.reorder", RemoteAccess::Deny),
    ("project.archive", RemoteAccess::Deny),
    ("project.unarchive", RemoteAccess::Deny),
    ("project.rename", RemoteAccess::Deny),
    ("project.delete", RemoteAccess::Deny),
    ("project.listArchived", RemoteAccess::Deny),
    ("project.writeConfig", RemoteAccess::Deny),
    ("project.flow", RemoteAccess::Deny),
    ("project.poolSizes", RemoteAccess::Deny),
    ("project.poolStorage", RemoteAccess::Deny),
    ("task.list", RemoteAccess::Read),
    ("task.page", RemoteAccess::Deny),
    ("task.get", RemoteAccess::Read),
    ("review.eligibility", RemoteAccess::Deny),
    ("review.request", RemoteAccess::Deny),
    ("review.cancel", RemoteAccess::Deny),
    ("review.delete", RemoteAccess::Deny),
    ("review.manual.create", RemoteAccess::Deny),
    ("review.manual.update", RemoteAccess::Deny),
    ("review.manual.delete", RemoteAccess::Deny),
    ("task.create", RemoteAccess::Write),
    ("attachment.create", RemoteAccess::Deny),
    ("attachment.folder", RemoteAccess::Deny),
    ("attachment.read", RemoteAccess::Deny),
    ("task.update", RemoteAccess::Write),
    ("task.message", RemoteAccess::Write),
    ("task.cancel", RemoteAccess::Write),
    ("task.resume", RemoteAccess::Write),
    ("task.pendingWork", RemoteAccess::Read),
    ("task.diffSummary", RemoteAccess::Deny),
    ("task.diffFile", RemoteAccess::Deny),
    ("task.commitDiff", RemoteAccess::Deny),
    ("task.commitFile", RemoteAccess::Deny),
    ("task.fileContent", RemoteAccess::Deny),
    ("task.commitConversation", RemoteAccess::Write),
    ("task.landConversation", RemoteAccess::Deny),
    ("task.overrideQuota", RemoteAccess::Write),
    ("task.resolve", RemoteAccess::Write),
    ("task.deleteCheck", RemoteAccess::Read),
    ("task.delete", RemoteAccess::Deny),
    ("task.restore", RemoteAccess::Deny),
    ("task.startNow", RemoteAccess::Write),
    ("task.addDependency", RemoteAccess::Deny),
    ("task.removeDependency", RemoteAccess::Deny),
    ("project.proposeChecks", RemoteAccess::Deny),
    ("project.setChecks", RemoteAccess::Deny),
    ("project.setPostLanding", RemoteAccess::Deny),
    ("project.setPolicy", RemoteAccess::Deny),
    ("project.pruneWorktrees", RemoteAccess::Deny),
    ("scratchpad.get", RemoteAccess::Deny),
    ("scratchpad.save", RemoteAccess::Deny),
    ("scratchpad.setPath", RemoteAccess::Deny),
    ("approval.list", RemoteAccess::Read),
    ("approval.request", RemoteAccess::Deny),
    ("approval.answer", RemoteAccess::Write),
    ("approval.rules", RemoteAccess::Deny),
    ("question.ask", RemoteAccess::Deny),
    ("question.list", RemoteAccess::Read),
    ("question.forTask", RemoteAccess::Read),
    ("question.answer", RemoteAccess::Write),
    ("approval.addRule", RemoteAccess::Deny),
    ("approval.removeRule", RemoteAccess::Deny),
    ("resource.list", RemoteAccess::Read),
    ("cost.report", RemoteAccess::Read),
    ("routing.decisions", RemoteAccess::Deny),
    ("routing.velocity", RemoteAccess::Deny),
    ("routing.models", RemoteAccess::Deny),
    ("quality.report", RemoteAccess::Deny),
    ("statistics.report", RemoteAccess::Deny),
    ("quality.ungraded", RemoteAccess::Deny),
    ("quality.queue", RemoteAccess::Deny),
    ("quality.coverage", RemoteAccess::Deny),
    ("quality.batch.start", RemoteAccess::Deny),
    ("quality.batch", RemoteAccess::Deny),
    ("quality.batch.cancel", RemoteAccess::Deny),
    ("task.setFinishPolicy", RemoteAccess::Write),
    ("task.setModel", RemoteAccess::Write),
    ("task.setWorker", RemoteAccess::Write),
    ("task.setPriority", RemoteAccess::Write),
    ("task.setSessionSharing", RemoteAccess::Deny),
    ("task.setAutoCompact", RemoteAccess::Deny),
    ("task.setEpochPolicy", RemoteAccess::Write),
    ("task.rolloutEpoch", RemoteAccess::Write),
    ("task.setStatsExcluded", RemoteAccess::Deny),
    ("task.setCompletionMode", RemoteAccess::Write),
    ("task.setWorkspaceMode", RemoteAccess::Deny),
    ("task.setObjective", RemoteAccess::Write),
    ("task.land", RemoteAccess::Write),
    ("task.upstreamPreview", RemoteAccess::Deny),
    ("task.proposeUpstream", RemoteAccess::Deny),
    ("task.resolveConflict", RemoteAccess::Write),
    ("task.resolveRetry", RemoteAccess::Write),
    ("task.resolveChecks", RemoteAccess::Write),
    ("task.resolveCommit", RemoteAccess::Write),
    ("conversation.list", RemoteAccess::Read),
    ("looseend.list", RemoteAccess::Deny),
    ("looseend.dismiss", RemoteAccess::Deny),
    ("looseend.reclaim", RemoteAccess::Deny),
    ("looseend.delegateAll", RemoteAccess::Deny),
    ("looseend.retire", RemoteAccess::Deny),
    ("looseend.delete", RemoteAccess::Deny),
    ("looseend.cleanup", RemoteAccess::Deny),
    ("looseend.checkMerged", RemoteAccess::Deny),
    ("delivery.pending", RemoteAccess::Deny),
    ("log.tail", RemoteAccess::Deny),
    ("log.files", RemoteAccess::Deny),
    ("settings.get", RemoteAccess::Deny),
    ("settings.set", RemoteAccess::Deny),
    ("scheduler.tick", RemoteAccess::Deny),
    ("controller.report", RemoteAccess::Deny),
    ("controller.drain", RemoteAccess::Deny),
    ("task.plan", RemoteAccess::Deny),
    ("task.debate", RemoteAccess::Deny),
    ("task.debateState", RemoteAccess::Read),
    ("task.estimate", RemoteAccess::Read),
    ("task.estimatePreview", RemoteAccess::Read),
    ("chat.history", RemoteAccess::Deny),
    ("chat.send", RemoteAccess::Deny),
    ("chat.clear", RemoteAccess::Deny),
    ("agent.taskRead", RemoteAccess::Deny),
    ("agent.taskList", RemoteAccess::Deny),
    ("agent.taskResume", RemoteAccess::Deny),
    ("agent.taskModify", RemoteAccess::Deny),
    ("agent.projectSettings", RemoteAccess::Deny),
    ("agent.projectList", RemoteAccess::Deny),
    ("agent.delegationStatus", RemoteAccess::Deny),
    ("agent.subtaskBrief", RemoteAccess::Deny),
    ("agent.subtaskBriefAlarm", RemoteAccess::Deny),
    ("agent.complete", RemoteAccess::Deny),
    ("agent.createTask", RemoteAccess::Deny),
    ("agent.handoff", RemoteAccess::Deny),
    ("agent.awaitHuman", RemoteAccess::Deny),
    ("agent.turnComplete", RemoteAccess::Deny),
    ("agent.waitWorkers", RemoteAccess::Deny),
    ("agent.requestDirectory", RemoteAccess::Deny),
    ("agent.addDirectory", RemoteAccess::Deny),
    ("agent.projectAdd", RemoteAccess::Deny),
    ("agent.projectUpdateSettings", RemoteAccess::Deny),
    ("agent.split", RemoteAccess::Deny),
    ("agent.depend", RemoteAccess::Deny),
    ("agent.debateRound", RemoteAccess::Deny),
    ("agent.land", RemoteAccess::Deny),
    ("remote.status", RemoteAccess::Deny),
    ("remote.recheck", RemoteAccess::Deny),
    ("remote.setEnabled", RemoteAccess::Deny),
    ("remote.setDesktopsEnabled", RemoteAccess::Deny),
    ("remote.setBind", RemoteAccess::Deny),
    ("remote.setProject", RemoteAccess::Deny),
    ("remote.pairingCode", RemoteAccess::Deny),
    ("remote.revokeDevice", RemoteAccess::Deny),
    ("remote.pushKey", RemoteAccess::Read),
    ("remote.subscribe", RemoteAccess::Write),
    ("remote.unsubscribe", RemoteAccess::Write),
];

/// Lookup the mobile remote access level for `method`. Returns `None` for unknown methods (fail closed).
pub fn remote_method_access(method: &str) -> Option<RemoteAccess> {
    ALL_KNOWN_METHODS
        .iter()
        .find(|(name, _)| *name == method)
        .map(|(_, access)| *access)
}

/// Returns `true` only when `method` is explicitly allowed (`Read` or `Write`).
pub fn is_remote_allowed(method: &str) -> bool {
    matches!(
        remote_method_access(method),
        Some(RemoteAccess::Read | RemoteAccess::Write)
    )
}

/// Return the project scoping rule for every allowed mobile method.
/// Exhaustiveness is enforced by a unit test covering every non-`Deny` entry in [`ALL_KNOWN_METHODS`].
pub fn remote_scope_of(method: &str) -> Option<RemoteScope> {
    let scope = match method {
        "health"
        | "tool.detect"
        | "fleet.list"
        | "model.options"
        | "resource.list"
        | "cost.report"
        | "project.list"
        | "remote.pushKey"
        | "remote.subscribe"
        | "remote.unsubscribe"
        | "task.estimatePreview"
        | "approval.list"
        | "question.list" => RemoteScope::Fleet,
        "project.activity" => RemoteScope::Project {
            param: "projectId",
            required: true,
        },
        "task.list" => RemoteScope::Project {
            param: "projectId",
            required: false,
        },
        "conversation.list" => RemoteScope::Project {
            param: "projectId",
            required: true,
        },
        "task.create" => RemoteScope::Project {
            param: "projectId",
            required: true,
        },
        "question.forTask" => RemoteScope::Task { param: "taskId" },
        "question.answer" => RemoteScope::Question { param: "id" },
        "approval.answer" => RemoteScope::Approval { param: "id" },
        "task.get"
        | "task.pendingWork"
        | "task.deleteCheck"
        | "task.estimate"
        | "task.debateState"
        | "task.update"
        | "task.message"
        | "task.cancel"
        | "task.resume"
        | "task.overrideQuota"
        | "task.resolve"
        | "task.startNow"
        | "task.setFinishPolicy"
        | "task.setModel"
        | "task.setWorker"
        | "task.setPriority"
        | "task.setCompletionMode"
        | "task.setObjective"
        | "task.land"
        | "task.resolveConflict"
        | "task.resolveRetry"
        | "task.resolveChecks"
        | "task.resolveCommit"
        | "task.setEpochPolicy"
        | "task.rolloutEpoch"
        | "task.commitConversation" => RemoteScope::Task { param: "id" },
        _ => return None,
    };
    Some(scope)
}

/// The JSON field carrying the row's project/task identifier for filtered fleet-wide lists.
pub fn remote_filtered_field(method: &str) -> Option<&'static str> {
    match method {
        "project.list" => Some("id"),
        "approval.list" => Some("taskId"),
        "question.list" => Some("taskId"),
        _ => None,
    }
}

/// Classify a daemon event type for phone broadcast/push visibility.
/// Unknown event types fail closed as [`RemoteEventClass::Never`].
pub fn remote_event_class(event_type: &str) -> RemoteEventClass {
    match event_type {
        "worker.changed" | "resource.changed" | "quota.changed" | "session.changed" => {
            RemoteEventClass::Fleet
        }
        "task.changed"
        | "run.changed"
        | "approval.opened"
        | "approval.answered"
        | "question.opened"
        | "question.answered"
        | "question.parked"
        | "turn"
        | "consult.changed"
        | "epoch.changed"
        | "task.activity" => RemoteEventClass::Task,
        _ => RemoteEventClass::Never,
    }
}

/// Extract the task ID carried by a serialized daemon event JSON payload.
pub fn remote_event_task_id(event: &Value) -> Option<&str> {
    let event_type = event.get("type")?.as_str()?;
    match event_type {
        "task.changed" => event.get("task")?.get("id")?.as_str(),
        "run.changed" => event.get("run")?.get("taskId")?.as_str(),
        "approval.opened" | "approval.answered" => event.get("approval")?.get("taskId")?.as_str(),
        "question.opened" | "question.answered" | "question.parked" => {
            event.get("question")?.get("taskId")?.as_str()
        }
        "task.activity" | "epoch.changed" => event.get("taskId")?.as_str(),
        "consult.changed" => event.get("consult")?.get("subjectId")?.as_str(),
        _ => None,
    }
}

/// Extract the bearer token for `/remote/events` from `Authorization: Bearer ...` first,
/// falling back to `?token=` in the URL query string.
pub fn event_socket_token(authorization: Option<&str>, url: Option<&str>) -> Option<String> {
    if let Some(auth) = authorization {
        if let Some(token) = auth.strip_prefix("Bearer ") {
            return Some(token.to_string());
        }
    }
    let raw_url = url?;
    let query = raw_url.split_once('?')?.1;
    let query = query.split('#').next().unwrap_or(query);
    for pair in query.split('&') {
        if let Some((key, value)) = pair.split_once('=') {
            if key == "token" {
                let decoded = percent_decode(value)?;
                if !decoded.is_empty() {
                    return Some(decoded);
                }
                return None;
            }
        }
    }
    None
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hi = hex_val(bytes[i + 1])?;
                let lo = hex_val(bytes[i + 2])?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b'%' => return None,
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Returns `true` when `task_id` belongs to a project currently enabled for remote access.
pub fn project_enabled_for_task(db: &Db, task_id: &str) -> Result<bool> {
    let Some(task) = db.get_task(task_id)? else {
        return Ok(false);
    };
    let Some(project_id) = task.project_id else {
        return Ok(false);
    };
    Ok(remote_projects(db)?.contains(&project_id))
}

fn task_id_for_question(db: &Db, question_id: &str) -> Result<Option<String>> {
    let task_id = db.read(|conn| {
        let mut stmt = conn.prepare("select task_id from questions where id = ?")?;
        let mut rows = stmt.query((question_id,))?;
        if let Some(row) = rows.next()? {
            Ok(row.get::<_, Option<String>>(0)?)
        } else {
            Ok(None)
        }
    })?;
    Ok(task_id)
}

fn task_id_for_approval(db: &Db, approval_id: &str) -> Result<Option<String>> {
    let task_id = db.read(|conn| {
        let mut stmt = conn.prepare("select task_id from approvals where id = ?")?;
        let mut rows = stmt.query((approval_id,))?;
        if let Some(row) = rows.next()? {
            Ok(row.get::<_, Option<String>>(0)?)
        } else {
            Ok(None)
        }
    })?;
    Ok(task_id)
}

/// Check whether a mobile RPC call targets a project/task/question/approval exposed to phones.
/// Fails closed (`Ok(false)`) for unknown methods or missing/unscoped records.
pub fn in_scope(db: &Db, method: &str, params: Option<&Value>) -> Result<bool> {
    let Some(scope) = remote_scope_of(method) else {
        return Ok(false);
    };
    let named = match scope {
        RemoteScope::Fleet => return Ok(true),
        RemoteScope::Project { param, .. }
        | RemoteScope::Task { param }
        | RemoteScope::Question { param }
        | RemoteScope::Approval { param } => params
            .and_then(Value::as_object)
            .and_then(|obj| obj.get(param))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty()),
    };

    match scope {
        RemoteScope::Fleet => Ok(true),
        RemoteScope::Project { required, .. } => match named {
            None => Ok(!required),
            Some(project_id) => Ok(remote_projects(db)?.contains(project_id)),
        },
        RemoteScope::Task { .. } => match named {
            None => Ok(false),
            Some(task_id) => project_enabled_for_task(db, task_id),
        },
        RemoteScope::Question { .. } => match named {
            None => Ok(false),
            Some(qid) => match task_id_for_question(db, qid)? {
                Some(task_id) => project_enabled_for_task(db, &task_id),
                None => Ok(false),
            },
        },
        RemoteScope::Approval { .. } => match named {
            None => Ok(false),
            Some(aid) => match task_id_for_approval(db, aid)? {
                Some(task_id) => project_enabled_for_task(db, &task_id),
                None => Ok(false),
            },
        },
    }
}

/// Filter fleet-wide list results down to records belonging to remotely enabled projects.
pub fn within_remote_projects(db: &Db, method: &str, result: Value) -> Result<Value> {
    if method == "project.list" {
        let enabled = remote_projects(db)?;
        let Some(items) = result.as_array() else {
            return Ok(result);
        };
        let filtered: Vec<Value> = items
            .iter()
            .filter(|item| {
                item.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| enabled.contains(id))
            })
            .cloned()
            .collect();
        return Ok(Value::Array(filtered));
    }
    if method == "task.list" {
        let enabled = remote_projects(db)?;
        let Some(items) = result.as_array() else {
            return Ok(result);
        };
        let filtered: Vec<Value> = items
            .iter()
            .filter(|item| {
                item.get("projectId")
                    .and_then(Value::as_str)
                    .is_some_and(|pid| enabled.contains(pid))
            })
            .cloned()
            .collect();
        return Ok(Value::Array(filtered));
    }
    let Some(key) = remote_filtered_field(method) else {
        return Ok(result);
    };
    let Some(items) = result.as_array() else {
        return Ok(result);
    };
    let mut filtered = Vec::new();
    for item in items {
        if let Some(task_id) = item.get(key).and_then(Value::as_str) {
            if project_enabled_for_task(db, task_id)? {
                filtered.push(item.clone());
            }
        }
    }
    Ok(Value::Array(filtered))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_table_matches_allowlist_exhaustively() {
        for &(method, access) in ALL_KNOWN_METHODS {
            let scope = remote_scope_of(method);
            match access {
                RemoteAccess::Read | RemoteAccess::Write => {
                    assert!(
                        scope.is_some(),
                        "allowed method '{method}' must declare a RemoteScope"
                    );
                }
                RemoteAccess::Deny => {
                    assert!(
                        scope.is_none(),
                        "denied method '{method}' must not declare a RemoteScope"
                    );
                }
            }
        }
    }
}
