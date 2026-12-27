//! Turn-end handling, stream usage/cost persistence, completion invariant, and follow-up flush.
//!
//! Mirrors `src/daemon/turnend.ts` and stream accumulation in `src/daemon/scheduler.ts`:
//! - `task_complete` (`agent.complete`) is the **sole** completion signal for a work task; a clean
//!   process exit (`exit_code == Some(0)`) without it NEVER marks a work task `completed`.
//! - Pricing always delegates to [`warmstart_cost::CostModelCatalog`] — never inline arithmetic.
//!   Unpriced or unknown models stay explicitly `list_usd = None`.
//! - No direct `rusqlite` imports; all DB access goes through `state.db.read`/`write` and
//!   `warmstart_workflow`.

use std::collections::HashMap;

use serde_json::{json, Value};
use warmstart_cost::{CostModelCatalog, PriceVerdict, RunUsage};
use warmstart_protocol::TaskStatus;
use warmstart_runner::RunnerEvent;
use warmstart_workflow::lifecycle::{append_task_message, set_status, StatusExtra};
use warmstart_workflow::questions::{
    get_question, open_questions, open_questions_for_session, park_question,
};

use crate::rpc::tasks::task_to_json;
use crate::rpc::RpcState;
use crate::runtime::RuntimeTracker;

const MAX_CLOSING_REPLY_BYTES: usize = 8_000;

/// Per-session stream usage, error status, model, and closing assistant text accumulator.
#[derive(Debug, Clone, Default)]
pub struct TurnAccumulator {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub is_error: bool,
    pub result_seen: bool,
    pub closing_reply: String,
    pub model: Option<String>,
}

/// Outcome returned by [`handle_runner_event`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnOutcome {
    Ignored,
    Updated,
    Parked { task_id: String, status: String },
    Requeued { task_id: String },
    NeedsAutoLand { task_id: String },
}

/// In-memory map of per-session [`TurnAccumulator`] state.
#[derive(Debug, Default)]
pub struct TurnTracker {
    sessions: HashMap<String, TurnAccumulator>,
}

impl TurnTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, session_id: &str) -> Option<&TurnAccumulator> {
        self.sessions.get(session_id)
    }

    pub fn entry(&mut self, session_id: &str) -> &mut TurnAccumulator {
        self.sessions.entry(session_id.to_string()).or_default()
    }

    pub fn take(&mut self, session_id: &str) -> Option<TurnAccumulator> {
        self.sessions.remove(session_id)
    }

    pub fn clear(&mut self) {
        self.sessions.clear();
    }

    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }
}

struct SessionRow {
    adapter_id: String,
    model: Option<String>,
}

struct RunRow {
    id: String,
    task_id: Option<String>,
    model: Option<String>,
    cost_model_id: Option<String>,
    ended_at: Option<i64>,
}

/// Handle one [`RunnerEvent`], accumulating usage/text, enforcing the completion invariant,
/// parking open questions, flushing queued human follow-ups, and releasing trunk/session leases.
pub fn handle_runner_event(
    state: &RpcState,
    tracker: &RuntimeTracker,
    turns: &mut TurnTracker,
    event: &RunnerEvent,
    now: i64,
) -> TurnOutcome {
    match event {
        RunnerEvent::SessionStream { session_id, event } => {
            handle_session_stream(state, turns, session_id, event)
        }
        RunnerEvent::SessionExit {
            session_id,
            exit_code,
            deliberate_close,
        } => handle_session_exit(state, tracker, turns, session_id, *exit_code, *deliberate_close, now),
        _ => TurnOutcome::Ignored,
    }
}

