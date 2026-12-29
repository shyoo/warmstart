//! Subtask progress brief formatting, alarm persistence, early-on-settle notifications,
//! and periodic zero-token alarm sweeps.
//!
//! Ported from `src/daemon/subtaskbrief.ts` (`delegation_brief_alarms`, Migration 97).

use std::collections::{BTreeMap, HashSet};

use serde_json::{json, Value};
use warmstart_db::{Connection, Db, DbError, Task};
use warmstart_workflow::lifecycle::{append_task_message_in, unmet_prerequisites};
use warmstart_workflow::split::delegation_of_child;

use crate::rpc::RpcState;

pub const DEFAULT_ALARM_INTERVAL_MINUTES: i64 = 30;
pub const MIN_ALARM_INTERVAL_MINUTES: i64 = 5;
pub const MAX_ALARM_INTERVAL_MINUTES: i64 = 1_440;

#[derive(Debug, Clone)]
pub struct SubtaskBriefAlarmState {
    pub task_id: String,
    pub enabled: bool,
    pub worker_watch: bool,
    stalled_children: BTreeMap<String, i64>,
    pub interval_minutes: i64,
    pub early_on_settle: bool,
    pub last_brief_at: Option<i64>,
    pub next_brief_at: i64,
    pub reported_settled_ids: Vec<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl SubtaskBriefAlarmState {
    pub fn to_json(&self) -> Value {
        json!({
            "taskId": self.task_id,
            "enabled": self.enabled,
            "intervalMinutes": self.interval_minutes,
            "earlyOnSettle": self.early_on_settle,
            "lastBriefAt": self.last_brief_at,
            "nextBriefAt": (self.interval_minutes > 0).then_some(self.next_brief_at),
            "watchMode": self.worker_watch.then_some(if self.early_on_settle { "progressive" } else { "batch" }),
            "reportedSettledIds": self.reported_settled_ids,
            "createdAt": self.created_at,
            "updatedAt": self.updated_at,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct SetSubtaskBriefAlarmOptions {
    pub enabled: Option<bool>,
    pub interval_minutes: Option<i64>,
    pub early_on_settle: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubtaskBriefCounts {
    pub total: usize,
    pub open: usize,
    pub running: usize,
    pub waiting: usize,
    pub completed: usize,
    pub failed: usize,
    pub cancelled: usize,
}

#[derive(Debug, Clone)]
pub struct SubtaskBriefResult {
    pub headline: String,
    pub body: String,
    pub reply: String,
    pub counts: SubtaskBriefCounts,
    pub alarm: Option<SubtaskBriefAlarmState>,
}

pub fn is_settled_status(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled")
}

fn parse_reported_settled(raw: &str) -> Vec<String> {
    let Ok(parsed) = serde_json::from_str::<Vec<String>>(raw) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in parsed {
        if !id.is_empty() && seen.insert(id.clone()) {
            out.push(id);
        }
    }
    out
}

fn merge_reported_settled(existing: &[String], additional: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in existing.iter().chain(additional.iter()) {
        if !id.is_empty() && seen.insert(id.clone()) {
            out.push(id.clone());
        }
    }
    out
}

fn clamp_interval_minutes(raw: i64) -> i64 {
    raw.clamp(MIN_ALARM_INTERVAL_MINUTES, MAX_ALARM_INTERVAL_MINUTES)
}

fn next_alarm_at(now: i64, interval_minutes: i64) -> i64 {
    if interval_minutes == 0 {
        i64::MAX
    } else {
        now + interval_minutes * 60_000
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn collapse_whitespace(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, max_chars)
}

fn single_line_summary(task: &Task) -> String {
    let raw = task
        .title_summary
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| task.title.lines().next().unwrap_or(""));
    collapse_whitespace(raw, 140)
}

fn load_direct_children(db: &Db, parent_task_id: &str) -> Vec<Task> {
    let child_ids: Vec<String> = db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from tasks
                  where parent_task_id = ? and deleted_at is null
                  order by seq asc",
            )?;
            let mut rows = stmt.query((parent_task_id,))?;
            let mut ids = Vec::new();
            while let Some(r) = rows.next()? {
                ids.push(r.get::<_, String>(0)?);
            }
            Ok(ids)
        })
        .unwrap_or_default();

    let mut out = Vec::with_capacity(child_ids.len());
    for id in child_ids {
        if let Ok(Some(task)) = db.get_task(&id) {
            if task.deleted_at.is_none() {
                out.push(task);
            }
        }
    }
    out
}

fn settled_child_ids(db: &Db, parent_task_id: &str) -> Vec<String> {
    db.read(|conn| {
        let mut stmt = conn.prepare(
            "select id from tasks
              where parent_task_id = ?
                and deleted_at is null
                and status in ('completed', 'failed', 'cancelled')
              order by seq asc",
        )?;
        let mut out = Vec::new();
        let mut iter = stmt.query_map((parent_task_id,), |r| r.get::<_, String>(0))?;
        for item in &mut iter {
            out.push(item?);
        }
        Ok(out)
    })
    .unwrap_or_default()
}

fn worker_label(db: &Db, worker_id: &str) -> Option<String> {
    db.read(|conn| {
        let mut stmt = conn.prepare("select label from workers where id = ? limit 1")?;
        let mut rows = stmt.query((worker_id,))?;
        match rows.next()? {
            Some(r) => Ok(Some(r.get::<_, String>(0)?)),
            None => Ok(None),
        }
    })
    .ok()
    .flatten()
}

fn open_run_info(db: &Db, task_id: &str) -> Option<(i64, String, Option<String>)> {
    db.read(|conn| {
        let mut stmt = conn.prepare(
            "select started_at, worker_id, model from runs
              where task_id = ? and ended_at is null
              order by started_at desc
              limit 1",
        )?;
        let mut rows = stmt.query((task_id,))?;
        match rows.next()? {
            Some(r) => Ok(Some((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))),
            None => Ok(None),
        }
    })
    .ok()
    .flatten()
}

fn completion_note(db: &Db, task_id: &str) -> Option<String> {
    let raw: Option<String> = db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select note from runs
                  where task_id = ? and outcome = 'completed' and note is not null and trim(note) != ''
                  order by coalesce(ended_at, started_at) desc, started_at desc
                  limit 1",
            )?;
            let mut rows = stmt.query((task_id,))?;
            match rows.next()? {
                Some(r) => Ok(Some(r.get::<_, String>(0)?)),
                None => Ok(None),
            }
        })
        .ok()
        .flatten();
    raw.map(|s| collapse_whitespace(&s, 140))
        .filter(|s| !s.is_empty())
}

