//! Task lifecycle, dependency DAG, single authoritative `admit()`, completion contract,
//! cancel/resume, and human-only delete/restore.
//!
//! Ported from `src/daemon/tasks.ts` and `src/daemon/cancel.ts`.

use std::collections::{HashSet, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::json;
use warmstart_db::{Db, Task};
use warmstart_protocol::TaskStatus;

use crate::{approvals, new_id, parse_status, questions, status_to_str, Result, WorkflowError};

/// Returns `true` for settled terminal statuses (`completed`, `failed`, `cancelled`).
pub fn is_settled(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled
    )
}

/// Returns `true` for statuses that `admit()` must never overwrite directly.
pub fn is_terminal_or_held(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Completed
            | TaskStatus::Cancelled
            | TaskStatus::Failed
            | TaskStatus::Running
            | TaskStatus::Assigned
            | TaskStatus::AwaitingHuman
            | TaskStatus::WaitingWorkers
            | TaskStatus::Idle
            | TaskStatus::PausedQuota
            | TaskStatus::PausedUser
            | TaskStatus::LandingQueued
            | TaskStatus::Cancelling
    )
}

/// What a dependency edge requires of its prerequisite before releasing the dependent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DependencyRequirement {
    Completed,
    Settled,
}

impl DependencyRequirement {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Settled => "settled",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "completed" => Ok(Self::Completed),
            "settled" => Ok(Self::Settled),
            other => Err(WorkflowError::InvalidInput(format!(
                "unknown dependency requirement: {other}"
            ))),
        }
    }

    pub fn satisfied_by(self, prereq_status: TaskStatus) -> bool {
        match self {
            Self::Completed => prereq_status == TaskStatus::Completed,
            Self::Settled => is_settled(prereq_status),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDependency {
    pub task_id: String,
    pub depends_on: String,
    pub require: DependencyRequirement,
}

/// Optional field updates applied atomically inside [`set_status`].
#[derive(Debug, Clone, Default)]
pub struct StatusExtra {
    pub assignee: Option<Option<String>>,
    pub branch: Option<Option<String>>,
    pub handoff_note: Option<Option<String>>,
    pub hold_reason: Option<Option<String>>,
    pub hold_until: Option<Option<i64>>,
    pub cancel_json: Option<Option<String>>,
    pub not_before: Option<Option<i64>>,
}

#[derive(Debug, Clone)]
pub struct TaskCreateInput {
    pub id: Option<String>,
    pub title: String,
    pub project_id: Option<String>,
    pub parent_task_id: Option<String>,
    pub kind: String,
    pub priority: String,
    pub lineage_depth: i64,
    pub mandate_json: String,
    pub budget_json: String,
    pub created_by_json: String,
    pub requires_json: String,
    pub constraints_json: String,
    pub finish_policy: String,
    pub landing_target: Option<String>,
    pub child_defaults_json: Option<String>,
    pub not_before: Option<i64>,
    pub deadline: Option<i64>,
    pub branch: Option<String>,
    pub status: Option<TaskStatus>,
}

impl Default for TaskCreateInput {
    fn default() -> Self {
        Self {
            id: None,
            title: String::new(),
            project_id: None,
            parent_task_id: None,
            kind: "work".into(),
            priority: "normal".into(),
            lineage_depth: 0,
            mandate_json: "{}".into(),
            budget_json: "{}".into(),
            created_by_json: r#"{"kind":"human"}"#.into(),
            requires_json: "[]".into(),
            constraints_json: "{}".into(),
            finish_policy: "inherit".into(),
            landing_target: None,
            child_defaults_json: None,
            not_before: None,
            deadline: None,
            branch: None,
            status: None,
        }
    }
}

/// Identity of the caller requesting a privileged lifecycle operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallerKind {
    Human,
    Agent { task_id: Option<String> },
    System,
}

#[derive(Debug, Clone)]
pub struct CancelOptions {
    pub reason: Option<String>,
    pub by: String,
    pub target_status: Option<TaskStatus>,
}

impl Default for CancelOptions {
    fn default() -> Self {
        Self {
            reason: None,
            by: "human".into(),
            target_status: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelResult {
    pub task_id: String,
    pub status: TaskStatus,
    pub cancelled_children: Vec<String>,
    pub closed_runs: usize,
}

#[derive(Debug, Clone, Default)]
pub struct DeleteOptions {
    pub force: bool,
    pub hard: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteBlocker {
    pub kind: String,
    pub id: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteResult {
    pub task_id: String,
    pub deleted: bool,
    pub hard: bool,
    pub detached_runs: usize,
    pub voided_questions: usize,
    pub voided_approvals: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanExitOutcome {
    pub task_id: String,
    pub run_id: String,
    pub resulting_status: TaskStatus,
    pub completed: bool,
}

/// Allocate `seq = coalesce(max(seq), 0) + 1` and insert a new task atomically.
pub fn create_task(db: &Db, input: TaskCreateInput, now_ms: i64) -> Result<Task> {
    if input.title.trim().is_empty() {
        return Err(WorkflowError::InvalidInput(
            "task title must not be empty".into(),
        ));
    }
    let id = input.id.unwrap_or_else(|| new_id("task"));
    let initial_status = input.status.unwrap_or_else(|| {
        if input.not_before.is_some_and(|t| t > now_ms) {
            TaskStatus::Scheduled
        } else {
            TaskStatus::Ready
        }
    });
    let status_str = status_to_str(initial_status);

    db.write(|tx| {
        let mut stmt = tx.prepare("select coalesce(max(seq), 0) + 1 from tasks")?;
        let mut rows = stmt.query(())?;
        let seq: i64 = match rows.next()? {
            Some(row) => row.get(0)?,
            None => 1,
        };
        drop(rows);
        drop(stmt);

        tx.execute(
            "insert into tasks
                (id, seq, title, status, created_by_json, mandate_json, budget_json,
                 created_at, updated_at, project_id, parent_task_id, not_before, deadline)
             values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            (
                &id,
                seq,
                &input.title,
                status_str,
                &input.created_by_json,
                &input.mandate_json,
                &input.budget_json,
                now_ms,
                now_ms,
                &input.project_id,
                &input.parent_task_id,
                input.not_before,
                input.deadline,
            ),
        )?;
        tx.execute(
            "update tasks
                set priority = ?, lineage_depth = ?, requires_json = ?,
                    constraints_json = ?, branch = ?, kind = ?, finish_policy = ?,
                    landing_target = ?, child_defaults_json = ?
              where id = ?",
            (
                &input.priority,
                input.lineage_depth,
                &input.requires_json,
                &input.constraints_json,
                &input.branch,
                &input.kind,
                &input.finish_policy,
                &input.landing_target,
                &input.child_defaults_json,
                &id,
            ),
        )?;
        Ok(())
    })?;

    db.get_task(&id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("task {id} missing after insert")))
}

/// Append a message or system event to `task_messages`.
#[allow(clippy::too_many_arguments)]
pub fn append_task_message(
    db: &Db,
    task_id: &str,
    role: &str,
    text: &str,
    run_id: Option<&str>,
    event: Option<&str>,
    detail: Option<&str>,
    now_ms: i64,
) -> Result<i64> {
    append_task_message_queued(db, task_id, role, text, run_id, event, detail, false, now_ms)
}

/// Append a message or system event to `task_messages`, optionally marking it `queued = 1`.
#[allow(clippy::too_many_arguments)]
pub fn append_task_message_queued(
    db: &Db,
    task_id: &str,
    role: &str,
    text: &str,
    run_id: Option<&str>,
    event: Option<&str>,
    detail: Option<&str>,
    queued: bool,
    now_ms: i64,
) -> Result<i64> {
    Ok(db.write(|tx| {
        append_task_message_in(
            tx, task_id, role, text, run_id, event, detail, queued, now_ms,
        )
    })?)
}

/// Append a thread message in the same transaction as the event it describes.
#[allow(clippy::too_many_arguments)]
pub fn append_task_message_in(
    tx: &warmstart_db::Connection,
    task_id: &str,
    role: &str,
    text: &str,
    run_id: Option<&str>,
    event: Option<&str>,
    detail: Option<&str>,
    queued: bool,
    now_ms: i64,
) -> std::result::Result<i64, warmstart_db::DbError> {
    let sort_order: i64 = tx
        .query_row(
            "select coalesce(max(coalesce(sort_order, id)), 0) + 1 from task_messages where task_id = ?",
            (task_id,),
            |r| r.get(0),
        )
        .unwrap_or(1);
    tx.execute(
        "insert into task_messages (task_id, role, text, run_id, ts, event, detail, queued, sort_order)
         values (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        (
            task_id,
            role,
            text,
            run_id,
            now_ms,
            event,
            detail,
            if queued { 1 } else { 0 },
            sort_order,
        ),
    )?;
    Ok(tx.last_insert_rowid())
}

/// Mark the given `task_messages` ids delivered in FIFO `(sort_order, id)` order.
///
/// Mirrors `markDelivered` in `src/daemon/tasks.ts`: rows that were pending-queued
/// (`queued = 1 && delivered_at is null`) have their `sort_order` advanced to the end of
/// the thread and are returned as `(task_id, message_id)` pairs so callers can advance the
/// peephole thread-message anchor monotonically.
pub fn mark_messages_delivered(db: &Db, ids: &[i64], now_ms: i64) -> Result<Vec<(String, i64)>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let anchored = db.write(|tx| {
        let mut rows_to_deliver: Vec<(i64, String, i64, Option<i64>, i64)> = Vec::new();
        {
            let mut stmt = tx.prepare(
                "select id, task_id, queued, delivered_at, coalesce(sort_order, id)
                   from task_messages
                  where id = ?",
            )?;
            for id in ids {
                let mut rows = stmt.query((*id,))?;
                if let Some(r) = rows.next()? {
                    rows_to_deliver.push((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, i64>(4)?,
                    ));
                }
            }
        }
        rows_to_deliver.sort_by_key(|r| (r.4, r.0));
        let mut anchored = Vec::new();
        for (id, task_id, queued, delivered_at, _) in rows_to_deliver {
            if queued != 0 && delivered_at.is_none() {
                let next_order: i64 = tx
                    .query_row(
                        "select coalesce(max(coalesce(sort_order, id)), 0) + 1 from task_messages where task_id = ?",
                        (&task_id,),
                        |r| r.get(0),
                    )
                    .unwrap_or(1);
                tx.execute(
                    "update task_messages set delivered_at = ?, queued = 0, sort_order = ? where id = ?",
                    (now_ms, next_order, id),
                )?;
                anchored.push((task_id, id));
            } else {
                tx.execute(
                    "update task_messages set delivered_at = ?, queued = 0 where id = ?",
                    (now_ms, id),
                )?;
            }
        }
        Ok(anchored)
    })?;
    Ok(anchored)
}

/// Return `true` if `from_id` depends (directly or transitively) on `target_id`.
pub fn reaches(db: &Db, from_id: &str, target_id: &str) -> Result<bool> {
    if from_id == target_id {
        return Ok(true);
    }
    let found = db.read(|conn| {
        let mut visited: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        visited.insert(from_id.to_string());
        queue.push_back(from_id.to_string());

        let mut stmt = conn.prepare("select depends_on from task_deps where task_id = ?")?;
        while let Some(current) = queue.pop_front() {
            let mut rows = stmt.query((&current,))?;
            while let Some(row) = rows.next()? {
                let dep: String = row.get(0)?;
                if dep == target_id {
                    return Ok(true);
                }
                if visited.insert(dep.clone()) {
                    queue.push_back(dep);
                }
            }
        }
        Ok(false)
    })?;
    Ok(found)
}

/// Add a dependency edge `(task_id depends_on depends_on)`, rejecting self-edges and cycles.
pub fn add_dependency(
    db: &Db,
    task_id: &str,
    depends_on: &str,
    require: DependencyRequirement,
) -> Result<()> {
    if task_id == depends_on {
        return Err(WorkflowError::InvalidInput(format!(
            "task {task_id} cannot depend on itself"
        )));
    }
    if db.get_task(task_id)?.is_none() {
        return Err(WorkflowError::NotFound(format!("task {task_id}")));
    }
    if db.get_task(depends_on)?.is_none() {
        return Err(WorkflowError::NotFound(format!("task {depends_on}")));
    }
    if reaches(db, depends_on, task_id)? {
        return Err(WorkflowError::Conflict(format!(
            "adding dependency {task_id} -> {depends_on} would create a cycle"
        )));
    }
    db.write(|tx| {
        tx.execute(
            "insert into task_deps (task_id, depends_on, require) values (?, ?, ?)
             on conflict(task_id, depends_on) do update set require = excluded.require",
            (task_id, depends_on, require.as_str()),
        )?;
        Ok(())
    })?;
    Ok(())
}

/// Remove a dependency edge. Returns `true` if a row was deleted.
pub fn remove_dependency(db: &Db, task_id: &str, depends_on: &str) -> Result<bool> {
    let deleted = db.write(|tx| {
        Ok(tx.execute(
            "delete from task_deps where task_id = ? and depends_on = ?",
            (task_id, depends_on),
        )?)
    })?;
    Ok(deleted > 0)
}

/// Attach a dependency edge and immediately re-run [`admit`] on `task_id`.
pub fn attach_dependency(
    db: &Db,
    task_id: &str,
    depends_on: &str,
    require: DependencyRequirement,
    now_ms: i64,
) -> Result<TaskStatus> {
    add_dependency(db, task_id, depends_on, require)?;
    admit(db, task_id, now_ms)
}

/// Detach a dependency edge and immediately re-run [`admit`] on `task_id`.
pub fn detach_dependency(
    db: &Db,
    task_id: &str,
    depends_on: &str,
    now_ms: i64,
) -> Result<TaskStatus> {
    remove_dependency(db, task_id, depends_on)?;
    admit(db, task_id, now_ms)
}

/// List all dependency edges of `task_id` whose prerequisite has not yet satisfied `require`.
pub fn unmet_prerequisites(db: &Db, task_id: &str) -> Result<Vec<TaskDependency>> {
    let raw = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select d.task_id, d.depends_on, d.require, t.status, t.deleted_at
               from task_deps d
               left join tasks t on t.id = d.depends_on
              where d.task_id = ?
                and not (t.parent_task_id is d.task_id and d.require = 'settled'
                    and exists (select 1 from delegation_brief_alarms a
                        where a.task_id = d.task_id and a.worker_watch = 1 and a.enabled = 1))",
        )?;
        let mut rows = stmt.query((task_id,))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ));
        }
        Ok(out)
    })?;

    let mut unmet = Vec::new();
    for (tid, dep_id, req_str, status_opt, deleted_at) in raw {
        let require = DependencyRequirement::parse(&req_str)?;
        let satisfied = match (status_opt, deleted_at) {
            (Some(s), None) => {
                let prereq_status = parse_status(&s)?;
                require.satisfied_by(prereq_status)
            }
            // A soft-deleted or vanished prerequisite satisfies `settled`? No: keep conservative
            // for `completed`, treat missing/deleted as unmet so callers inspect explicitly.
            _ => false,
        };
        if !satisfied {
            unmet.push(TaskDependency {
                task_id: tid,
                depends_on: dep_id,
                require,
            });
        }
    }
    Ok(unmet)
}