fn handle_session_stream(
    state: &RpcState,
    turns: &mut TurnTracker,
    session_id: &str,
    event: &Value,
) -> TurnOutcome {
    let kind = event
        .get("kind")
        .or_else(|| event.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let acc = turns.entry(session_id);

    if let Some(model) = extract_model(event) {
        acc.model = Some(model);
    }

    let cumulative_usage = kind == "usage"
        && event
            .get("usage")
            .and_then(|u| u.get("input"))
            .is_some();
    if let Some(usage) = extract_usage_delta(event) {
        if cumulative_usage {
            acc.input_tokens = usage.0;
            acc.output_tokens = usage.1;
            acc.cache_read_tokens = usage.2;
            acc.cache_write_tokens = usage.3;
        } else {
            acc.input_tokens = acc.input_tokens.saturating_add(usage.0);
            acc.output_tokens = acc.output_tokens.saturating_add(usage.1);
            acc.cache_read_tokens = acc.cache_read_tokens.saturating_add(usage.2);
            acc.cache_write_tokens = acc.cache_write_tokens.saturating_add(usage.3);
        }
    }

    let is_err = event
        .get("is_error")
        .or_else(|| event.get("isError"))
        .and_then(Value::as_bool)
        == Some(true);
    if is_err {
        acc.is_error = true;
    }

    if matches!(
        kind,
        "text" | "assistant" | "assistant_text" | "message" | "delta" | "assistant_delta"
    ) || (kind == "result" && !is_err)
    {
        if let Some(text) = extract_reply_text(event) {
            update_closing_reply(&mut acc.closing_reply, kind, &text);
        }
    }

    if kind == "result" {
        acc.result_seen = true;
        let snapshot = acc.clone();
        persist_stream_result_usage(state, session_id, &snapshot);
    }

    TurnOutcome::Updated
}

fn handle_session_exit(
    state: &RpcState,
    tracker: &RuntimeTracker,
    turns: &mut TurnTracker,
    session_id: &str,
    exit_code: Option<i32>,
    deliberate_close: bool,
    now: i64,
) -> TurnOutcome {
    let acc = turns.take(session_id).unwrap_or_default();
    let session_row = read_session_row(state, session_id);
    let session_failed = acc.is_error || (!deliberate_close && exit_code.is_some_and(|c| c != 0));
    let session_state = if session_failed { "failed" } else { "closed" };

    // Always close the session row if it exists.
    let _ = state.db.write(|tx| {
        tx.execute(
            "update sessions set state = ?, closed_at = coalesce(closed_at, ?) where id = ?",
            (session_state, now, session_id),
        )?;
        Ok(())
    });

    // Release any open resource claims held directly by this session even if no run row exists.
    release_session_claims(state, session_id, now);

    let Some(run) = latest_run_for_session(state, session_id) else {
        return TurnOutcome::Ignored;
    };
    let run_already_ended = run.ended_at.is_some();
    let Some(task_id) = run.task_id.clone() else {
        return TurnOutcome::Ignored;
    };
    let Ok(Some(task)) = state.db.get_task(&task_id) else {
        return TurnOutcome::Ignored;
    };

    tracker.release_all_trunks_for_task(&task.id);

    let task_already_completed = matches!(task.status.as_str(), "completed" | "landing_queued");
    let run_outcome = if task_already_completed {
        "completed"
    } else if session_failed {
        "failed"
    } else {
        "ended"
    };

    let effective_model = acc
        .model
        .as_deref()
        .or(run.model.as_deref())
        .or_else(|| session_row.as_ref().and_then(|s| s.model.as_deref()));
    let adapter_hint = session_row.as_ref().map(|s| s.adapter_id.as_str());
    let (cost_model_id, list_usd) = resolve_list_price(
        &state.cost_models,
        run.cost_model_id.as_deref(),
        adapter_hint,
        effective_model,
        &acc,
    );

    let _ = state.db.write(|tx| {
        tx.execute(
            "update runs
                set input_tokens = max(input_tokens, ?),
                    output_tokens = max(output_tokens, ?),
                    cache_read_tokens = max(cache_read_tokens, ?),
                    cache_write_tokens = max(cache_write_tokens, ?),
                    model = coalesce(?, model),
                    cost_model_id = coalesce(?, cost_model_id),
                    list_usd = coalesce(?, list_usd),
                    ended_at = coalesce(ended_at, ?),
                    outcome = coalesce(outcome, ?)
              where id = ?",
            (
                acc.input_tokens,
                acc.output_tokens,
                acc.cache_read_tokens,
                acc.cache_write_tokens,
                effective_model,
                cost_model_id.as_deref(),
                list_usd,
                now,
                run_outcome,
                &run.id,
            ),
        )?;
        Ok(())
    });

    // Stamp plan and closing quota snapshot when available (never clobbering existing values).
    if let Ok(Some((worker_id, started_at, plan_id, plan_source, quota_after_json))) =
        state.db.read(|conn| {
            let mut stmt = conn.prepare(
                "select worker_id, started_at, plan_id, plan_source, quota_after_json
                   from runs where id = ?",
            )?;
            let mut rows = stmt.query((&run.id,))?;
            match rows.next()? {
                Some(r) => Ok(Some((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))),
                None => Ok(None),
            }
        })
    {
        if plan_id.is_none() && plan_source.as_deref() != Some("override") {
            crate::pricing::stamp_run_plan(state, &run.id, &[]);
        }
        if quota_after_json.is_none() {
            if let Some(q) = crate::pricing::snapshot_to_run_quota_json(state, &worker_id, now) {
                let sampled_at = q.get("sampledAt").and_then(serde_json::Value::as_i64).unwrap_or(0);
                if sampled_at >= started_at {
                    crate::pricing::set_run_quota(state, &run.id, "after", Some(&q));
                }
            }
        }
    }

    // Post closing assistant reply once for this run when non-empty.
    let closing = acc.closing_reply.trim();
    if !closing.is_empty() && !run_has_agent_message(state, &run.id, closing) {
        let _ = append_task_message(&state.db, &task.id, "agent", closing, Some(&run.id), None, None, now);
    }

    if task_already_completed {
        if task.kind == "work" {
            return TurnOutcome::NeedsAutoLand { task_id: task.id };
        }
        return TurnOutcome::Updated;
    }

    if matches!(task.status.as_str(), "cancelled" | "failed") {
        return TurnOutcome::Updated;
    }

    // Park open questions belonging to this task/run/session and keep the task awaiting_human.
    let mut combined_qs = open_questions(&state.db, Some(&task.id)).unwrap_or_default();
    for q in open_questions_for_session(&state.db, session_id).unwrap_or_default() {
        if !combined_qs.iter().any(|existing| existing.id == q.id) {
            combined_qs.push(q);
        }
    }
    let matching_qs: Vec<_> = combined_qs
        .into_iter()
        .filter(|q| {
            q.session_id == session_id
                || q.run_id.as_deref() == Some(run.id.as_str())
                || q.task_id.as_deref() == Some(task.id.as_str())
        })
        .collect();
    if !matching_qs.is_empty() {
        let mut newly_parked = 0usize;
        for q in &matching_qs {
            if q.parked_at.is_none() {
                let _ = park_question(&state.db, &q.id, now);
                if let Some(tx) = state
                    .question_waiters
                    .lock()
                    .ok()
                    .and_then(|mut w| w.remove(&q.id))
                {
                    let _ = tx.send(json!({ "_void": true }));
                }
                if let Ok(Some(parked)) = get_question(&state.db, &q.id) {
                    state.broadcast(&json!({
                        "type": "question.parked",
                        "question": crate::rpc::workflow::question_record_to_json(&parked),
                    }));
                }
                newly_parked += 1;
            }
        }
        if newly_parked == 0 && task.status == "awaiting_human" {
            return TurnOutcome::Parked {
                task_id: task.id,
                status: "awaiting_human".to_string(),
            };
        }
        let reason = format!(
            "Turn ended with {} unanswered question(s) waiting for your reply.",
            matching_qs.len()
        );
        let _ = append_task_message(
            &state.db,
            &task.id,
            "system",
            &reason,
            Some(&run.id),
            None,
            None,
            now,
        );
        return park_task(state, &task.id, TaskStatus::AwaitingHuman, reason, now);
    }

    // If a helper call (`deferQuestion` / `agent.awaitHuman`) already ended this run, do not
    // clobber the task status or hold_reason (the operator may even have answered and requeued it).
    if run_already_ended {
        if task.status == "awaiting_human" {
            return TurnOutcome::Parked {
                task_id: task.id,
                status: "awaiting_human".to_string(),
            };
        }
        return TurnOutcome::Updated;
    }

    // Requeue when the human left queued follow-up messages while the turn was running.
    let queued_count = count_queued_followups(state, &task.id);
    if queued_count > 0 && !deliberate_close {
        if let Ok(updated) = set_status(
            &state.db,
            &task.id,
            TaskStatus::Ready,
            StatusExtra {
                hold_reason: Some(None),
                ..Default::default()
            },
            now,
        ) {
            broadcast_task_changed(state, &updated);
            state.nudge_scheduler();
            return TurnOutcome::Requeued {
                task_id: updated.id,
            };
        }
    }

    // Completion invariant (AGENTS.md): a clean exit without `task_complete` NEVER completes a task.
    let target_status = if task.kind == "conversation" {
        TaskStatus::PausedUser
    } else {
        TaskStatus::AwaitingHuman
    };
    let exit_note = match exit_code {
        Some(code) => format!("exit {code}"),
        None => "no exit code".to_string(),
    };
    let reason = if acc.is_error {
        format!("Run ended with an error ({exit_note}) without calling task_complete.")
    } else if !deliberate_close && exit_code.is_some_and(|c| c != 0) {
        format!("Run exited unexpectedly ({exit_note}) without calling task_complete.")
    } else {
        format!("Run exited ({exit_note}) without calling task_complete; handed back for review.")
    };
    let _ = append_task_message(
        &state.db,
        &task.id,
        "system",
        &reason,
        Some(&run.id),
        None,
        None,
        now,
    );
    park_task(state, &task.id, target_status, reason, now)
}

fn park_task(
    state: &RpcState,
    task_id: &str,
    status: TaskStatus,
    reason: String,
    now: i64,
) -> TurnOutcome {
    match set_status(
        &state.db,
        task_id,
        status,
        StatusExtra {
            hold_reason: Some(Some(reason)),
            ..Default::default()
        },
        now,
    ) {
        Ok(updated) => {
            broadcast_task_changed(state, &updated);
            TurnOutcome::Parked {
                task_id: updated.id,
                status: updated.status,
            }
        }
        Err(_) => TurnOutcome::Updated,
    }
}

fn broadcast_task_changed(state: &RpcState, task: &warmstart_db::Task) {
    let payload = task_to_json(state, task);
    state.broadcast(&json!({ "type": "task.changed", "task": payload }));
}

fn persist_stream_result_usage(state: &RpcState, session_id: &str, acc: &TurnAccumulator) {
    let Some(run) = latest_run_for_session(state, session_id) else {
        return;
    };
    let session_row = read_session_row(state, session_id);
    let effective_model = acc
        .model
        .as_deref()
        .or(run.model.as_deref())
        .or_else(|| session_row.as_ref().and_then(|s| s.model.as_deref()));
    let adapter_hint = session_row.as_ref().map(|s| s.adapter_id.as_str());
    let (cost_model_id, list_usd) = resolve_list_price(
        &state.cost_models,
        run.cost_model_id.as_deref(),
        adapter_hint,
        effective_model,
        acc,
    );

    let _ = state.db.write(|tx| {
        tx.execute(
            "update runs
                set input_tokens = max(input_tokens, ?),
                    output_tokens = max(output_tokens, ?),
                    cache_read_tokens = max(cache_read_tokens, ?),
                    cache_write_tokens = max(cache_write_tokens, ?),
                    model = coalesce(?, model),
                    cost_model_id = coalesce(?, cost_model_id),
                    list_usd = coalesce(?, list_usd)
              where id = ?",
            (
                acc.input_tokens,
                acc.output_tokens,
                acc.cache_read_tokens,
                acc.cache_write_tokens,
                effective_model,
                cost_model_id.as_deref(),
                list_usd,
                &run.id,
            ),
        )?;
        Ok(())
    });
}

fn resolve_list_price(
    catalog: &CostModelCatalog,
    existing_cost_model_id: Option<&str>,
    adapter_hint: Option<&str>,
    model_id: Option<&str>,
    acc: &TurnAccumulator,
) -> (Option<String>, Option<f64>) {
    let usage = RunUsage {
        input_tokens: acc.input_tokens.max(0) as u64,
        output_tokens: acc.output_tokens.max(0) as u64,
        cache_read_tokens: acc.cache_read_tokens.max(0) as u64,
        cache_write_tokens: acc.cache_write_tokens.max(0) as u64,
    };

    if let Some(cm_id) = existing_cost_model_id {
        if let Some(cm) = catalog.get(cm_id) {
            let price = model_id.and_then(|mid| match cm.list_price_usd(mid, usage) {
                PriceVerdict::Priced { value, .. } => Some(value),
                PriceVerdict::Unpriced { .. } => None,
            });
            return (Some(cm.id().to_string()), price);
        }
        return (Some(cm_id.to_string()), None);
    }

    let Some(mid) = model_id.filter(|s| !s.trim().is_empty()) else {
        return (None, None);
    };

    let mut models = catalog.all();
    models.sort_by_key(|cm| {
        let hint_match = adapter_hint.is_some_and(|hint| {
            let h = hint.to_ascii_lowercase();
            let p = cm.provider().to_ascii_lowercase();
            let ch = cm.channel().unwrap_or("").to_ascii_lowercase();
            h.contains(&p) || (!ch.is_empty() && h.contains(&ch))
        });
        (!hint_match, cm.id().to_string())
    });

    for cm in models {
        if cm.model_spec(mid).is_some() {
            let price = match cm.list_price_usd(mid, usage) {
                PriceVerdict::Priced { value, .. } => Some(value),
                PriceVerdict::Unpriced { .. } => None,
            };
            return (Some(cm.id().to_string()), price);
        }
    }

    (None, None)
}

fn read_session_row(state: &RpcState, session_id: &str) -> Option<SessionRow> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select adapter_id, model from sessions where id = ?")?;
            let mut rows = stmt.query((session_id,))?;
            match rows.next()? {
                Some(row) => Ok(Some(SessionRow {
                    adapter_id: row.get(0)?,
                    model: row.get(1)?,
                })),
                None => Ok(None),
            }
        })
        .ok()
        .flatten()
}