fn counts_for(children: &[Task]) -> SubtaskBriefCounts {
    let mut completed = 0usize;
    let mut failed = 0usize;
    let mut cancelled = 0usize;
    let mut running = 0usize;
    for child in children {
        match child.status.as_str() {
            "completed" => completed += 1,
            "failed" => failed += 1,
            "cancelled" => cancelled += 1,
            "running" | "assigned" => running += 1,
            _ => {}
        }
    }
    let total = children.len();
    let open = total.saturating_sub(completed + failed + cancelled);
    let waiting = open.saturating_sub(running);
    SubtaskBriefCounts {
        total,
        open,
        running,
        waiting,
        completed,
        failed,
        cancelled,
    }
}

fn format_subtask_line(db: &Db, child: &Task, now: i64) -> String {
    let title_summary = single_line_summary(child);
    let hold = child
        .hold_reason
        .as_deref()
        .map(|s| collapse_whitespace(s, 100))
        .filter(|s| !s.is_empty());

    match child.status.as_str() {
        "running" | "assigned" => {
            let run_info = open_run_info(db, &child.id);
            let started_at = run_info
                .as_ref()
                .map(|(ts, _, _)| *ts)
                .unwrap_or(child.updated_at);
            let mins = ((now - started_at) / 60_000).max(0);
            let wid = run_info
                .as_ref()
                .map(|(_, w, _)| w.as_str())
                .or(child.assignee.as_deref());
            let w_label = wid.map(|id| worker_label(db, id).unwrap_or_else(|| id.to_string()));
            let model = run_info
                .as_ref()
                .and_then(|(_, _, m)| m.as_deref())
                .filter(|s| !s.trim().is_empty());
            let who = match (w_label, model) {
                (Some(w), Some(m)) => format!("{w} / {m}"),
                (Some(w), None) => w,
                (None, Some(m)) => m.to_string(),
                (None, None) => String::new(),
            };
            let status_text = if who.is_empty() {
                format!("{} · {mins}m", child.status)
            } else {
                format!("{} · {mins}m · {who}", child.status)
            };
            format!("t{} ({status_text}) — {title_summary}", child.seq)
        }
        "ready" => {
            let status_text = match hold {
                Some(h) => format!("ready / waiting: {h}"),
                None => "ready / waiting".to_string(),
            };
            format!("t{} ({status_text}) — {title_summary}", child.seq)
        }
        "blocked" => {
            let deps: Vec<String> = unmet_prerequisites(db, &child.id)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|edge| db.get_task(&edge.depends_on).ok().flatten())
                .map(|t| format!("t{}", t.seq))
                .collect();
            let status_text = if deps.is_empty() {
                "blocked".to_string()
            } else {
                format!("blocked on {}", deps.join(", "))
            };
            format!("t{} ({status_text}) — {title_summary}", child.seq)
        }
        "completed" => {
            let where_part = child
                .branch
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|b| format!(" on `{b}`"))
                .unwrap_or_default();
            let note = completion_note(db, &child.id).unwrap_or(title_summary);
            format!("t{} (completed{where_part}) — {note}", child.seq)
        }
        other => {
            let status_text = match hold {
                Some(h) => format!("{other}: {h}"),
                None => other.to_string(),
            };
            format!("t{} ({status_text}) — {title_summary}", child.seq)
        }
    }
}