/// Single authoritative admission gate for non-terminal, non-held tasks.
///
/// Re-evaluates prerequisites and `not_before` scheduling, then transitions via [`set_status`]
/// when the computed status differs from the current status.
///
/// Conversation rule (matching `src/daemon/tasks.ts`): `settled` edges release a `blocked`
/// conversation once satisfied, but never re-park a non-`blocked` conversation back to `blocked`.
pub fn admit(db: &Db, task_id: &str, now_ms: i64) -> Result<TaskStatus> {
    let task = db
        .get_task(task_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("task {task_id}")))?;
    let current = parse_status(&task.status)?;

    if task.deleted_at.is_some() || is_terminal_or_held(current) {
        return Ok(current);
    }

    let unmet = unmet_prerequisites(db, task_id)?;
    let blocking_unmet = if task.kind == "conversation" && current != TaskStatus::Blocked {
        unmet
            .iter()
            .any(|edge| edge.require != DependencyRequirement::Settled)
    } else {
        !unmet.is_empty()
    };

    let target = if blocking_unmet {
        TaskStatus::Blocked
    } else if task.not_before.is_some_and(|t| t > now_ms) {
        TaskStatus::Scheduled
    } else {
        TaskStatus::Ready
    };

    if target != current {
        set_status(db, task_id, target, StatusExtra::default(), now_ms)?;
    }
    Ok(target)
}

