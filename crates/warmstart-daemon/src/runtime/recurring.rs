//! Zero-token recurring task scheduler and spawner.
//!
//! Runs inside the daemon scheduler tick (`scheduler_loop.rs`) without spending tokens.
//! Uses compare-and-set on `next_run_at` before spawning so concurrent ticks can never
//! double-fire the same occurrence.

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_core::recurrence::{
    describe_schedule, next_occurrence, MissedPolicy, OverlapPolicy, RecurrenceSchedule,
};
use warmstart_db::{NewRecurringTask, RecurringTask, Task};
use warmstart_protocol::TaskStatus;
use warmstart_workflow::lifecycle::{
    admit, append_task_message, create_task, TaskCreateInput,
};

use crate::rpc::RpcState;

/// Grace window for `missed_policy = 'skip'`: occurrences overdue by more than this are skipped.
pub const MISSED_GRACE_MS: i64 = 15 * 60_000;

/// Current daemon local UTC offset in minutes.
pub fn local_offset_minutes() -> i32 {
    chrono::Local::now().offset().local_minus_utc() / 60
}

/// Convert a [`RecurringTask`] DB row to its wire JSON representation.
pub fn recurring_to_json(state: &RpcState, rec: &RecurringTask) -> Value {
    let schedule_val: Value =
        serde_json::from_str(&rec.schedule_json).unwrap_or(Value::Null);
    let schedule_label = serde_json::from_str::<RecurrenceSchedule>(&rec.schedule_json)
        .map(|s| describe_schedule(&s, &rec.timezone))
        .unwrap_or_else(|_| rec.schedule_json.clone());
    let constraints: Value =
        serde_json::from_str(&rec.constraints_json).unwrap_or_else(|_| json!({}));
    let mandate: Value =
        serde_json::from_str(&rec.mandate_json).unwrap_or_else(|_| json!({}));
    let budget: Value =
        serde_json::from_str(&rec.budget_json).unwrap_or_else(|_| json!({}));
    let created_by: Value =
        serde_json::from_str(&rec.created_by_json).unwrap_or_else(|_| json!({"kind":"human"}));

    let last_task_seq: Option<i64> = rec.last_task_id.as_deref().and_then(|tid| {
        state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare_cached("select seq from tasks where id = ?")?;
                let mut rows = stmt.query([tid])?;
                match rows.next()? {
                    Some(r) => Ok(Some(r.get::<_, i64>(0)?)),
                    None => Ok(None),
                }
            })
            .ok()
            .flatten()
    });

    json!({
        "id": rec.id,
        "seq": rec.seq,
        "title": rec.title,
        "prompt": rec.prompt,
        "projectId": rec.project_id,
        "kind": rec.kind,
        "priority": rec.priority,
        "finishPolicy": rec.finish_policy,
        "workspaceMode": rec.workspace_mode,
        "constraints": constraints,
        "mandate": mandate,
        "budget": budget,
        "schedule": schedule_val,
        "scheduleLabel": schedule_label,
        "timezone": rec.timezone,
        "enabled": rec.enabled,
        "overlapPolicy": rec.overlap_policy,
        "missedPolicy": rec.missed_policy,
        "nextRunAt": rec.next_run_at,
        "lastRunAt": rec.last_run_at,
        "lastTaskId": rec.last_task_id,
        "lastTaskSeq": last_task_seq,
        "lastStatus": rec.last_status,
        "lastNote": rec.last_note,
        "runCount": rec.run_count,
        "maxRuns": rec.max_runs,
        "createdBy": created_by,
        "createdAt": rec.created_at,
        "updatedAt": rec.updated_at,
        "deletedAt": rec.deleted_at,
    })
}

pub fn broadcast_recurring_changed(state: &RpcState, rec: &RecurringTask) {
    let payload = recurring_to_json(state, rec);
    state.broadcast(&json!({ "type": "recurring.changed", "recurring": payload }));
}