fn format_alarm_footer(alarm: Option<&SubtaskBriefAlarmState>, now: i64) -> String {
    match alarm {
        None => {
            "Alarm: OFF (call `subtask_brief_alarm` to enable periodic or early-completion briefs)."
                .to_string()
        }
        Some(a) if !a.enabled => format!(
            "Alarm: OFF (interval {}m, early on settle: {})",
            a.interval_minutes,
            if a.early_on_settle { "on" } else { "off" }
        ),
        Some(a) if a.interval_minutes == 0 => format!(
            "Watching workers in {} mode (periodic updates off)",
            if a.early_on_settle {
                "progressive"
            } else {
                "batch"
            }
        ),
        Some(a) => {
            let diff_ms = (a.next_brief_at - now).max(0);
            let mins_remaining = (diff_ms + 59_999) / 60_000;
            format!(
                "Alarm: ON (every {}m, early on settle: {}, next in {mins_remaining}m)",
                a.interval_minutes,
                if a.early_on_settle { "on" } else { "off" }
            )
        }
    }
}

fn format_settled_counts_suffix(counts: SubtaskBriefCounts) -> String {
    let mut parts = vec![format!("{} completed", counts.completed)];
    if counts.failed > 0 {
        parts.push(format!("{} failed", counts.failed));
    }
    if counts.cancelled > 0 {
        parts.push(format!("{} cancelled", counts.cancelled));
    }
    parts.join(", ")
}

/// Read the stored `delegation_brief_alarms` row for `task_id`, if any.
pub fn get_subtask_brief_alarm(
    db: &Db,
    task_id: &str,
) -> Result<Option<SubtaskBriefAlarmState>, String> {
    db.read(|conn| {
        let mut stmt = conn.prepare(
            "select task_id, enabled, interval_minutes, early_on_settle,
                    last_brief_at, next_brief_at, reported_settled_json,
                    created_at, updated_at, worker_watch, stalled_children_json
               from delegation_brief_alarms where task_id = ?",
        )?;
        let mut rows = stmt.query((task_id,))?;
        Ok(rows.next()?.map(read_alarm).transpose()?)
    })
    .map_err(|e| e.to_string())
}

fn read_alarm(r: &warmstart_db::Row<'_>) -> Result<SubtaskBriefAlarmState, warmstart_db::DbError> {
    Ok(SubtaskBriefAlarmState {
        task_id: r.get(0)?,
        enabled: r.get::<_, i64>(1)? != 0,
        interval_minutes: r.get(2)?,
        early_on_settle: r.get::<_, i64>(3)? != 0,
        last_brief_at: r.get(4)?,
        next_brief_at: r.get(5)?,
        reported_settled_ids: parse_reported_settled(&r.get::<_, String>(6)?),
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
        worker_watch: r.get::<_, i64>(9)? != 0,
        stalled_children: serde_json::from_str(&r.get::<_, String>(10)?).unwrap_or_default(),
    })
}