/// Authoritative status writer.
///
/// **Invariant (`AGENTS.md`):** On a real transition into a settled status (`completed`,
/// `failed`, `cancelled`), closes any open runs for the task and calls [`admit_dependents`]
/// from **inside** `set_status` so no call site can forget.
pub fn set_status(
    db: &Db,
    task_id: &str,
    status: TaskStatus,
    extra: StatusExtra,
    now_ms: i64,
) -> Result<Task> {
    let mut task = db
        .get_task(task_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("task {task_id}")))?;
    let prev = parse_status(&task.status)?;

    task.status = status_to_str(status).to_string();
    task.updated_at = now_ms;
    if let Some(v) = extra.assignee {
        task.assignee = v;
    }
    if let Some(v) = extra.branch {
        task.branch = v;
    }
    if let Some(v) = extra.handoff_note {
        task.handoff_note = v;
    }
    if let Some(v) = extra.hold_reason {
        task.hold_reason = v;
    }
    if let Some(v) = extra.hold_until {
        task.hold_until = v;
    }
    if let Some(v) = extra.cancel_json {
        task.cancel_json = v;
    }
    if let Some(v) = extra.not_before {
        task.not_before = v;
    }

    db.update_task(&task)?;

    if prev != status && is_settled(status) {
        let outcome = status_to_str(status);
        db.write(|tx| {
            tx.execute(
                "update runs
                    set ended_at = ?, outcome = coalesce(outcome, ?)
                  where task_id = ? and ended_at is null",
                (now_ms, outcome, task_id),
            )?;
            Ok(())
        })?;
        admit_dependents(db, task_id, now_ms)?;
    }

    if prev != status && (prev == TaskStatus::Completed || (is_settled(prev) && !is_settled(status)))
    {
        reblock_dependents(db, task_id, now_ms)?;
    }

    Ok(task)
}

