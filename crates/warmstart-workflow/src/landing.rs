//! Landing coordinator and loose-end tracking.
//!
//! Ported from `src/daemon/landing.ts` and `src/daemon/finish.ts`.
//!
//! **Invariants (`AGENTS.md`):**
//! - Landing is measured against `origin/<target>` via `warmstart_vcs::landed_ref`.
//! - A landing that landed nothing (`commits_only_on == 0` or `base == head`) must not say it landed.
//! - A busy trunk is a `landing_queued` hold, never a failure.
//! - Nothing is pushed to or opened on a repository you do not maintain without explicit approval
//!   (`warmstart_vcs::origin_refusal`).
//! - Loose ends are derived facts; only dismissals are stored in `loose_end_dismissals`.

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use warmstart_db::Db;
use warmstart_protocol::TaskStatus;
use warmstart_vcs::{
    commits_only_on, landed_ref, origin_refusal, OriginAction, OriginApproval, RepoTrust,
    VcsBackend,
};

use crate::lifecycle::{append_task_message, set_status, StatusExtra};
use crate::{parse_status, Result, WorkflowError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LandingStrategy {
    LeaveBranch,
    MergeLocal,
    MergeBranch,
    CommitAndPush,
    PullRequest,
    CommitAndVerify,
}

impl LandingStrategy {
    pub fn requires_trunk_lease(self) -> bool {
        matches!(self, Self::MergeLocal | Self::CommitAndPush)
    }

    pub fn origin_action(self) -> Option<OriginAction> {
        match self {
            Self::CommitAndPush => Some(OriginAction::Push),
            Self::PullRequest => Some(OriginAction::PullRequest),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct LandingRequest<'a> {
    pub task_id: &'a str,
    pub project_id: &'a str,
    pub workspace_path: &'a Path,
    pub branch: &'a str,
    pub target: &'a str,
    pub strategy: LandingStrategy,
    /// Holder task/session ID when another task currently holds the trunk lease.
    pub trunk_busy_by: Option<&'a str>,
    /// Explicit operator confirmation for outward actions (push / pull request).
    pub origin_approval: Option<&'a OriginApproval<'a>>,
    /// Extra refs excluded when measuring `commits_only_on`.
    pub also_exclude_refs: &'a [&'a str],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutedLand {
    pub base_sha: String,
    pub head_sha: String,
    pub commits: Vec<TaskCommitInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCommitInput {
    pub sha: String,
    pub subject: Option<String>,
    pub authored_at: Option<i64>,
    pub target: Option<String>,
    pub source: String,
    pub position: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LandingOutcome {
    Landed {
        strategy: LandingStrategy,
        base_sha: String,
        head_sha: String,
        commits_recorded: usize,
    },
    Queued {
        reason: String,
    },
    RefusedOrigin {
        reason: String,
    },
    EmptyCommitGuard {
        reason: String,
    },
    LeftOnBranch {
        branch: String,
        commit_count: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LooseEndKind {
    Uncommitted,
    Unlanded,
    Stash,
    Stranded,
    Merged,
}

impl LooseEndKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Uncommitted => "uncommitted",
            Self::Unlanded => "unlanded",
            Self::Stash => "stash",
            Self::Stranded => "stranded",
            Self::Merged => "merged",
        }
    }
}

/// Derived loose-end entry matching `LooseEnd` in `src/shared/tasks.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LooseEnd {
    pub id: String,
    pub kind: LooseEndKind,
    pub project_id: String,
    pub project_name: String,
    pub workspace_path: String,
    pub branch: Option<String>,
    pub count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub task_seq: Option<i64>,
    pub summary: String,
}

/// Coordinate a landing attempt against `warmstart_vcs` invariants and persist state transitions.
///
/// Order of checks:
/// 1. Resolve landing baseline (`landed_ref`) and unique branch commits (`commits_only_on`).
/// 2. Empty-commit guard: 0 unique commits rests at `awaiting_human` (never claims landed).
/// 3. Busy-trunk hold: `MergeLocal` / `CommitAndPush` queues at `landing_queued` (idempotent).
/// 4. Origin refusal guard: `CommitAndPush` / `PullRequest` consults `origin_refusal` and rests at
///    `awaiting_human` when trust is `External` or `Unknown` without matching `OriginApproval`.
/// 5. `LeaveBranch` / `CommitAndVerify` leave work intact on the branch without touching trunk.
/// 6. Execute `execute_land(&baseline)`; backstop checks `base_sha != head_sha` before recording
///    `landed_base_sha`, `landed_head_sha`, and `task_commits`.
pub fn coordinate_landing<T, E>(
    db: &Db,
    backend: &dyn VcsBackend,
    req: &LandingRequest<'_>,
    trust_for_url: T,
    execute_land: E,
    now_ms: i64,
) -> Result<LandingOutcome>
where
    T: FnOnce(&str) -> RepoTrust,
    E: FnOnce(&str) -> Result<ExecutedLand>,
{
    let task = db
        .get_task(req.task_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("task {}", req.task_id)))?;
    let current_status = parse_status(&task.status)?;

    let baseline = if req.strategy == LandingStrategy::MergeBranch {
        req.target.to_string()
    } else {
        landed_ref(backend, req.workspace_path, req.target)?
    };
    let own_commits = commits_only_on(
        backend,
        req.workspace_path,
        req.branch,
        req.target,
        req.also_exclude_refs,
    )?;

    // Empty-commit guard: never claim a branch landed when it carries no commits of its own.
    if own_commits == 0 {
        let reason = format!(
            "empty_commit_guard: branch '{}' has no commits ahead of '{}'",
            req.branch, baseline
        );
        set_status(
            db,
            req.task_id,
            TaskStatus::AwaitingHuman,
            StatusExtra {
                hold_reason: Some(Some(reason.clone())),
                ..Default::default()
            },
            now_ms,
        )?;
        append_task_message(
            db,
            req.task_id,
            "system",
            &reason,
            None,
            Some("empty_commit_guard"),
            None,
            now_ms,
        )?;
        return Ok(LandingOutcome::EmptyCommitGuard { reason });
    }

    // Busy-trunk hold (never a failure).
    if req.strategy.requires_trunk_lease() {
        if let Some(holder) = req.trunk_busy_by.filter(|h| *h != req.task_id) {
            let reason = format!("waiting for trunk held by {holder}");
            let already_same = current_status == TaskStatus::LandingQueued
                && task.hold_reason.as_deref() == Some(reason.as_str());
            if !already_same {
                set_status(
                    db,
                    req.task_id,
                    TaskStatus::LandingQueued,
                    StatusExtra {
                        hold_reason: Some(Some(reason.clone())),
                        ..Default::default()
                    },
                    now_ms,
                )?;
                append_task_message(
                    db,
                    req.task_id,
                    "system",
                    &reason,
                    None,
                    Some("landing_queued"),
                    None,
                    now_ms,
                )?;
            }
            return Ok(LandingOutcome::Queued { reason });
        }
    }

    // Origin refusal guard for outward operations.
    if let Some(action) = req.strategy.origin_action() {
        if let Some(reason) =
            origin_refusal(req.workspace_path, action, trust_for_url, req.origin_approval)?
        {
            set_status(
                db,
                req.task_id,
                TaskStatus::AwaitingHuman,
                StatusExtra {
                    hold_reason: Some(Some(reason.clone())),
                    ..Default::default()
                },
                now_ms,
            )?;
            append_task_message(
                db,
                req.task_id,
                "system",
                &reason,
                None,
                Some("origin_refusal"),
                None,
                now_ms,
            )?;
            return Ok(LandingOutcome::RefusedOrigin { reason });
        }
    }

    if matches!(
        req.strategy,
        LandingStrategy::LeaveBranch | LandingStrategy::CommitAndVerify
    ) {
        return Ok(LandingOutcome::LeftOnBranch {
            branch: req.branch.to_string(),
            commit_count: own_commits,
        });
    }

    let executed = execute_land(&baseline)?;
    if executed.base_sha.trim().is_empty()
        || executed.head_sha.trim().is_empty()
        || executed.base_sha == executed.head_sha
    {
        let reason = format!(
            "empty_commit_guard: landing produced no commit range ({} == {})",
            executed.base_sha, executed.head_sha
        );
        set_status(
            db,
            req.task_id,
            TaskStatus::AwaitingHuman,
            StatusExtra {
                hold_reason: Some(Some(reason.clone())),
                ..Default::default()
            },
            now_ms,
        )?;
        append_task_message(
            db,
            req.task_id,
            "system",
            &reason,
            None,
            Some("empty_commit_guard"),
            None,
            now_ms,
        )?;
        return Ok(LandingOutcome::EmptyCommitGuard { reason });
    }

    let commits_recorded = record_landed_range(
        db,
        req.task_id,
        &executed.base_sha,
        &executed.head_sha,
        &executed.commits,
        now_ms,
    )?;

    Ok(LandingOutcome::Landed {
        strategy: req.strategy,
        base_sha: executed.base_sha,
        head_sha: executed.head_sha,
        commits_recorded,
    })
}

/// Persist the landed commit range (`landed_base_sha`, `landed_head_sha`) and `task_commits`
/// rows inside a single transaction.
pub fn record_landed_range(
    db: &Db,
    task_id: &str,
    base_sha: &str,
    head_sha: &str,
    commits: &[TaskCommitInput],
    now_ms: i64,
) -> Result<usize> {
    let recorded = db.write(|tx| {
        let updated = tx.execute(
            "update tasks
                set landed_base_sha = ?, landed_head_sha = ?, updated_at = ?
              where id = ?",
            (base_sha, head_sha, now_ms, task_id),
        )?;
        if updated == 0 {
            return Ok(None);
        }
        let mut count = 0usize;
        for (idx, commit) in commits.iter().enumerate() {
            let pos = commit.position.unwrap_or(idx as i64);
            tx.execute(
                "insert into task_commits
                    (task_id, sha, subject, authored_at, target, recorded_at, source, position)
                 values (?, ?, ?, ?, ?, ?, ?, ?)
                 on conflict(task_id, sha) do update set
                    subject = excluded.subject,
                    authored_at = excluded.authored_at,
                    target = excluded.target,
                    source = excluded.source,
                    position = excluded.position",
                (
                    task_id,
                    &commit.sha,
                    &commit.subject,
                    commit.authored_at,
                    &commit.target,
                    now_ms,
                    &commit.source,
                    pos,
                ),
            )?;
            count += 1;
        }
        Ok(Some(count))
    })?;

    recorded.ok_or_else(|| WorkflowError::NotFound(format!("task {task_id}")))
}

/// Compute a deterministic stable ID for a loose end so dismissals stick across scans.
pub fn loose_end_id(
    project_id: &str,
    kind: LooseEndKind,
    branch: Option<&str>,
    workspace_path: &str,
) -> String {
    let target = branch.unwrap_or(workspace_path).replace('\\', "/");
    format!("{project_id}:{}:{target}", kind.as_str())
}

/// Inspect a branch with `commits_only_on` and return a [`LooseEnd`] when unlanded or merged
/// leftover commits remain.
#[allow(clippy::too_many_arguments)]
pub fn build_loose_end_for_branch(
    backend: &dyn VcsBackend,
    project_id: &str,
    project_name: &str,
    workspace_path: &Path,
    branch: &str,
    target: &str,
    task_seq: Option<i64>,
    merged_pr_url: Option<&str>,
) -> Result<Option<LooseEnd>> {
    let ahead = commits_only_on(backend, workspace_path, branch, target, &[])?;
    let ws_str = workspace_path.to_string_lossy().to_string();

    if let Some(url) = merged_pr_url {
        let kind = LooseEndKind::Merged;
        return Ok(Some(LooseEnd {
            id: loose_end_id(project_id, kind, Some(branch), &ws_str),
            kind,
            project_id: project_id.to_string(),
            project_name: project_name.to_string(),
            workspace_path: ws_str,
            branch: Some(branch.to_string()),
            count: ahead,
            url: Some(url.to_string()),
            task_seq,
            summary: format!("branch '{branch}' was merged via pull request and can be retired"),
        }));
    }

    if ahead == 0 {
        return Ok(None);
    }

    let kind = LooseEndKind::Unlanded;
    Ok(Some(LooseEnd {
        id: loose_end_id(project_id, kind, Some(branch), &ws_str),
        kind,
        project_id: project_id.to_string(),
        project_name: project_name.to_string(),
        workspace_path: ws_str,
        branch: Some(branch.to_string()),
        count: ahead,
        url: None,
        task_seq,
        summary: format!(
            "branch '{branch}' has {ahead} unlanded commit(s) ahead of '{target}'"
        ),
    }))
}

/// Filter out loose ends whose IDs have been dismissed in `loose_end_dismissals`.
pub fn filter_undismissed_loose_ends(db: &Db, candidates: Vec<LooseEnd>) -> Result<Vec<LooseEnd>> {
    let dismissed = db.read(|conn| {
        let mut stmt = conn.prepare("select id from loose_end_dismissals")?;
        let mut rows = stmt.query(())?;
        let mut set = HashSet::new();
        while let Some(row) = rows.next()? {
            set.insert(row.get::<_, String>(0)?);
        }
        Ok(set)
    })?;
    Ok(candidates
        .into_iter()
        .filter(|e| !dismissed.contains(&e.id))
        .collect())
}

/// Record a dismissal for a loose end (idempotent).
pub fn dismiss_loose_end(db: &Db, id: &str, now_ms: i64) -> Result<()> {
    db.write(|tx| {
        tx.execute(
            "insert into loose_end_dismissals (id, dismissed_at) values (?, ?)
             on conflict(id) do nothing",
            (id, now_ms),
        )?;
        Ok(())
    })?;
    Ok(())
}

/// Check whether a loose end ID has been dismissed.
pub fn is_loose_end_dismissed(db: &Db, id: &str) -> Result<bool> {
    let exists = db.read(|conn| {
        let mut stmt = conn.prepare("select 1 from loose_end_dismissals where id = ?")?;
        let mut rows = stmt.query((id,))?;
        Ok(rows.next()?.is_some())
    })?;
    Ok(exists)
}

/// Remove a dismissal record for a loose end. Returns `true` if one was removed.
pub fn undismiss_loose_end(db: &Db, id: &str) -> Result<bool> {
    let deleted = db.write(|tx| {
        Ok(tx.execute("delete from loose_end_dismissals where id = ?", (id,))?)
    })?;
    Ok(deleted > 0)
}