/// Enable, update, or disable the subtask brief alarm for `task_id`.
///
/// Preserves existing `interval_minutes`, `early_on_settle`, `last_brief_at`, `created_at`,
/// and previously reported settled IDs on partial updates, and seeds `reported_settled_json`
/// with currently settled children so historical completions do not fire spurious early briefs.
pub fn set_subtask_brief_alarm(
    db: &Db,
    task_id: &str,
    opts: SetSubtaskBriefAlarmOptions,
    now: i64,
) -> Result<SubtaskBriefAlarmState, String> {
    let existing = get_subtask_brief_alarm(db, task_id)?;
    let enabled = opts.enabled.unwrap_or(true);
    let interval_minutes = opts
        .interval_minutes
        .map(clamp_interval_minutes)
        .unwrap_or_else(|| {
            existing
                .as_ref()
                .map(|e| e.interval_minutes)
                .unwrap_or(DEFAULT_ALARM_INTERVAL_MINUTES)
        });
    let early_on_settle = opts
        .early_on_settle
        .or_else(|| existing.as_ref().map(|e| e.early_on_settle))
        .unwrap_or(true);

    let settled_now = settled_child_ids(db, task_id);
    let reported_settled = match existing.as_ref() {
        Some(e) => merge_reported_settled(&e.reported_settled_ids, &settled_now),
        None => settled_now,
    };
    let reported_json =
        serde_json::to_string(&reported_settled).unwrap_or_else(|_| "[]".to_string());

    let last_brief_at = existing.as_ref().and_then(|e| e.last_brief_at);
    let created_at = existing.as_ref().map(|e| e.created_at).unwrap_or(now);
    let next_brief_at = next_alarm_at(now, interval_minutes);
    let enabled_int = if enabled { 1i64 } else { 0i64 };
    let early_int = if early_on_settle { 1i64 } else { 0i64 };

    db.write(|tx| {
        tx.execute(
            "insert into delegation_brief_alarms
                (task_id, enabled, interval_minutes, early_on_settle, last_brief_at,
                 next_brief_at, reported_settled_json, created_at, updated_at)
             values (?, ?, ?, ?, ?, ?, ?, ?, ?)
             on conflict(task_id) do update set
                 enabled = excluded.enabled,
                 interval_minutes = excluded.interval_minutes,
                 early_on_settle = excluded.early_on_settle,
                 next_brief_at = excluded.next_brief_at,
                 reported_settled_json = excluded.reported_settled_json,
                 updated_at = excluded.updated_at",
            (
                task_id,
                enabled_int,
                interval_minutes,
                early_int,
                last_brief_at,
                next_brief_at,
                &reported_json,
                created_at,
                now,
            ),
        )?;
        Ok(())
    })
    .map_err(|e| e.to_string())?;

    get_subtask_brief_alarm(db, task_id)?
        .ok_or_else(|| format!("failed to reload subtask brief alarm for '{task_id}'"))
}

/// Format a concise one-line-per-subtask progress brief for `task_id`.
pub fn build_subtask_brief(
    state: &RpcState,
    task_id: &str,
    include_closed: bool,
    now: i64,
) -> SubtaskBriefResult {
    let children = load_direct_children(&state.db, task_id);
    let counts = counts_for(&children);
    let alarm = get_subtask_brief_alarm(&state.db, task_id).ok().flatten();

    let mut headline_parts = vec![format!(
        "{} open ({} running, {} waiting)",
        counts.open, counts.running, counts.waiting
    )];
    if counts.completed > 0 || counts.total > 0 {
        headline_parts.push(format!("{} completed", counts.completed));
    }
    if counts.failed > 0 {
        headline_parts.push(format!("{} failed", counts.failed));
    }
    if counts.cancelled > 0 {
        headline_parts.push(format!("{} cancelled", counts.cancelled));
    }

    let headline = if counts.total == 0 {
        "Subtask brief: no subtasks filed yet".to_string()
    } else {
        format!("Subtask brief: {}", headline_parts.join(", "))
    };

    let visible: Vec<&Task> = if include_closed {
        children.iter().collect()
    } else {
        children
            .iter()
            .filter(|c| !is_settled_status(&c.status))
            .collect()
    };

    let mut lines: Vec<String> = if visible.is_empty() {
        vec![if counts.total == 0 {
            "No subtasks.".to_string()
        } else {
            "No open subtasks (pass include_closed: true to see settled subtasks).".to_string()
        }]
    } else {
        visible
            .into_iter()
            .map(|child| format_subtask_line(&state.db, child, now))
            .collect()
    };
    if counts.open > 0 || counts.total == 0 {
        lines.push(String::new());
        lines.push(format_alarm_footer(alarm.as_ref(), now));
    }

    let body = lines.join("\n");
    let reply = format!("{headline}\n{body}");
    SubtaskBriefResult {
        headline,
        body,
        reply,
        counts,
        alarm,
    }
}