fn latest_run_for_session(state: &RpcState, session_id: &str) -> Option<RunRow> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, task_id, model, cost_model_id, ended_at
                   from runs
                  where session_id = ?
                  order by (ended_at is null) desc, started_at desc
                  limit 1",
            )?;
            let mut rows = stmt.query((session_id,))?;
            match rows.next()? {
                Some(row) => Ok(Some(RunRow {
                    id: row.get(0)?,
                    task_id: row.get(1)?,
                    model: row.get(2)?,
                    cost_model_id: row.get(3)?,
                    ended_at: row.get(4)?,
                })),
                None => Ok(None),
            }
        })
        .ok()
        .flatten()
}

fn release_session_claims(state: &RpcState, session_id: &str, now: i64) {
    let _ = state.db.write(|tx| {
        tx.execute(
            "update resource_claims set released_at = ? where holder = ? and released_at is null",
            (now, session_id),
        )?;
        Ok(())
    });
}

fn run_has_agent_message(state: &RpcState, run_id: &str, text: &str) -> bool {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select 1 from task_messages where run_id = ? and role = 'agent' and text = ? limit 1",
            )?;
            let mut rows = stmt.query((run_id, text))?;
            Ok(rows.next()?.is_some())
        })
        .unwrap_or(false)
}

fn count_queued_followups(state: &RpcState, task_id: &str) -> i64 {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select count(*) from task_messages
                  where task_id = ? and queued = 1 and delivered_at is null",
            )?;
            let mut rows = stmt.query((task_id,))?;
            match rows.next()? {
                Some(row) => Ok(row.get::<_, i64>(0)?),
                None => Ok(0),
            }
        })
        .unwrap_or(0)
}

