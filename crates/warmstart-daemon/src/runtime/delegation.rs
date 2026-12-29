//! Delegation lifecycle helpers: `/delegate` request detection and single-fire
//! `delegation.settled` wakeups.
//!
//! Mirrors `pendingDelegateRequest` and `reportDelegationIfSettled` in `src/daemon/delegation.ts`.

use serde_json::json;
use warmstart_adapters::capabilities::{PromptDuringTurn, StreamPrompts};
use warmstart_protocol::TaskStatus;
use warmstart_workflow::lifecycle::{
    admit, append_task_message, mark_messages_delivered, set_status, unmet_prerequisites,
    StatusExtra,
};
use warmstart_workflow::questions::open_questions;
use warmstart_workflow::split::{delegation_of_child, report_delegation_if_settled};

use crate::rpc::tasks::task_to_json;
use crate::rpc::RpcState;
use crate::runtime::subtask_brief::is_settled_status;

/// Returns `true` when the parent task's latest human message was sent with `/delegate`
/// (`event = 'command.delegate'`) and no delegation has been filed since that message.
pub fn pending_delegate_request(state: &RpcState, parent_task_id: &str) -> bool {
    let last_cmd_ts: Option<i64> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select event, ts from task_messages
                  where task_id = ? and role = 'human'
                  order by coalesce(sort_order, id) desc, id desc
                  limit 1",
            )?;
            let mut rows = stmt.query((parent_task_id,))?;
            match rows.next()? {
                Some(row) => {
                    let ev: Option<String> = row.get(0)?;
                    let ts: i64 = row.get(1)?;
                    if ev.as_deref() == Some("command.delegate") {
                        Ok(Some(ts))
                    } else {
                        Ok(None)
                    }
                }
                None => Ok(None),
            }
        })
        .ok()
        .flatten();
    let Some(cmd_ts) = last_cmd_ts else {
        return false;
    };

    let last_del_ts: i64 = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select coalesce(max(created_at), 0) from delegations where task_id = ?",
            )?;
            let mut rows = stmt.query((parent_task_id,))?;
            match rows.next()? {
                Some(row) => Ok(row.get::<_, i64>(0)?),
                None => Ok(0),
            }
        })
        .unwrap_or(0);

    cmd_ts >= last_del_ts
}

fn child_settlement_note(state: &RpcState, child_id: &str) -> Option<String> {
    let msg: Option<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select text from task_messages
                  where task_id = ? and role = 'agent' and event = 'task_complete'
                  order by id desc
                  limit 1",
            )?;
            let mut rows = stmt.query((child_id,))?;
            match rows.next()? {
                Some(row) => Ok(Some(row.get::<_, String>(0)?)),
                None => Ok(None),
            }
        })
        .ok()
        .flatten();
    if let Some(m) = msg.filter(|s| !s.trim().is_empty()) {
        return Some(m);
    }
    state
        .db
        .get_task(child_id)
        .ok()
        .flatten()
        .and_then(|t| t.hold_reason)
        .filter(|s| !s.trim().is_empty())
}

fn has_open_run(state: &RpcState, task_id: &str) -> bool {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select 1 from runs where task_id = ? and ended_at is null limit 1",
            )?;
            let mut rows = stmt.query((task_id,))?;
            Ok(rows.next()?.is_some())
        })
        .unwrap_or(false)
}

/// Returns `true` when `task_id` has an undelivered `delegation.settled` or `delegation.brief`
/// system message waiting to reach its agent.
pub fn has_undelivered_delegation_wake(state: &RpcState, task_id: &str) -> bool {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select 1 from task_messages
                  where task_id = ?
                    and role = 'system'
                    and event in ('delegation.settled', 'delegation.brief')
                    and delivered_at is null
                  limit 1",
            )?;
            let mut rows = stmt.query((task_id,))?;
            Ok(rows.next()?.is_some())
        })
        .unwrap_or(false)
}

/// Unified task-settlement hook called whenever a task transitions into `completed`, `failed`,
/// or `cancelled`. Fires both `delegation.settled` (for `task_split` waves) and
/// `delegation.brief` (for armed `subtask_brief_alarm` parents).
pub fn on_task_settled(state: &RpcState, task_id: &str, now: i64) {
    maybe_report_settled_delegations(state, task_id, now);
    let _ = crate::runtime::subtask_brief::on_subtask_settled_for_brief(state, task_id, now);
}