/// Notify an armed parent task when one of its subtasks settles.
///
/// - If all subtasks have settled (`open == 0`), atomically disables the alarm. For `delegations`
///   rows, defers to `maybe_report_settled_delegations` so the parent is never double-woken.
/// - If open subtasks remain and `early_on_settle` is enabled, atomically updates
///   `reported_settled_json`, `last_brief_at`, and `next_brief_at` before posting and waking.
pub fn on_subtask_settled_for_brief(state: &RpcState, child_task_id: &str, now: i64) -> bool {
    let Ok(Some(child)) = state.db.get_task(child_task_id) else {
        return false;
    };
    if child.deleted_at.is_some() || !is_settled_status(&child.status) {
        return false;
    }
    let Some(parent_id) = child.parent_task_id.as_deref() else {
        return false;
    };
    let Ok(Some(alarm)) = get_subtask_brief_alarm(&state.db, parent_id) else {
        return false;
    };
    if !alarm.enabled {
        return false;
    }

    let children = load_direct_children(&state.db, parent_id);
    let settled_ids: Vec<String> = children
        .iter()
        .filter(|c| is_settled_status(&c.status))
        .map(|c| c.id.clone())
        .collect();
    let open = children.len().saturating_sub(settled_ids.len());
    let next_reported = merge_reported_settled(&alarm.reported_settled_ids, &settled_ids);
    let next_reported_json =
        serde_json::to_string(&next_reported).unwrap_or_else(|_| "[]".to_string());

    if open == 0 {
        let delegated = matches!(delegation_of_child(&state.db, child_task_id), Ok(Some(_)));
        return finish_watch(state, &alarm, &next_reported_json, delegated, now);
    }

    if !alarm.early_on_settle || alarm.reported_settled_ids.iter().any(|id| id == &child.id) {
        return false;
    }

    let Ok(Some(parent)) = state.db.get_task(&alarm.task_id) else {
        return false;
    };
    if parent.deleted_at.is_some()
        || parent.status == "paused_user"
        || is_settled_status(&parent.status)
    {
        return false;
    }
    let brief = build_subtask_brief(state, &parent.id, true, now);
    let headline = format!(
        "Early subtask brief (t{} {}): {} open, {}",
        child.seq,
        child.status,
        brief.counts.open,
        format_settled_counts_suffix(brief.counts)
    );
    let next_brief_at = if alarm.worker_watch {
        alarm.next_brief_at
    } else {
        next_alarm_at(now, alarm.interval_minutes)
    };
    let previous = serde_json::to_string(&alarm.reported_settled_ids).unwrap_or_default();
    record_watch_brief(
        state,
        &parent.id,
        "delegation.brief",
        &headline,
        &brief.body,
        now,
        |tx| {
            Ok(tx.execute(
                "update delegation_brief_alarms
                set reported_settled_json = ?, last_brief_at = ?, next_brief_at = ?, updated_at = ?
              where task_id = ? and enabled = 1 and updated_at = ? and next_brief_at = ?
                and json(reported_settled_json) = json(?)",
                (
                    &next_reported_json,
                    now,
                    next_brief_at,
                    now,
                    &alarm.task_id,
                    alarm.updated_at,
                    alarm.next_brief_at,
                    &previous,
                ),
            )?)
        },
    )
}