/// Re-run [`admit`] for every non-deleted `ready` or `scheduled` task that depends on
/// `prerequisite_task_id`, re-blocking any whose prerequisite is no longer satisfied.
/// Returns how many dependents transitioned into `blocked`.
pub fn reblock_dependents(db: &Db, prerequisite_task_id: &str, now_ms: i64) -> Result<usize> {
    let dependent_ids = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select distinct t.id
               from task_deps d
               join tasks t on t.id = d.task_id
              where d.depends_on = ?
                and t.deleted_at is null
                and t.status in ('ready', 'scheduled')",
        )?;
        let mut rows = stmt.query((prerequisite_task_id,))?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            ids.push(row.get::<_, String>(0)?);
        }
        Ok(ids)
    })?;

    let mut reblocked = 0usize;
    for dep_id in dependent_ids {
        let next = admit(db, &dep_id, now_ms)?;
        if next == TaskStatus::Blocked {
            reblocked += 1;
        }
    }
    Ok(reblocked)
}

/// Re-run [`admit`] for every non-deleted `blocked` task that depends on `settled_task_id`.
/// Returns how many dependents transitioned out of `blocked`.
pub fn admit_dependents(db: &Db, settled_task_id: &str, now_ms: i64) -> Result<usize> {
    let dependent_ids = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select distinct t.id
               from task_deps d
               join tasks t on t.id = d.task_id
              where d.depends_on = ?
                and t.deleted_at is null
                and t.status = 'blocked'",
        )?;
        let mut rows = stmt.query((settled_task_id,))?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            ids.push(row.get::<_, String>(0)?);
        }
        Ok(ids)
    })?;

    let mut released = 0usize;
    for dep_id in dependent_ids {
        let next = admit(db, &dep_id, now_ms)?;
        if next != TaskStatus::Blocked {
            released += 1;
        }
    }
    Ok(released)
}