/// Deliver or wake a parent task for an already-appended `delegation.settled` or
/// `delegation.brief` system message.
pub(crate) fn wake_parent_for_delegation_message(
    state: &RpcState,
    parent_task_id: &str,
    msg_id: i64,
    live_text: &str,
    now: i64,
) {
    let Ok(Some(parent)) = state.db.get_task(parent_task_id) else {
        return;
    };
    if parent.deleted_at.is_some() {
        return;
    }

    if parent.status == "paused_user" || is_settled_status(&parent.status) {
        let out = task_to_json(state, &parent);
        state.broadcast(&json!({ "type": "task.changed", "task": out }));
        return;
    }

    if matches!(parent.status.as_str(), "running" | "assigned") || has_open_run(state, &parent.id) {
        let live = (parent.status != "waiting_workers")
            .then(|| crate::rpc::tasks::latest_open_run_and_session(state, &parent.id))
            .flatten();
        if let Some(live) = live {
            if let Ok(ad) = state.adapters.get(&live.adapter_id) {
                let caps = &ad.info().capabilities;
                if caps.stream_prompts.value == StreamPrompts::Conversation
                    && caps.prompt_during_turn.value != PromptDuringTurn::Queued
                {
                    let encoded = format!("{}\n", ad.encode_stream_prompt(live_text, &[]));
                    if state
                        .sessions
                        .write_input(&live.session_id, encoded.as_bytes())
                        .is_ok()
                    {
                        if let Ok(anchored) =
                            mark_messages_delivered(&state.db, &[msg_id], now)
                        {
                            for (tid, mid) in anchored {
                                crate::rpc::tasks::anchor_thread_message(state, &tid, mid);
                            }
                        }
                    }
                }
            }
        }
        let out = task_to_json(state, &parent);
        state.broadcast(&json!({ "type": "task.changed", "task": out }));
        return;
    }

    if matches!(
        parent.status.as_str(),
        "awaiting_human" | "blocked" | "waiting_workers" | "idle"
    ) {
        if parent.status == "awaiting_human"
            && (!open_questions(&state.db, Some(&parent.id))
                .unwrap_or_default()
                .is_empty()
                || crate::runtime::subtask_brief::get_subtask_brief_alarm(&state.db, &parent.id)
                    .ok()
                    .flatten()
                    .is_some_and(|alarm| alarm.worker_watch))
        {
            let out = task_to_json(state, &parent);
            state.broadcast(&json!({ "type": "task.changed", "task": out }));
            return;
        }
        if parent.status == "blocked"
            && !unmet_prerequisites(&state.db, &parent.id)
                .unwrap_or_default()
                .is_empty()
        {
            let out = task_to_json(state, &parent);
            state.broadcast(&json!({ "type": "task.changed", "task": out }));
            return;
        }
        crate::runtime::turn_handler::close_ended_sessions_for_task(state, &parent.id, now);
        if parent.not_before.is_some() {
            let _ = state.db.write(|tx| {
                tx.execute(
                    "update tasks set not_before = null where id = ?",
                    (&parent.id,),
                )?;
                Ok(())
            });
        }
        if set_status(
            &state.db,
            &parent.id,
            TaskStatus::Ready,
            StatusExtra {
                assignee: Some(None),
                hold_reason: Some(None),
                hold_until: Some(None),
                ..Default::default()
            },
            now,
        )
        .is_ok()
        {
            let _ = admit(&state.db, &parent.id, now);
            if let Ok(Some(fresh)) = state.db.get_task(&parent.id) {
                let out = task_to_json(state, &fresh);
                state.broadcast(&json!({ "type": "task.changed", "task": out }));
                if fresh.status == "ready" {
                    state.nudge_scheduler();
                }
            }
            return;
        }
    }

    let out = task_to_json(state, &parent);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
}

/// If `child_task_id` belongs to a delegation whose children are now all settled, atomically mark
/// that delegation reported, append a `delegation.settled` system message to the parent, and wake
/// the parent if it is resting `blocked` or `awaiting_human` with no open run.
pub fn maybe_report_settled_delegations(state: &RpcState, child_task_id: &str, now: i64) {
    let Ok(Some(delegation)) = delegation_of_child(&state.db, child_task_id) else {
        return;
    };
    let Ok(Some(status)) = report_delegation_if_settled(&state.db, &delegation.id, now) else {
        return;
    };
    let Ok(Some(parent)) = state.db.get_task(&delegation.task_id) else {
        return;
    };
    if parent.deleted_at.is_some()
        || crate::runtime::subtask_brief::get_subtask_brief_alarm(&state.db, &parent.id)
            .ok()
            .flatten()
            .is_some_and(|alarm| alarm.worker_watch)
    {
        return;
    }

    let mut lines = Vec::with_capacity(status.children.len());
    for child in &status.children {
        let branch = state
            .db
            .get_task(&child.id)
            .ok()
            .flatten()
            .and_then(|t| t.branch)
            .filter(|s| !s.trim().is_empty());
        let branch_part = branch
            .as_deref()
            .map(|b| format!(" (`{b}`)"))
            .unwrap_or_default();
        let note_part = child_settlement_note(state, &child.id)
            .map(|n| {
                let single_line = n.lines().next().unwrap_or("").trim().to_string();
                let mut chars = single_line.chars();
                let truncated: String = chars.by_ref().take(180).collect();
                if chars.next().is_some() {
                    format!(" — {truncated}…")
                } else if !truncated.is_empty() {
                    format!(" — {truncated}")
                } else {
                    String::new()
                }
            })
            .unwrap_or_default();
        lines.push(format!(
            "- t{} [{:?}]{branch_part}: {}{note_part}",
            child.seq, child.status, child.title
        ));
    }

    let headline = format!(
        "Delegation settled ({} completed, {} failed, {} cancelled)",
        status.completed, status.failed, status.cancelled
    );
    let detail = format!(
        "{}\n\nReview each completed branch and merge what you want into your branch (e.g. `git merge <branch>` or `jj rebase`/`jj new` as appropriate), run checks, and pass `set_aside` for any completed piece you deliberately do not merge before calling `land_work`.",
        lines.join("\n")
    );

    if let Ok(msg_id) = append_task_message(
        &state.db,
        &parent.id,
        "system",
        &headline,
        None,
        Some("delegation.settled"),
        Some(&detail),
        now,
    ) {
        crate::rpc::tasks::anchor_thread_message(state, &parent.id, msg_id);
        let live_text = format!("{headline}\n{detail}");
        wake_parent_for_delegation_message(state, &parent.id, msg_id, &live_text, now);
    }
}