/// Parameters for creating a new recurring task row.
pub struct CreateRecurringInput {
    pub title: String,
    pub prompt: String,
    pub project_id: Option<String>,
    pub kind: String,
    pub priority: String,
    pub finish_policy: String,
    pub workspace_mode: String,
    pub constraints_json: String,
    pub mandate_json: String,
    pub budget_json: String,
    pub schedule: RecurrenceSchedule,
    pub timezone: String,
    pub enabled: bool,
    pub overlap_policy: OverlapPolicy,
    pub missed_policy: MissedPolicy,
    pub max_runs: Option<i64>,
    pub created_by_json: String,
}

/// Insert a validated [`RecurringTask`] and broadcast `recurring.changed`.
pub fn create_recurring_task(
    state: &RpcState,
    input: CreateRecurringInput,
    now: i64,
) -> Result<RecurringTask, String> {
    let next_run_at = if input.enabled {
        Some(next_occurrence(
            &input.schedule,
            now,
            &input.timezone,
            local_offset_minutes(),
        )?)
    } else {
        None
    };
    let schedule_json = serde_json::to_string(&input.schedule).map_err(|e| e.to_string())?;
    let seq = state.db.next_recurring_seq().map_err(|e| e.to_string())?;
    let id = format!("rec-{}", Uuid::new_v4().simple());

    let mut rec = state
        .db
        .insert_recurring_task(&NewRecurringTask {
            id,
            seq,
            title: input.title,
            prompt: input.prompt,
            schedule_json,
            created_at: now,
            updated_at: now,
            project_id: input.project_id,
            next_run_at,
        })
        .map_err(|e| e.to_string())?;

    rec.kind = input.kind;
    rec.priority = input.priority;
    rec.finish_policy = input.finish_policy;
    rec.workspace_mode = input.workspace_mode;
    rec.constraints_json = input.constraints_json;
    rec.mandate_json = input.mandate_json;
    rec.budget_json = input.budget_json;
    rec.timezone = input.timezone;
    rec.enabled = input.enabled;
    rec.overlap_policy = input.overlap_policy.as_str().to_string();
    rec.missed_policy = input.missed_policy.as_str().to_string();
    rec.max_runs = input.max_runs;
    rec.created_by_json = input.created_by_json;
    rec.updated_at = now;
    state
        .db
        .update_recurring_task(&rec)
        .map_err(|e| e.to_string())?;

    broadcast_recurring_changed(state, &rec);
    Ok(rec)
}