/// Tick backstop: re-run [`admit`] across every non-deleted `blocked` task.
/// Returns how many tasks transitioned out of `blocked`.
pub fn admit_blocked(db: &Db, now_ms: i64) -> Result<usize> {
    let blocked_ids = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select id from tasks where deleted_at is null and status = 'blocked'",
        )?;
        let mut rows = stmt.query(())?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            ids.push(row.get::<_, String>(0)?);
        }
        Ok(ids)
    })?;

    let mut released = 0usize;
    for id in blocked_ids {
        let next = admit(db, &id, now_ms)?;
        if next != TaskStatus::Blocked {
            released += 1;
        }
    }
    Ok(released)
}

/// Re-run [`admit`] across every non-deleted `scheduled` task whose `not_before` has passed.
/// Returns how many tasks transitioned out of `scheduled`.
pub fn admit_scheduled(db: &Db, now_ms: i64) -> Result<usize> {
    let due_ids = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select id from tasks
              where deleted_at is null
                and status = 'scheduled'
                and (not_before is null or not_before <= ?)",
        )?;
        let mut rows = stmt.query((now_ms,))?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            ids.push(row.get::<_, String>(0)?);
        }
        Ok(ids)
    })?;

    let mut released = 0usize;
    for id in due_ids {
        let next = admit(db, &id, now_ms)?;
        if next != TaskStatus::Scheduled {
            released += 1;
        }
    }
    Ok(released)
}

fn complete_run_signal(
    db: &Db,
    task_id: &str,
    run_id: Option<&str>,
    summary: &str,
    target_status: TaskStatus,
    extra: StatusExtra,
    now_ms: i64,
) -> Result<Task> {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return Err(WorkflowError::InvalidInput(
            "task_complete summary must not be empty".into(),
        ));
    }
    if db.get_task(task_id)?.is_none() {
        return Err(WorkflowError::NotFound(format!("task {task_id}")));
    }

    if let Some(rid) = run_id {
        db.write(|tx| {
            tx.execute(
                "update runs
                    set ended_at = coalesce(ended_at, ?),
                        outcome = 'completed',
                        note = coalesce(note, ?)
                  where id = ?",
                (now_ms, trimmed, rid),
            )?;
            Ok(())
        })?;
    }

    append_task_message(
        db,
        task_id,
        "agent",
        trimmed,
        run_id,
        Some("task_complete"),
        None,
        now_ms,
    )?;

    set_status(db, task_id, target_status, extra, now_ms)
}