fn finish_watch(
    state: &RpcState,
    alarm: &SubtaskBriefAlarmState,
    reported_json: &str,
    delegated: bool,
    now: i64,
) -> bool {
    let disarm = |tx: &Connection| -> Result<usize, DbError> {
        Ok(tx.execute(
            "update delegation_brief_alarms set enabled = 0, reported_settled_json = ?, updated_at = ?
             where task_id = ? and enabled = 1 and updated_at = ?",
            (reported_json, now, &alarm.task_id, alarm.updated_at),
        )?)
    };
    let Ok(Some(parent)) = state.db.get_task(&alarm.task_id) else {
        return false;
    };
    if (delegated && !alarm.worker_watch)
        || parent.deleted_at.is_some()
        || parent.status == "paused_user"
        || is_settled_status(&parent.status)
    {
        if state.db.write(|tx| disarm(tx)).unwrap_or(0) > 0 {
            let out = crate::rpc::tasks::task_to_json(state, &parent);
            state.broadcast(&json!({ "type": "task.changed", "task": out }));
        }
        return false;
    }
    let brief = build_subtask_brief(state, &parent.id, true, now);
    let event = if delegated {
        "delegation.settled"
    } else {
        "delegation.brief"
    };
    let headline = format!(
        "Final subtask brief: {}",
        format_settled_counts_suffix(brief.counts)
    );
    let detail = format!("{}\n\nUse task_read for details. Review completed branches and integrate the work you want before landing.", brief.body);
    record_watch_brief(state, &parent.id, event, &headline, &detail, now, disarm)
}

#[allow(clippy::too_many_arguments)]
fn record_watch_brief(
    state: &RpcState,
    parent_id: &str,
    event: &str,
    headline: &str,
    detail: &str,
    now: i64,
    update_alarm: impl FnOnce(&Connection) -> Result<usize, DbError>,
) -> bool {
    let Ok(Some(msg_id)) = state.db.write(|tx| {
        if update_alarm(tx)? == 0 {
            return Ok(None);
        }
        append_task_message_in(
            tx,
            parent_id,
            "system",
            headline,
            None,
            Some(event),
            Some(detail),
            false,
            now,
        )
        .map(Some)
    }) else {
        return false;
    };
    crate::rpc::tasks::anchor_thread_message(state, parent_id, msg_id);
    let live_text = format!("{headline}\n{detail}");
    crate::runtime::delegation::wake_parent_for_delegation_message(
        state, parent_id, msg_id, &live_text, now,
    );
    true
}

/// Alert once per quiet streak. Use transcript activity and task state changes as evidence.
fn report_stalled_children(
    state: &RpcState,
    alarm: &SubtaskBriefAlarmState,
    children: &[Task],
    now: i64,
) -> bool {
    const STALL_MS: i64 = 60 * 60_000;
    let mut latest = BTreeMap::new();
    let mut newly_stalled = Vec::new();
    for child in children
        .iter()
        .filter(|child| !is_settled_status(&child.status))
    {
        let activity = state
            .sessions
            .peephole
            .last_activity_at(&child.id)
            .unwrap_or(child.updated_at)
            .max(child.updated_at)
            .max(
                alarm
                    .stalled_children
                    .get(&child.id)
                    .copied()
                    .unwrap_or_default(),
            );
        if now.saturating_sub(activity) < STALL_MS {
            continue;
        }
        latest.insert(child.id.clone(), activity);
        if alarm.stalled_children.get(&child.id) != Some(&activity) {
            newly_stalled.push(format!(
                "t{} ({}, {}m without activity)",
                child.seq,
                child.status,
                (now - activity) / 60_000
            ));
        }
    }
    if latest == alarm.stalled_children {
        return false;
    }
    let encoded = serde_json::to_string(&latest).unwrap_or_default();
    let previous = serde_json::to_string(&alarm.stalled_children).unwrap_or_default();
    let record_streaks = |tx: &Connection| -> Result<usize, DbError> {
        Ok(tx.execute(
            "update delegation_brief_alarms set stalled_children_json = ?
             where task_id = ? and enabled = 1 and json(stalled_children_json) = json(?)",
            (&encoded, &alarm.task_id, &previous),
        )?)
    };
    if newly_stalled.is_empty() {
        let _ = state.db.write(|tx| record_streaks(tx));
        return false;
    }
    let headline = format!("Possible subtask stall: {}", newly_stalled.join(", "));
    let brief = build_subtask_brief(state, &alarm.task_id, true, now);
    record_watch_brief(
        state,
        &alarm.task_id,
        "delegation.brief",
        &headline,
        &brief.body,
        now,
        record_streaks,
    )
}