/// Spawn one concrete `Task` from `rec`, update recurrence bookkeeping, and broadcast events.
pub fn spawn_from_recurring(
    state: &RpcState,
    rec: &RecurringTask,
    now: i64,
    manual: bool,
) -> Result<(RecurringTask, Task), String> {
    let origin_kind = serde_json::from_str::<Value>(&rec.created_by_json)
        .ok()
        .and_then(|v| v.get("kind").and_then(Value::as_str).map(ToOwned::to_owned))
        .unwrap_or_else(|| "human".to_string());

    let task = create_task(
        &state.db,
        TaskCreateInput {
            title: rec.title.clone(),
            project_id: rec.project_id.clone(),
            kind: rec.kind.clone(),
            priority: rec.priority.clone(),
            lineage_depth: 0,
            mandate_json: rec.mandate_json.clone(),
            budget_json: rec.budget_json.clone(),
            created_by_json: json!({
                "kind": "recurring",
                "recurringTaskId": rec.id,
                "recurringSeq": rec.seq,
                "manual": manual,
                "origin": origin_kind,
            })
            .to_string(),
            constraints_json: rec.constraints_json.clone(),
            finish_policy: rec.finish_policy.clone(),
            status: Some(TaskStatus::Ready),
            ..Default::default()
        },
        now,
    )
    .map_err(|e| e.to_string())?;

    // Persist workspace_mode and recurring_task_id on the spawned task.
    let mut task = task;
    task.workspace_mode = rec.workspace_mode.clone();
    task.recurring_task_id = Some(rec.id.clone());
    task.updated_at = now;
    state.db.update_task(&task).map_err(|e| e.to_string())?;

    let initial_text = if rec.prompt.trim().is_empty() {
        task.title.as_str()
    } else {
        rec.prompt.as_str()
    };
    let msg_id = append_task_message(
        &state.db,
        &task.id,
        "human",
        initial_text,
        None,
        None,
        None,
        now,
    )
    .map_err(|e| e.to_string())?;
    crate::rpc::tasks::anchor_thread_message(state, &task.id, msg_id);
    let _ = admit(&state.db, &task.id, now);

    let fresh_task = state
        .db
        .get_task(&task.id)
        .map_err(|e| e.to_string())?
        .unwrap_or(task);

    // Update recurring task state.
    let mut updated_rec = state
        .db
        .get_recurring_task(&rec.id)
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| rec.clone());
    updated_rec.last_run_at = Some(now);
    updated_rec.last_task_id = Some(fresh_task.id.clone());
    updated_rec.last_status = Some("spawned".to_string());
    updated_rec.run_count = updated_rec.run_count.saturating_add(1);
    let mut note = if manual {
        format!("Manually spawned t{}", fresh_task.seq)
    } else {
        format!("Spawned t{}", fresh_task.seq)
    };
    if let Some(max) = updated_rec.max_runs {
        if updated_rec.run_count >= max {
            updated_rec.enabled = false;
            updated_rec.next_run_at = None;
            note.push_str(&format!(" (reached maxRuns {max})"));
        }
    }
    if updated_rec.enabled && updated_rec.next_run_at.is_none() {
        if let Ok(schedule) = serde_json::from_str::<RecurrenceSchedule>(&updated_rec.schedule_json)
        {
            updated_rec.next_run_at =
                next_occurrence(&schedule, now, &updated_rec.timezone, local_offset_minutes()).ok();
        }
    }
    updated_rec.last_note = Some(note);
    updated_rec.updated_at = now;
    state
        .db
        .update_recurring_task(&updated_rec)
        .map_err(|e| e.to_string())?;

    let task_json = crate::rpc::tasks::task_to_json(state, &fresh_task);
    state.broadcast(&json!({ "type": "task.changed", "task": task_json }));
    broadcast_recurring_changed(state, &updated_rec);
    state.nudge_scheduler();
    Ok((updated_rec, fresh_task))
}

fn active_last_task_info(state: &RpcState, last_task_id: Option<&str>) -> Option<(i64, String)> {
    let tid = last_task_id?;
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare_cached(
                "select seq, status from tasks where id = ? and deleted_at is null limit 1",
            )?;
            let mut rows = stmt.query([tid])?;
            match rows.next()? {
                Some(r) => {
                    let seq: i64 = r.get(0)?;
                    let status: String = r.get(1)?;
                    if matches!(status.as_str(), "completed" | "failed" | "cancelled") {
                        Ok(None)
                    } else {
                        Ok(Some((seq, status)))
                    }
                }
                None => Ok(None),
            }
        })
        .ok()
        .flatten()
}

fn project_is_unavailable(state: &RpcState, project_id: Option<&str>) -> bool {
    let Some(pid) = project_id else {
        return false;
    };
    match state.db.get_project(pid) {
        Ok(Some(p)) => p.deleted_at.is_some() || p.archived_at.is_some(),
        Ok(None) => true,
        Err(_) => false,
    }
}