/// Complete a task via the explicit `task_complete` signal — the **sole** completion path.
///
/// Closes the specified run (if any), appends a message recording the summary, and transitions
/// the task to [`TaskStatus::Completed`] via [`set_status`] (which admits dependents).
pub fn complete_by_signal(
    db: &Db,
    task_id: &str,
    run_id: Option<&str>,
    summary: &str,
    now_ms: i64,
) -> Result<Task> {
    complete_run_signal(
        db,
        task_id,
        run_id,
        summary,
        TaskStatus::Completed,
        StatusExtra {
            hold_reason: Some(None),
            hold_until: Some(None),
            ..Default::default()
        },
        now_ms,
    )
}

/// Close a completed run and transition the task to [`TaskStatus::LandingQueued`] so dependent
/// tasks stay `blocked` until auto-landing finishes and transitions the task to `completed`.
pub fn complete_run_for_landing(
    db: &Db,
    task_id: &str,
    run_id: Option<&str>,
    summary: &str,
    now_ms: i64,
) -> Result<Task> {
    complete_run_signal(
        db,
        task_id,
        run_id,
        summary,
        TaskStatus::LandingQueued,
        StatusExtra {
            assignee: Some(None),
            hold_reason: Some(None),
            hold_until: Some(None),
            ..Default::default()
        },
        now_ms,
    )
}

/// Close a completed run and transition the task to [`TaskStatus::AwaitingHuman`] so dependent
/// tasks stay `blocked` until a person finishes/resolves or lands it.
pub fn complete_run_for_await_human(
    db: &Db,
    task_id: &str,
    run_id: Option<&str>,
    summary: &str,
    hold_reason: &str,
    now_ms: i64,
) -> Result<Task> {
    complete_run_signal(
        db,
        task_id,
        run_id,
        summary,
        TaskStatus::AwaitingHuman,
        StatusExtra {
            assignee: Some(Some("human".to_string())),
            hold_reason: Some(Some(hold_reason.to_string())),
            hold_until: Some(None),
            ..Default::default()
        },
        now_ms,
    )
}

/// Handle a CLI process exiting WITHOUT having sent `task_complete`.
///
/// **Invariant (`AGENTS.md`):** A clean exit says nothing about task completion.
/// This function NEVER transitions a task to [`TaskStatus::Completed`].
pub fn handle_clean_exit(
    db: &Db,
    task_id: &str,
    run_id: &str,
    exit_code: i32,
    now_ms: i64,
) -> Result<CleanExitOutcome> {
    let task = db
        .get_task(task_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("task {task_id}")))?;
    let current = parse_status(&task.status)?;
    let run_outcome = if exit_code == 0 {
        "exited_without_signal"
    } else {
        "interrupted"
    };

    db.write(|tx| {
        tx.execute(
            "update runs
                set ended_at = coalesce(ended_at, ?),
                    outcome = coalesce(outcome, ?)
              where id = ?",
            (now_ms, run_outcome, run_id),
        )?;
        Ok(())
    })?;

    if is_settled(current) {
        return Ok(CleanExitOutcome {
            task_id: task_id.to_string(),
            run_id: run_id.to_string(),
            resulting_status: current,
            completed: false,
        });
    }

    let resulting_status = if matches!(current, TaskStatus::Running | TaskStatus::Assigned) {
        let reason = format!(
            "process exited (code {exit_code}) without calling task_complete"
        );
        set_status(
            db,
            task_id,
            TaskStatus::AwaitingHuman,
            StatusExtra {
                hold_reason: Some(Some(reason.clone())),
                ..Default::default()
            },
            now_ms,
        )?;
        append_task_message(
            db,
            task_id,
            "system",
            &reason,
            Some(run_id),
            Some("exit_without_signal"),
            None,
            now_ms,
        )?;
        TaskStatus::AwaitingHuman
    } else {
        current
    };

    Ok(CleanExitOutcome {
        task_id: task_id.to_string(),
        run_id: run_id.to_string(),
        resulting_status,
        completed: false,
    })
}