/// Zero-token periodic sweep called on the scheduler tick.
///
/// Fires due periodic briefs, disables alarms for settled/childless parents, and recovers
/// missed early/final settle wakeups (e.g. after a restart or upgrade).
pub fn check_subtask_brief_alarms(state: &RpcState, now: i64) -> usize {
    let enabled_alarms: Vec<SubtaskBriefAlarmState> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select task_id, enabled, interval_minutes, early_on_settle,
                        last_brief_at, next_brief_at, reported_settled_json,
                        created_at, updated_at, worker_watch, stalled_children_json
                   from delegation_brief_alarms
                  where enabled = 1",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(read_alarm(r)?);
            }
            Ok(out)
        })
        .unwrap_or_default();

    let mut fired = 0usize;
    for alarm in enabled_alarms {
        let parent = state.db.get_task(&alarm.task_id).ok().flatten();
        let Some(parent) = parent.filter(|p| p.deleted_at.is_none() && !is_settled_status(&p.status))
        else {
            let _ = state.db.write(|tx| {
                tx.execute(
                    "update delegation_brief_alarms set enabled = 0, updated_at = ?
                      where task_id = ? and enabled = 1",
                    (now, &alarm.task_id),
                )?;
                Ok(())
            });
            continue;
        };

        let children = load_direct_children(&state.db, &parent.id);
        let open = children
            .iter()
            .filter(|c| !is_settled_status(&c.status))
            .count();
        let unreported_settled: Vec<&Task> = children
            .iter()
            .filter(|c| {
                is_settled_status(&c.status)
                    && !alarm.reported_settled_ids.iter().any(|id| id == &c.id)
            })
            .collect();

        if open == 0 {
            if alarm.worker_watch {
                let ids: Vec<&str> = children.iter().map(|c| c.id.as_str()).collect();
                let reported = serde_json::to_string(&ids).unwrap_or_default();
                let delegated = children
                    .iter()
                    .any(|c| matches!(delegation_of_child(&state.db, &c.id), Ok(Some(_))));
                if finish_watch(state, &alarm, &reported, delegated, now) {
                    fired += 1;
                }
            } else if let Some(child) = unreported_settled
                .iter()
                .rev()
                .find(|c| !matches!(delegation_of_child(&state.db, &c.id), Ok(Some(_))))
            {
                if on_subtask_settled_for_brief(state, &child.id, now) {
                    fired += 1;
                }
            } else if !children.is_empty() || alarm.next_brief_at <= now {
                let changed = state
                    .db
                    .write(|tx| {
                        Ok(tx.execute(
                            "update delegation_brief_alarms set enabled = 0, updated_at = ?
                              where task_id = ? and enabled = 1",
                            (now, &alarm.task_id),
                        )?)
                    })
                    .unwrap_or(0);
                if changed > 0 {
                    let out = crate::rpc::tasks::task_to_json(state, &parent);
                    state.broadcast(&json!({ "type": "task.changed", "task": out }));
                }
            }
            continue;
        }

        if alarm.worker_watch
            && parent.status != "paused_user"
            && report_stalled_children(state, &alarm, &children, now)
        {
            fired += 1;
        }
        if alarm.next_brief_at <= now {
            let next_brief_at = next_alarm_at(now, alarm.interval_minutes);
            let advance_timer = |tx: &Connection| -> Result<usize, DbError> {
                Ok(tx.execute(
                    "update delegation_brief_alarms
                        set last_brief_at = ?, next_brief_at = ?, updated_at = ?
                      where task_id = ? and enabled = 1 and next_brief_at = ?",
                    (now, next_brief_at, now, &alarm.task_id, alarm.next_brief_at),
                )?)
            };
            if parent.status == "paused_user" {
                let _ = state.db.write(|tx| advance_timer(tx));
                continue;
            }
            let brief = build_subtask_brief(state, &parent.id, true, now);
            if record_watch_brief(
                state,
                &parent.id,
                "delegation.brief",
                &brief.headline,
                &brief.body,
                now,
                advance_timer,
            ) {
                fired += 1;
            }
        } else if alarm.early_on_settle {
            if let Some(child) = unreported_settled.last() {
                if on_subtask_settled_for_brief(state, &child.id, now) {
                    fired += 1;
                }
            }
        }
    }

    fired
}