/// Zero-token sweep called from `scheduler_loop`: spawns any due recurring tasks once.
pub fn fire_due_recurring_tasks(state: &RpcState, now: i64) -> Result<usize, String> {
    let due = state
        .db
        .list_due_recurring_tasks(now)
        .map_err(|e| e.to_string())?;
    if due.is_empty() {
        return Ok(0);
    }

    let offset = local_offset_minutes();
    let mut fired = 0usize;

    for rec in due {
        let Some(due_at) = rec.next_run_at else {
            continue;
        };
        if due_at > now {
            continue;
        }

        if rec.max_runs.is_some_and(|m| rec.run_count >= m) {
            let mut disabled = rec.clone();
            disabled.enabled = false;
            disabled.next_run_at = None;
            disabled.last_status = Some("completed".to_string());
            disabled.last_note = Some(format!(
                "Reached maxRuns ({})",
                rec.max_runs.unwrap_or(rec.run_count)
            ));
            disabled.updated_at = now;
            let _ = state.db.update_recurring_task(&disabled);
            broadcast_recurring_changed(state, &disabled);
            continue;
        }

        let schedule = match serde_json::from_str::<RecurrenceSchedule>(&rec.schedule_json) {
            Ok(s) => s,
            Err(err) => {
                let mut broken = rec.clone();
                broken.enabled = false;
                broken.next_run_at = None;
                broken.last_status = Some("error".to_string());
                broken.last_note = Some(format!("Invalid schedule: {err}"));
                broken.updated_at = now;
                let _ = state.db.update_recurring_task(&broken);
                broadcast_recurring_changed(state, &broken);
                continue;
            }
        };

        let next_after = match next_occurrence(&schedule, now, &rec.timezone, offset) {
            Ok(ts) => ts,
            Err(err) => {
                let mut broken = rec.clone();
                broken.enabled = false;
                broken.next_run_at = None;
                broken.last_status = Some("error".to_string());
                broken.last_note = Some(format!("Could not compute next run: {err}"));
                broken.updated_at = now;
                let _ = state.db.update_recurring_task(&broken);
                broadcast_recurring_changed(state, &broken);
                continue;
            }
        };

        // Atomic CAS on next_run_at prevents double-firing under concurrent ticks.
        let claimed = state
            .db
            .write(|tx| {
                let changed = tx.execute(
                    "update recurring_tasks
                        set next_run_at = ?, updated_at = ?
                      where id = ? and enabled = 1 and deleted_at is null and next_run_at = ?",
                    (next_after, now, &rec.id, due_at),
                )?;
                Ok(changed == 1)
            })
            .map_err(|e| e.to_string())?;
        if !claimed {
            continue;
        }

        let skip_reason = if project_is_unavailable(state, rec.project_id.as_deref()) {
            Some(("skipped_project", "Project is archived or deleted".to_string()))
        } else if rec.missed_policy == "skip" && now.saturating_sub(due_at) > MISSED_GRACE_MS {
            Some((
                "skipped_missed",
                "Missed occurrence outside 15-minute grace window".to_string(),
            ))
        } else if rec.overlap_policy == "skip_if_active" {
            active_last_task_info(state, rec.last_task_id.as_deref()).map(|(seq, status)| {
                (
                    "skipped_active",
                    format!("Previous task t{seq} is still {status}"),
                )
            })
        } else {
            None
        };

        if let Some((status, note)) = skip_reason {
            if let Ok(Some(mut fresh)) = state.db.get_recurring_task(&rec.id) {
                fresh.last_status = Some(status.to_string());
                fresh.last_note = Some(note);
                fresh.updated_at = now;
                let _ = state.db.update_recurring_task(&fresh);
                broadcast_recurring_changed(state, &fresh);
            }
            continue;
        }

        let mut fresh_rec = state
            .db
            .get_recurring_task(&rec.id)
            .map_err(|e| e.to_string())?
            .unwrap_or(rec);
        fresh_rec.next_run_at = Some(next_after);
        match spawn_from_recurring(state, &fresh_rec, now, false) {
            Ok(_) => fired += 1,
            Err(err) => {
                fresh_rec.last_status = Some("error".to_string());
                fresh_rec.last_note = Some(format!("Spawn failed: {err}"));
                fresh_rec.updated_at = now;
                let _ = state.db.update_recurring_task(&fresh_rec);
                broadcast_recurring_changed(state, &fresh_rec);
            }
        }
    }

    Ok(fired)
}