/// Cancel (wind down) a task and its non-settled children into a resting state.
///
/// Destroys NO branches, commits, or runs. Defaults to [`TaskStatus::PausedUser`] for human
/// callers and [`TaskStatus::Cancelled`] for non-human callers unless `opts.target_status` is set.
pub fn cancel_task(
    db: &Db,
    task_id: &str,
    opts: CancelOptions,
    now_ms: i64,
) -> Result<CancelResult> {
    let task = db
        .get_task(task_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("task {task_id}")))?;
    let current = parse_status(&task.status)?;
    if is_settled(current) {
        return Ok(CancelResult {
            task_id: task_id.to_string(),
            status: current,
            cancelled_children: Vec::new(),
            closed_runs: 0,
        });
    }

    let target = opts.target_status.unwrap_or_else(|| {
        if opts.by.eq_ignore_ascii_case("human") {
            TaskStatus::PausedUser
        } else {
            TaskStatus::Cancelled
        }
    });
    if !matches!(target, TaskStatus::PausedUser | TaskStatus::Cancelled) {
        return Err(WorkflowError::InvalidInput(format!(
            "cancel target status must be paused_user or cancelled, got {}",
            status_to_str(target)
        )));
    }

    let cancel_json = serde_json::to_string(&json!({
        "requestedBy": opts.by,
        "requestedAt": now_ms,
        "reason": opts.reason,
        "restingState": status_to_str(target),
    }))?;

    let mut cancelled_children = Vec::new();
    let mut closed_runs = 0usize;

    // Collect non-settled descendants recursively (parent -> children).
    let child_ids = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select id from tasks
              where parent_task_id = ?
                and deleted_at is null
                and status not in ('completed', 'failed', 'cancelled')",
        )?;
        let mut rows = stmt.query((task_id,))?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            ids.push(row.get::<_, String>(0)?);
        }
        Ok(ids)
    })?;

    for child_id in child_ids {
        let child_res = cancel_task(
            db,
            &child_id,
            CancelOptions {
                reason: opts.reason.clone(),
                by: opts.by.clone(),
                target_status: Some(target),
            },
            now_ms,
        )?;
        closed_runs += child_res.closed_runs;
        cancelled_children.push(child_id);
        cancelled_children.extend(child_res.cancelled_children);
    }

    let closed_here = db.write(|tx| {
        Ok(tx.execute(
            "update runs
                set ended_at = ?, outcome = coalesce(outcome, 'cancelled')
              where task_id = ? and ended_at is null",
            (now_ms, task_id),
        )?)
    })?;
    closed_runs += closed_here;

    set_status(
        db,
        task_id,
        target,
        StatusExtra {
            cancel_json: Some(Some(cancel_json)),
            hold_reason: Some(None),
            hold_until: Some(None),
            ..Default::default()
        },
        now_ms,
    )?;

    Ok(CancelResult {
        task_id: task_id.to_string(),
        status: target,
        cancelled_children,
        closed_runs,
    })
}

/// Resume a resting task by clearing cancel/hold state and running [`admit`].
pub fn resume_task(db: &Db, task_id: &str, now_ms: i64) -> Result<Task> {
    let task = db
        .get_task(task_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("task {task_id}")))?;
    let current = parse_status(&task.status)?;
    if !matches!(
        current,
        TaskStatus::PausedUser
            | TaskStatus::Cancelled
            | TaskStatus::PausedQuota
            | TaskStatus::Failed
            | TaskStatus::AwaitingHuman
            | TaskStatus::WaitingWorkers
            | TaskStatus::Idle
    ) {
        return Err(WorkflowError::Conflict(format!(
            "cannot resume task {task_id} from status {}",
            status_to_str(current)
        )));
    }

    // Move to `blocked` first with cleared hold/cancel metadata, then let `admit()` pick
    // `blocked`, `scheduled`, or `ready` authoritatively.
    set_status(
        db,
        task_id,
        TaskStatus::Blocked,
        StatusExtra {
            cancel_json: Some(None),
            hold_reason: Some(None),
            hold_until: Some(None),
            not_before: Some(None),
            ..Default::default()
        },
        now_ms,
    )?;
    admit(db, task_id, now_ms)?;
    db.get_task(task_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("task {task_id}")))
}