fn extract_model(event: &Value) -> Option<String> {
    let raw = event
        .get("model")
        .or_else(|| event.get("message").and_then(|m| m.get("model")))
        .or_else(|| event.get("usage").and_then(|u| u.get("model")))
        .and_then(Value::as_str)?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn read_non_neg_i64(obj: &Value, keys: &[&str]) -> i64 {
    for key in keys {
        if let Some(n) = obj.get(*key).and_then(Value::as_i64) {
            if n >= 0 {
                return n;
            }
        }
    }
    0
}

fn extract_usage_delta(event: &Value) -> Option<(i64, i64, i64, i64)> {
    let sources = [
        event.get("usage"),
        event.get("message").and_then(|m| m.get("usage")),
        Some(event),
    ];
    for src in sources.into_iter().flatten() {
        let input = read_non_neg_i64(src, &["input", "input_tokens", "inputTokens", "prompt_tokens"]);
        let output = read_non_neg_i64(src, &["output", "output_tokens", "outputTokens", "completion_tokens"]);
        let cache_read = read_non_neg_i64(
            src,
            &[
                "cacheRead",
                "cache_read",
                "cache_read_tokens",
                "cacheReadTokens",
                "cache_read_input_tokens",
            ],
        );
        let cache_write = read_non_neg_i64(
            src,
            &[
                "cacheWrite",
                "cache_write",
                "cache_write_tokens",
                "cacheWriteTokens",
                "cache_creation_input_tokens",
            ],
        );
        if input > 0 || output > 0 || cache_read > 0 || cache_write > 0 {
            return Some((input, output, cache_read, cache_write));
        }
    }
    None
}

fn extract_reply_text(event: &Value) -> Option<String> {
    if let Some(s) = event.get("text").and_then(Value::as_str) {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    if let Some(s) = event.get("result").and_then(Value::as_str) {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    if let Some(content) = event
        .get("content")
        .or_else(|| event.get("message").and_then(|m| m.get("content")))
    {
        if let Some(s) = content.as_str() {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
        if let Some(arr) = content.as_array() {
            let joined = arr
                .iter()
                .filter_map(|block| {
                    let btype = block.get("type").and_then(Value::as_str).unwrap_or("text");
                    if btype == "text" {
                        block.get("text").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            let t = joined.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn update_closing_reply(target: &mut String, kind: &str, text: &str) {
    if matches!(kind, "delta" | "assistant_delta") {
        target.push_str(text);
        truncate_utf8_front(target, MAX_CLOSING_REPLY_BYTES);
    } else {
        target.clear();
        target.push_str(text);
        truncate_utf8_back(target, MAX_CLOSING_REPLY_BYTES);
    }
}

fn truncate_utf8_back(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
}

fn truncate_utf8_front(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s.drain(..start);
}