/// Return reasons why `task_id` cannot be deleted without `force`.
pub fn delete_blockers(db: &Db, task_id: &str) -> Result<Vec<DeleteBlocker>> {
    let task = db
        .get_task(task_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("task {task_id}")))?;
    let status = parse_status(&task.status)?;
    let mut blockers = Vec::new();

    if matches!(
        status,
        TaskStatus::Running
            | TaskStatus::Assigned
            | TaskStatus::Cancelling
            | TaskStatus::LandingQueued
    ) {
        blockers.push(DeleteBlocker {
            kind: "active".into(),
            id: task.id.clone(),
            detail: format!("task is currently {}", status_to_str(status)),
        });
    }

    let children = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select id, title from tasks
              where parent_task_id = ? and deleted_at is null",
        )?;
        let mut rows = stmt.query((task_id,))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
        }
        Ok(out)
    })?;
    for (cid, title) in children {
        blockers.push(DeleteBlocker {
            kind: "child".into(),
            id: cid,
            detail: format!("active child task: {title}"),
        });
    }

    let dependents = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select t.id, t.title
               from task_deps d
               join tasks t on t.id = d.task_id
              where d.depends_on = ?
                and t.deleted_at is null
                and t.status not in ('completed', 'failed', 'cancelled')",
        )?;
        let mut rows = stmt.query((task_id,))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
        }
        Ok(out)
    })?;
    for (did, title) in dependents {
        blockers.push(DeleteBlocker {
            kind: "dependent".into(),
            id: did,
            detail: format!("unsettled dependent task: {title}"),
        });
    }

    Ok(blockers)
}

/// Delete a task (**human-only**, soft by default, never removes runs).
///
/// - Rejects any non-[`CallerKind::Human`] caller with [`WorkflowError::Forbidden`].
/// - Refuses when [`delete_blockers`] is non-empty unless `opts.force` is `true`.
/// - Voids open questions and open approvals for the task.
/// - Hard delete explicitly detaches `runs.task_id = NULL` (preserving every run row) and
///   removes `delegations` rows for that task to satisfy foreign keys.
pub fn delete_task(
    db: &Db,
    task_id: &str,
    caller: &CallerKind,
    opts: DeleteOptions,
    now_ms: i64,
) -> Result<DeleteResult> {
    if !matches!(caller, CallerKind::Human) {
        return Err(WorkflowError::Forbidden(
            "task_delete is human-only".into(),
        ));
    }
    if db.get_task(task_id)?.is_none() {
        return Err(WorkflowError::NotFound(format!("task {task_id}")));
    }

    let blockers = delete_blockers(db, task_id)?;
    if !blockers.is_empty() && !opts.force {
        let detail = blockers
            .iter()
            .map(|b| format!("{}: {}", b.kind, b.detail))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(WorkflowError::Conflict(format!(
            "cannot delete task {task_id}: {detail}"
        )));
    }

    let voided_questions = questions::void_for_task(db, task_id, now_ms)?;
    let voided_approvals = approvals::void_for_task(db, task_id, now_ms)?;

    if !opts.hard {
        db.write(|tx| {
            tx.execute(
                "update tasks set deleted_at = ?, updated_at = ? where id = ?",
                (now_ms, now_ms, task_id),
            )?;
            Ok(())
        })?;
        return Ok(DeleteResult {
            task_id: task_id.to_string(),
            deleted: true,
            hard: false,
            detached_runs: 0,
            voided_questions,
            voided_approvals,
        });
    }

    let detached_runs = db.write(|tx| {
        let detached = tx.execute(
            "update runs set task_id = null where task_id = ?",
            (task_id,),
        )?;
        // `delegations.task_id -> tasks(id)` has no ON DELETE CASCADE in baseline.sql.
        tx.execute("delete from delegations where task_id = ?", (task_id,))?;
        // Detach child parent pointers before deleting when forced.
        tx.execute(
            "update tasks set parent_task_id = null where parent_task_id = ?",
            (task_id,),
        )?;
        tx.execute(
            "delete from task_deps where task_id = ? or depends_on = ?",
            (task_id, task_id),
        )?;
        tx.execute("delete from tasks where id = ?", (task_id,))?;
        Ok(detached)
    })?;

    Ok(DeleteResult {
        task_id: task_id.to_string(),
        deleted: true,
        hard: true,
        detached_runs,
        voided_questions,
        voided_approvals,
    })
}

/// Restore a soft-deleted task by clearing `deleted_at`.
pub fn restore_task(db: &Db, task_id: &str, now_ms: i64) -> Result<Task> {
    let changed = db.write(|tx| {
        Ok(tx.execute(
            "update tasks set deleted_at = null, updated_at = ? where id = ?",
            (now_ms, task_id),
        )?)
    })?;
    if changed == 0 {
        return Err(WorkflowError::NotFound(format!("task {task_id}")));
    }
    db.get_task(task_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("task {task_id}")))
}
