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
use warmstart_adapters::capabilities::StreamPrompts;
use warmstart_cost::{CostModelCatalog, PriceVerdict, RunUsage};
use warmstart_protocol::TaskStatus;
use warmstart_runner::RunnerEvent;
use warmstart_workflow::lifecycle::{
    admit, append_task_message, complete_by_signal, complete_run_for_await_human,
    complete_run_for_landing, set_status, StatusExtra,
};
use warmstart_workflow::questions::{
    create_question, get_question, open_questions, open_questions_for_session, park_question,
    NewQuestionInput,
};

use crate::rpc::tasks::task_to_json;
use crate::rpc::RpcState;
use crate::runtime::RuntimeTracker;

pub const PAUSED_FOR_REPLY_NOTE: &str = "Stopped to deliver a new reply";

const MAX_CLOSING_REPLY_BYTES: usize = 64_000;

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
    pub settled_run_id: Option<String>,
    pub model: Option<String>,
    pub vendor_session_id: Option<String>,
    pub latest_context_tokens: Option<i64>,
    pub vendor_compact_seen: bool,
    pub last_cache_stamp_at: i64,
    pub stream_prev_since_compact: i64,
    pub is_delta_framing: Option<bool>,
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
            handle_session_stream(state, tracker, turns, session_id, event, now)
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
    tracker: &RuntimeTracker,
    turns: &mut TurnTracker,
    session_id: &str,
    event: &Value,
    now: i64,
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

    if kind == "init" {
        let vendor_sid = event
            .get("session_id")
            .or_else(|| event.get("sessionId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let Some(ref vsid) = vendor_sid {
            acc.vendor_session_id = Some(vsid.clone());
        }
        let init_model = acc.model.clone();
        if vendor_sid.is_some() || init_model.is_some() {
            let _ = state.db.write(|tx| {
                tx.execute(
                    "update sessions
                        set vendor_session_id = coalesce(?, vendor_session_id),
                            model = coalesce(?, model)
                      where id = ?",
                    (vendor_sid.as_deref(), init_model.as_deref(), session_id),
                )?;
                Ok(())
            });
        }
        return TurnOutcome::Updated;
    }

    let is_request_evidence = !matches!(kind, "init" | "background_tasks" | "other");
    let should_stamp_cache = is_request_evidence
        && (matches!(kind, "usage" | "result" | "compact")
            || now.saturating_sub(acc.last_cache_stamp_at) >= 5_000);
    let cache_expiry_opt = if should_stamp_cache {
        acc.last_cache_stamp_at = now;
        read_session_row(state, session_id)
            .and_then(|s| state.adapters.get(&s.adapter_id).ok())
            .and_then(|ad| state.cost_models.get(&ad.info().policy.cost_model_id))
            .and_then(|cm| cm.cache_expiry_for(now))
    } else {
        None
    };

    if kind == "rate_limit" {
        let info = event.get("info").unwrap_or(event);
        let status = info
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(status) = status {
            let window_id = info
                .get("rate_limit_type")
                .or_else(|| info.get("rateLimitType"))
                .or_else(|| info.get("window_id"))
                .or_else(|| info.get("windowId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");
            let resets_at = info
                .get("resets_at")
                .or_else(|| info.get("resetsAt"))
                .and_then(Value::as_i64)
                .map(|raw| if raw < 10_000_000_000 { raw.saturating_mul(1000) } else { raw });
            if let Ok(Some(worker_id)) = state.db.read(|conn| {
                let mut stmt = conn.prepare("select worker_id from sessions where id = ?")?;
                let mut rows = stmt.query((session_id,))?;
                Ok(rows.next()?.map(|r| r.get::<_, String>(0)).transpose()?)
            }) {
                let _ = state.db.write(|tx| {
                    tx.execute(
                        "insert into rate_limit_samples (worker_id, session_id, window_id, status, resets_at, sampled_at)
                         values (?, ?, ?, ?, ?, ?)",
                        (&worker_id, session_id, window_id, status, resets_at, now),
                    )?;
                    Ok(())
                });
            }
        }
        return TurnOutcome::Updated;
    }

    if kind == "compact" {
        let pre_tokens = event
            .get("pre_tokens")
            .or_else(|| event.get("preTokens"))
            .and_then(Value::as_i64);
        let duration_ms = event
            .get("duration_ms")
            .or_else(|| event.get("durationMs"))
            .and_then(Value::as_i64);
        let trigger = event
            .get("trigger")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("auto");
        let task_id_opt = latest_run_for_session(state, session_id).and_then(|r| r.task_id);
        let _ = state.db.write(|tx| {
            tx.execute(
                "insert into compactions (session_id, task_id, trigger, reason, pre_tokens, post_tokens, duration_ms, asked_at, landed_at, ts)
                 values (?, ?, ?, null, ?, null, ?, null, ?, ?)",
                (session_id, task_id_opt.as_deref(), trigger, pre_tokens, duration_ms, now, now),
            )?;
            tx.execute(
                "update sessions set tokens_since_compact = 0,
                    last_request_started_at = max(coalesce(last_request_started_at, 0), ?),
                    cache_expires_at = coalesce(?, cache_expires_at)
                  where id = ?",
                (now, cache_expiry_opt, session_id),
            )?;
            Ok(())
        });
        acc.vendor_compact_seen = true;
        acc.stream_prev_since_compact = 0;
        broadcast_session_changed(state, session_id);
        return TurnOutcome::Updated;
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

        if kind == "usage" {
            let is_final = event
                .get("final")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let is_stream_metered = read_session_row(state, session_id)
                .and_then(|s| state.adapters.get(&s.adapter_id).ok())
                .is_some_and(|ad| {
                    ad.info().capabilities.metering.value
                        == warmstart_adapters::capabilities::Metering::Stream
                });
            if is_stream_metered {
                // `final: true` Usage events carry cumulative turn/conversation totals, never a
                // single-request context size. Only non-final step Usage events may update
                // `sessions.context_tokens` directly from the stream; adapters whose stream only
                // emits `final: true` totals supply per-request context via their on-disk log.
                let ctx_tokens = if !is_final {
                    usage.0.saturating_add(usage.2).saturating_add(usage.3)
                } else {
                    0
                };
                let since_total = usage.0.saturating_add(usage.1).saturating_add(usage.3);
                let delta_since = if is_final {
                    (since_total - acc.stream_prev_since_compact).max(0)
                } else {
                    since_total.max(0)
                };
                if is_final {
                    acc.stream_prev_since_compact = acc.stream_prev_since_compact.max(since_total);
                } else {
                    acc.stream_prev_since_compact =
                        acc.stream_prev_since_compact.saturating_add(since_total);
                }
                if ctx_tokens > 0 {
                    acc.latest_context_tokens = Some(ctx_tokens);
                }
                let model_opt = acc.model.clone();
                let _ = state.db.write(|tx| {
                    tx.execute(
                        "update sessions
                            set context_tokens = case when ? > 0 then ? else context_tokens end,
                                tokens_since_compact = tokens_since_compact + ?,
                                model = coalesce(?, model),
                                last_request_started_at = max(coalesce(last_request_started_at, 0), ?),
                                cache_expires_at = coalesce(?, cache_expires_at)
                          where id = ?",
                        (
                            ctx_tokens,
                            ctx_tokens,
                            delta_since,
                            model_opt.as_deref(),
                            now,
                            cache_expiry_opt,
                            session_id,
                        ),
                    )?;
                    Ok(())
                });
                if ctx_tokens > 0 {
                    broadcast_session_changed(state, session_id);
                }
            }
        }
    } else if should_stamp_cache {
        let _ = state.db.write(|tx| {
            tx.execute(
                "update sessions
                    set last_request_started_at = max(coalesce(last_request_started_at, 0), ?),
                        cache_expires_at = coalesce(?, cache_expires_at)
                  where id = ?",
                (now, cache_expiry_opt, session_id),
            )?;
            Ok(())
        });
    }

    let is_err = event
        .get("is_error")
        .or_else(|| event.get("isError"))
        .and_then(Value::as_bool)
        == Some(true);
    if is_err {
        acc.is_error = true;
    }

    if kind == "tool_use" {
        if session_uses_delta_framing(state, session_id, acc) {
            acc.closing_reply.clear();
        }
        return TurnOutcome::Updated;
    }

    if matches!(
        kind,
        "text" | "assistant" | "assistant_text" | "message" | "delta" | "assistant_delta"
    ) || (kind == "result" && !is_err)
    {
        if kind == "result" {
            if let Some(text) = extract_reply_text(event) {
                update_closing_reply(&mut acc.closing_reply, kind, &text);
            }
        } else {
            let is_delta = matches!(kind, "delta" | "assistant_delta")
                || (matches!(kind, "text" | "assistant_text")
                    && session_uses_delta_framing(state, session_id, acc));
            if is_delta {
                if let Some(raw) = extract_raw_text(event) {
                    acc.closing_reply.push_str(raw);
                    truncate_utf8_front(&mut acc.closing_reply, MAX_CLOSING_REPLY_BYTES);
                }
            } else if let Some(text) = extract_reply_text(event) {
                update_closing_reply(&mut acc.closing_reply, kind, &text);
            }
        }
    }

    if kind == "result" {
        acc.result_seen = true;
        persist_stream_result_usage(state, session_id, acc);
        return settle_conversation_stream_result(
            state,
            tracker,
            session_id,
            event,
            acc,
            now,
        );
    }

    TurnOutcome::Updated
}

fn settle_conversation_stream_result(
    state: &RpcState,
    tracker: &RuntimeTracker,
    session_id: &str,
    event: &Value,
    acc: &mut TurnAccumulator,
    now: i64,
) -> TurnOutcome {
    // Intercept replies to an in-flight graceful Epoch Brief wrap-up turn before normal settlement.
    if let Some(pending) = tracker.take_epoch_wrapup(session_id) {
        let reply = extract_reply_text(event)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| acc.closing_reply.clone());
        acc.closing_reply = String::new();
        return crate::runtime::epoch::complete_epoch_wrapup(
            state,
            tracker,
            session_id,
            pending,
            &reply,
            acc.is_error,
            now,
        );
    }

    let Some(session_row) = read_session_row(state, session_id) else {
        return TurnOutcome::Updated;
    };
    let Ok(adapter) = state.adapters.get(&session_row.adapter_id) else {
        return TurnOutcome::Updated;
    };
    let info = adapter.info();
    if info.capabilities.stream_prompts.value != StreamPrompts::Conversation {
        return TurnOutcome::Updated;
    }

    let Some(run) = latest_run_for_session(state, session_id) else {
        return TurnOutcome::Updated;
    };
    let Some(task_id) = run.task_id.clone() else {
        return TurnOutcome::Updated;
    };
    let Ok(Some(task)) = state.db.get_task(&task_id) else {
        return TurnOutcome::Updated;
    };

    let is_arbitrating = crate::runtime::debate::is_debate_arbitrating(state, &task);
    let peephole_reply = state.sessions.peephole.closing_reply(&run.id);
    let event_reply = extract_reply_text(event);
    let effective_reply = event_reply
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            let t = acc.closing_reply.trim();
            (!t.is_empty()).then_some(t)
        })
        .or_else(|| {
            let t = peephole_reply.trim();
            (!t.is_empty()).then_some(t)
        })
        .unwrap_or("")
        .to_string();

    if run.ended_at.is_some() {
        let mut posted_closing = false;
        if !acc.is_error {
            if let Some(prose) = prose_for_reply(is_arbitrating, &effective_reply) {
                if !run_has_equivalent_agent_message(state, &run.id, &prose) {
                    if let Ok(mid) = append_task_message(
                        &state.db,
                        &task.id,
                        "agent",
                        &prose,
                        Some(&run.id),
                        None,
                        None,
                        now,
                    ) {
                        crate::rpc::tasks::anchor_thread_message(state, &task.id, mid);
                        posted_closing = true;
                    }
                }
            }
        }
        let act_json = consume_run_activity_json_stripped(state, &run.id, posted_closing);
        if let Some(ref aj) = act_json {
            let _ = state.db.write(|tx| {
                if posted_closing {
                    tx.execute(
                        "update runs set activity_json = ? where id = ?",
                        (aj, &run.id),
                    )?;
                } else {
                    tx.execute(
                        "update runs set activity_json = coalesce(?, activity_json) where id = ?",
                        (aj, &run.id),
                    )?;
                }
                Ok(())
            });
        }
        state.sessions.peephole.forget_reply(&run.id);
        acc.settled_run_id = Some(run.id.clone());
        acc.closing_reply = String::new();
        stamp_closing_plan_and_quota(state, &run.id, now);
        let other_open = has_other_open_run(state, &task.id, &run.id);
        let release_trunk = !other_open && !tracker.is_task_landing(&task.id);
        let freed_claim = release_session_claims(
            state,
            session_id,
            release_trunk.then_some(task.id.as_str()),
            task.project_id.as_deref(),
            now,
        );
        if release_trunk {
            tracker.release_all_trunks_for_task(&task.id);
        }
        state.sessions.close_session(session_id);
        if !other_open && should_resume_ended_turn(state, &task) {
            if let Ok(updated) = set_status(
                &state.db,
                &task.id,
                TaskStatus::Ready,
                StatusExtra {
                    assignee: Some(None),
                    hold_reason: Some(None),
                    hold_until: Some(None),
                    ..Default::default()
                },
                now,
            ) {
                let _ = admit(&state.db, &task.id, now);
                let updated = state.db.get_task(&task.id).ok().flatten().unwrap_or(updated);
                broadcast_task_changed(state, &updated);
                if updated.status == "ready" {
                    state.nudge_scheduler();
                }
                return TurnOutcome::Requeued {
                    task_id: updated.id,
                };
            }
        }
        if posted_closing {
            if let Ok(Some(fresh)) = state.db.get_task(&task.id) {
                broadcast_task_changed(state, &fresh);
            }
        }
        if freed_claim || task.status == "ready" {
            state.nudge_scheduler();
        }
        return TurnOutcome::Updated;
    }

    if !matches!(task.status.as_str(), "running" | "waiting_workers") {
        return TurnOutcome::Updated;
    }

    if !acc.is_error && task.status == "running" {
        if let Some(outcome) = try_settle_terminal_contracts(
            state,
            tracker,
            session_id,
            &run.id,
            &task,
            &effective_reply,
            &acc.closing_reply,
            true,
            now,
        ) {
            acc.settled_run_id = Some(run.id.clone());
            acc.closing_reply = String::new();
            state.sessions.peephole.forget_reply(&run.id);
            return outcome;
        }
    }

    if acc.is_error {
        let why = if !effective_reply.is_empty() {
            format!("The agent reported a failure: {effective_reply}")
        } else {
            "The agent reported a failure and said nothing about it.".to_string()
        };
        if let Ok(mid) = append_task_message(
            &state.db,
            &task.id,
            "system",
            &why,
            Some(&run.id),
            None,
            None,
            now,
        ) {
            crate::rpc::tasks::anchor_thread_message(state, &task.id, mid);
        }
        close_run_row(state, &run.id, "failed", now);
        stamp_closing_plan_and_quota(state, &run.id, now);
        release_session_claims(state, session_id, Some(&task.id), task.project_id.as_deref(), now);
        tracker.release_all_trunks_for_task(&task.id);
        acc.settled_run_id = Some(run.id.clone());
        acc.closing_reply = String::new();
        let out = park_task(state, &task.id, TaskStatus::AwaitingHuman, Some(why), now);
        state.sessions.close_session(session_id);
        return out;
    }

    let mut posted_closing = false;
    if let Some(prose) = prose_for_reply(is_arbitrating, &effective_reply) {
        if !run_has_equivalent_agent_message(state, &run.id, &prose) {
            if let Ok(mid) = append_task_message(
                &state.db,
                &task.id,
                "agent",
                &prose,
                Some(&run.id),
                None,
                None,
                now,
            ) {
                crate::rpc::tasks::anchor_thread_message(state, &task.id, mid);
                posted_closing = true;
            }
        }
    }

    close_run_row_with_note_stripped(state, &run.id, "ended", None, posted_closing, now);
    state.sessions.peephole.forget_reply(&run.id);
    stamp_closing_plan_and_quota(state, &run.id, now);
    let freed_claim = release_session_claims(state, session_id, Some(&task.id), task.project_id.as_deref(), now);
    tracker.release_all_trunks_for_task(&task.id);
    if freed_claim {
        state.nudge_scheduler();
    }
    acc.settled_run_id = Some(run.id.clone());
    acc.closing_reply = String::new();

    if count_queued_followups(state, &task.id) > 0
        || should_requeue_for_delegation_wake(state, &task.id)
    {
        let kept_for_wrapup = crate::runtime::epoch::maybe_trigger_turn_end_rollout(
            state,
            tracker,
            &task,
            session_id,
            acc.vendor_compact_seen,
            true,
            true,
            now,
        );
        acc.vendor_compact_seen = false;
        if kept_for_wrapup {
            return TurnOutcome::Updated;
        }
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
            let _ = admit(&state.db, &task.id, now);
            let updated = state.db.get_task(&task.id).ok().flatten().unwrap_or(updated);
            broadcast_task_changed(state, &updated);
            if updated.status == "ready" {
                state.nudge_scheduler();
            }
            state.sessions.close_session(session_id);
            return TurnOutcome::Requeued {
                task_id: updated.id,
            };
        }
    }

    let target = peaceful_rest_status(state, &task.id);
    let out = park_task(state, &task.id, target, None, now);
    let kept_for_wrapup = crate::runtime::epoch::maybe_trigger_turn_end_rollout(
        state,
        tracker,
        &task,
        session_id,
        acc.vendor_compact_seen,
        false,
        true,
        now,
    );
    acc.vendor_compact_seen = false;
    if !kept_for_wrapup {
        state.sessions.close_session(session_id);
    }
    out
}

pub(crate) fn consume_run_activity_json(state: &RpcState, run_id: &str) -> Option<String> {
    consume_run_activity_json_stripped(state, run_id, false)
}

pub(crate) fn consume_run_activity_json_stripped(
    state: &RpcState,
    run_id: &str,
    strip_trailing_reply: bool,
) -> Option<String> {
    let entries = state
        .sessions
        .peephole
        .consume_run_activity_stripped(run_id, strip_trailing_reply);
    if entries.is_empty() {
        return None;
    }
    let arr: Vec<Value> = entries
        .into_iter()
        .map(|e| json!({ "text": e.text, "ts": e.ts }))
        .collect();
    serde_json::to_string(&arr).ok()
}

pub(crate) fn snapshot_run_activity_json(
    state: &RpcState,
    run_id: &str,
    strip_trailing_reply: bool,
) -> Option<String> {
    let entries = state
        .sessions
        .peephole
        .run_activity_snapshot_stripped(run_id, strip_trailing_reply);
    if entries.is_empty() {
        return None;
    }
    let arr: Vec<Value> = entries
        .into_iter()
        .map(|e| json!({ "text": e.text, "ts": e.ts }))
        .collect();
    serde_json::to_string(&arr).ok()
}

pub(crate) fn is_substantive_pre_tool_report(text: &str, short_label: &str) -> bool {
    let trimmed = text.trim();
    let label = short_label.trim();
    if trimmed.is_empty() || trimmed == label || (!label.is_empty() && label.starts_with(trimmed)) {
        return false;
    }
    if trimmed.chars().count() >= 280 {
        return true;
    }
    if trimmed.lines().count() >= 3 {
        let has_markdown_structure = trimmed.lines().any(|line| {
            let l = line.trim_start();
            if l.starts_with("# ")
                || l.starts_with("## ")
                || l.starts_with("### ")
                || l.starts_with("#### ")
                || l.starts_with("- ")
                || l.starts_with("* ")
                || l.starts_with("```")
                || l.starts_with('|')
            {
                return true;
            }
            let digits = l.bytes().take_while(|b| b.is_ascii_digit()).count();
            digits > 0 && l.as_bytes().get(digits) == Some(&b'.') && l.as_bytes().get(digits + 1) == Some(&b' ')
        });
        if has_markdown_structure {
            return true;
        }
    }
    false
}

pub(crate) fn maybe_promote_pre_tool_report(
    state: &RpcState,
    task_id: &str,
    run_id: &str,
    short_label: &str,
    now: i64,
) -> bool {
    let raw = state.sessions.peephole.closing_reply(run_id);
    let Some(prose) = prose_for_reply(false, &raw) else {
        return false;
    };
    if !is_substantive_pre_tool_report(&prose, short_label) {
        return false;
    }
    if run_has_equivalent_agent_message(state, run_id, &prose) {
        return false;
    }
    if let Ok(mid) = append_task_message(
        &state.db,
        task_id,
        "agent",
        &prose,
        Some(run_id),
        None,
        None,
        now,
    ) {
        crate::rpc::tasks::anchor_thread_message(state, task_id, mid);
        return true;
    }
    false
}

fn has_other_open_run(state: &RpcState, task_id: &str, exclude_run_id: &str) -> bool {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select 1 from runs where task_id = ? and id != ? and ended_at is null limit 1",
            )?;
            let mut rows = stmt.query((task_id, exclude_run_id))?;
            Ok(rows.next()?.is_some())
        })
        .unwrap_or(false)
}

/// Close any live sessions belonging to `task_id` whose runs have already ended, releasing
/// their workspace/resource claims so a follow-up dispatch never deadlocks against a lingering
/// conversation session.
pub(crate) fn close_ended_sessions_for_task(state: &RpcState, task_id: &str, now: i64) -> usize {
    let mut closed = 0usize;
    for sess in state.sessions.list_live() {
        if sess.task_id.as_deref() != Some(task_id) {
            continue;
        }
        if state.runtime_tracker.has_pending_epoch_wrapup(&sess.session_id) {
            continue;
        }
        let has_open_run = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select 1 from runs where session_id = ? and ended_at is null limit 1",
                )?;
                let mut rows = stmt.query((&sess.session_id,))?;
                Ok(rows.next()?.is_some())
            })
            .unwrap_or(false);
        if has_open_run {
            continue;
        }
        release_session_claims(state, &sess.session_id, None, None, now);
        if state.sessions.close_session(&sess.session_id) {
            closed += 1;
        }
    }
    closed
}

pub(crate) fn close_run_row_with_note(
    state: &RpcState,
    run_id: &str,
    outcome: &str,
    note: Option<&str>,
    now: i64,
) {
    close_run_row_with_note_stripped(state, run_id, outcome, note, false, now);
}

pub(crate) fn close_run_row_with_note_stripped(
    state: &RpcState,
    run_id: &str,
    outcome: &str,
    note: Option<&str>,
    strip_trailing_reply: bool,
    now: i64,
) {
    let activity_json = consume_run_activity_json_stripped(state, run_id, strip_trailing_reply);
    let _ = state.db.write(|tx| {
        tx.execute(
            "update runs
                set ended_at = coalesce(ended_at, ?),
                    outcome = coalesce(outcome, ?),
                    note = coalesce(note, ?),
                    activity_json = coalesce(?, activity_json)
              where id = ?",
            (now, outcome, note, activity_json.as_deref(), run_id),
        )?;
        Ok(())
    });
}

fn close_run_row(state: &RpcState, run_id: &str, outcome: &str, now: i64) {
    close_run_row_with_note(state, run_id, outcome, None, now);
}

struct ParsedCompletion {
    summary: String,
    prose: String,
}

struct ParsedDecision {
    kind: &'static str,
    question: String,
    options: Vec<Value>,
    prose: String,
}

fn prose_above_contract(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn prose_for_reply(allow_debate_terminal: bool, text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if allow_debate_terminal {
        if let Some(debate_term) = crate::runtime::debate::parse_debate_round_terminal(trimmed) {
            let prose = match debate_term {
                crate::runtime::debate::ParsedDebateTerminal::Continue { prose_above, .. } => {
                    prose_above
                }
                crate::runtime::debate::ParsedDebateTerminal::Converged { prose_above, .. } => {
                    prose_above
                }
            };
            return prose_above_contract(&prose);
        }
    }
    if let Some(decision) = parse_needs_decision(trimmed) {
        return prose_above_contract(&decision.prose);
    }
    if let Some(done) = parse_task_complete(trimmed) {
        return prose_above_contract(&done.prose);
    }
    Some(trimmed.to_string())
}

#[allow(clippy::too_many_arguments)]
fn try_settle_terminal_contracts(
    state: &RpcState,
    tracker: &RuntimeTracker,
    session_id: &str,
    run_id: &str,
    task: &warmstart_db::Task,
    primary_text: &str,
    fallback_text: &str,
    close_session_on_settle: bool,
    now: i64,
) -> Option<TurnOutcome> {
    let contract_source = if !primary_text.trim().is_empty() {
        primary_text
    } else {
        fallback_text
    };
    if let Some(debate_outcome) = try_settle_debate_terminal(
        state,
        tracker,
        session_id,
        run_id,
        task,
        contract_source,
        fallback_text,
        close_session_on_settle,
        now,
    ) {
        return Some(debate_outcome);
    }

    if let Some(asked) = parse_needs_decision(contract_source) {
        if let Some(prose) = prose_above_contract(&asked.prose) {
            if !run_has_equivalent_agent_message(state, run_id, &prose) {
                if let Ok(mid) = append_task_message(
                    &state.db,
                    &task.id,
                    "agent",
                    &prose,
                    Some(run_id),
                    None,
                    None,
                    now,
                ) {
                    crate::rpc::tasks::anchor_thread_message(state, &task.id, mid);
                }
            }
        }
        let options_json = if asked.options.is_empty() {
            None
        } else {
            serde_json::to_string(&asked.options).ok()
        };
        if let Ok(q) = create_question(
            &state.db,
            NewQuestionInput {
                id: None,
                session_id: session_id.to_string(),
                run_id: Some(run_id.to_string()),
                task_id: Some(task.id.clone()),
                project_id: task.project_id.clone(),
                origin: "ask_human".to_string(),
                kind: asked.kind.to_string(),
                question: asked.question.clone(),
                header: None,
                options_json,
                wait_ms: None,
                action_json: None,
            },
            now,
        ) {
            let _ = park_question(&state.db, &q.id, now);
            if let Ok(Some(parked)) = get_question(&state.db, &q.id) {
                state.broadcast(&json!({
                    "type": "question.opened",
                    "question": crate::rpc::workflow::question_record_to_json(&parked),
                }));
            }
        }
        close_run_row(state, run_id, "blocked", now);
        stamp_closing_plan_and_quota(state, run_id, now);
        release_session_claims(state, session_id, Some(&task.id), task.project_id.as_deref(), now);
        tracker.release_all_trunks_for_task(&task.id);
        let short_q: String = asked.question.chars().take(400).collect();
        let reason = format!("The agent stopped to ask you something: \"{short_q}\"");
        let out = park_task(state, &task.id, TaskStatus::AwaitingHuman, Some(reason), now);
        if close_session_on_settle {
            state.sessions.close_session(session_id);
        }
        return Some(out);
    }

    if let Some(done) = parse_task_complete(contract_source) {
        if let Some(prose) = prose_above_contract(&done.prose) {
            if !run_has_equivalent_agent_message(state, run_id, &prose) {
                if let Ok(mid) = append_task_message(
                    &state.db,
                    &task.id,
                    "agent",
                    &prose,
                    Some(run_id),
                    None,
                    None,
                    now,
                ) {
                    crate::rpc::tasks::anchor_thread_message(state, &task.id, mid);
                }
            }
        }
        if count_queued_followups(state, &task.id) > 0
        || should_requeue_for_delegation_wake(state, &task.id)
    {
            close_run_row_with_note(state, run_id, "completed", Some(&done.summary), now);
            stamp_closing_plan_and_quota(state, run_id, now);
            release_session_claims(state, session_id, Some(&task.id), task.project_id.as_deref(), now);
            tracker.release_all_trunks_for_task(&task.id);
            if let Ok(updated) = set_status(
                &state.db,
                &task.id,
                TaskStatus::Ready,
                StatusExtra {
                    assignee: Some(None),
                    hold_reason: Some(None),
                    ..Default::default()
                },
                now,
            ) {
                let _ = admit(&state.db, &task.id, now);
                let updated = state.db.get_task(&task.id).ok().flatten().unwrap_or(updated);
                broadcast_task_changed(state, &updated);
                if updated.status == "ready" {
                    state.nudge_scheduler();
                }
                if close_session_on_settle {
                    state.sessions.close_session(session_id);
                }
                return Some(TurnOutcome::Requeued {
                    task_id: updated.id,
                });
            }
        }
        if task.kind == "conversation" && task.finish_policy == "inherit" {
            close_run_row_with_note(state, run_id, "ended", Some(&done.summary), now);
            stamp_closing_plan_and_quota(state, run_id, now);
            release_session_claims(
                state,
                session_id,
                Some(&task.id),
                task.project_id.as_deref(),
                now,
            );
            tracker.release_all_trunks_for_task(&task.id);
            let target = peaceful_rest_status(state, &task.id);
            let outcome = park_task(state, &task.id, target, None, now);
            if close_session_on_settle {
                state.sessions.close_session(session_id);
            }
            return Some(outcome);
        }
        let awaits_human = crate::runtime::auto_land::task_awaits_human_on_complete(state, task);
        if awaits_human {
            let hold_reason = crate::runtime::auto_land::await_human_hold_reason(task);
            let _ = complete_run_for_await_human(
                &state.db,
                &task.id,
                Some(run_id),
                &done.summary,
                &hold_reason,
                now,
            );
            let act_json = consume_run_activity_json(state, run_id);
            if let Some(ref aj) = act_json {
                let _ = state.db.write(|tx| {
                    tx.execute(
                        "update runs set activity_json = coalesce(?, activity_json) where id = ?",
                        (aj, run_id),
                    )?;
                    Ok(())
                });
            }
            crate::rpc::workflow::void_open_questions_for_task(
                state,
                &task.id,
                "task awaiting human review",
                now,
            );
            stamp_closing_plan_and_quota(state, run_id, now);
            release_session_claims(
                state,
                session_id,
                Some(&task.id),
                task.project_id.as_deref(),
                now,
            );
            if !tracker.is_task_landing(&task.id) {
                tracker.release_all_trunks_for_task(&task.id);
            }
            if let Ok(Some(updated)) = state.db.get_task(&task.id) {
                broadcast_task_changed(state, &updated);
            }
            if close_session_on_settle {
                state.sessions.close_session(session_id);
            }
            return Some(TurnOutcome::Parked {
                task_id: task.id.clone(),
                status: "awaiting_human".to_string(),
            });
        }
        let blocked_dependents: Vec<String> = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select distinct t.id
                       from task_deps d
                       join tasks t on t.id = d.task_id
                      where d.depends_on = ?
                        and t.deleted_at is null
                        and t.status = 'blocked'",
                )?;
                let mut ids = Vec::new();
                let mut rows = stmt.query((&task.id,))?;
                while let Some(r) = rows.next()? {
                    ids.push(r.get::<_, String>(0)?);
                }
                Ok(ids)
            })
            .unwrap_or_default();
        let needs_auto_land = crate::runtime::auto_land::task_needs_auto_land(state, task);
        let _ = if needs_auto_land {
            complete_run_for_landing(&state.db, &task.id, Some(run_id), &done.summary, now)
        } else {
            complete_by_signal(&state.db, &task.id, Some(run_id), &done.summary, now)
        };
        let act_json = consume_run_activity_json(state, run_id);
        if let Some(ref aj) = act_json {
            let _ = state.db.write(|tx| {
                tx.execute(
                    "update runs set activity_json = coalesce(?, activity_json) where id = ?",
                    (aj, run_id),
                )?;
                Ok(())
            });
        }
        crate::rpc::workflow::void_open_questions_for_task(state, &task.id, "task completed", now);
        stamp_closing_plan_and_quota(state, run_id, now);
        release_session_claims(state, session_id, Some(&task.id), task.project_id.as_deref(), now);
        if !tracker.is_task_landing(&task.id) {
            tracker.release_all_trunks_for_task(&task.id);
        }
        if let Ok(Some(updated)) = state.db.get_task(&task.id) {
            broadcast_task_changed(state, &updated);
        }
        if !needs_auto_land {
            crate::runtime::delegation::on_task_settled(state, &task.id, now);
        }
        for dep_id in blocked_dependents {
            if let Ok(Some(dep)) = state.db.get_task(&dep_id) {
                if dep.status != "blocked" {
                    broadcast_task_changed(state, &dep);
                }
            }
        }
        state.nudge_scheduler();
        if close_session_on_settle {
            state.sessions.close_session(session_id);
        }
        if needs_auto_land {
            return Some(TurnOutcome::NeedsAutoLand {
                task_id: task.id.clone(),
            });
        }
        return Some(TurnOutcome::Updated);
    }

    None
}

#[allow(clippy::too_many_arguments)]
fn try_settle_debate_terminal(
    state: &RpcState,
    tracker: &RuntimeTracker,
    session_id: &str,
    run_id: &str,
    task: &warmstart_db::Task,
    primary_text: &str,
    fallback_text: &str,
    close_session_on_settle: bool,
    now: i64,
) -> Option<TurnOutcome> {
    if !crate::runtime::debate::is_debate_arbitrating(state, task) {
        return None;
    }
    let parsed = crate::runtime::debate::parse_debate_round_terminal(primary_text)
        .or_else(|| crate::runtime::debate::parse_debate_round_terminal(fallback_text))?;
    match parsed {
        crate::runtime::debate::ParsedDebateTerminal::Continue {
            briefs,
            prose_above,
        } => {
            match crate::runtime::debate::apply_debate_continue(
                state,
                tracker,
                session_id,
                run_id,
                &task.id,
                &briefs,
                now,
            ) {
                Ok(res) if res.get("ok").and_then(Value::as_bool) == Some(true) => {
                    if let Some(prose) = prose_above_contract(&prose_above) {
                        if !run_has_equivalent_agent_message(state, run_id, &prose) {
                            if let Ok(mid) = append_task_message(
                                &state.db,
                                &task.id,
                                "agent",
                                &prose,
                                Some(run_id),
                                None,
                                None,
                                now,
                            ) {
                                crate::rpc::tasks::anchor_thread_message(state, &task.id, mid);
                            }
                        }
                    }
                    release_session_claims(
                        state,
                        session_id,
                        Some(&task.id),
                        task.project_id.as_deref(),
                        now,
                    );
                    if close_session_on_settle {
                        state.sessions.close_session(session_id);
                    }
                    Some(TurnOutcome::Parked {
                        task_id: task.id.clone(),
                        status: "blocked".to_string(),
                    })
                }
                Ok(res) => {
                    tracing::warn!(
                        task_seq = task.seq,
                        reply = ?res.get("reply"),
                        "debate continue terminal block rejected"
                    );
                    None
                }
                Err(err) => {
                    tracing::warn!(task_seq = task.seq, error = %err, "debate continue failed");
                    None
                }
            }
        }
        crate::runtime::debate::ParsedDebateTerminal::Converged {
            agreement,
            dissent,
            confidence,
            unresolved,
            prose_above,
        } => {
            match crate::runtime::debate::apply_debate_converge(
                state,
                tracker,
                session_id,
                run_id,
                &task.id,
                &agreement,
                &dissent,
                &confidence,
                &unresolved,
                now,
            ) {
                Ok(res) if res.get("ok").and_then(Value::as_bool) == Some(true) => {
                    if let Some(prose) = prose_above_contract(&prose_above) {
                        if !run_has_equivalent_agent_message(state, run_id, &prose) {
                            if let Ok(mid) = append_task_message(
                                &state.db,
                                &task.id,
                                "agent",
                                &prose,
                                Some(run_id),
                                None,
                                None,
                                now,
                            ) {
                                crate::rpc::tasks::anchor_thread_message(state, &task.id, mid);
                            }
                        }
                    }
                    release_session_claims(
                        state,
                        session_id,
                        Some(&task.id),
                        task.project_id.as_deref(),
                        now,
                    );
                    if close_session_on_settle {
                        state.sessions.close_session(session_id);
                    }
                    Some(TurnOutcome::Parked {
                        task_id: task.id.clone(),
                        status: "awaiting_human".to_string(),
                    })
                }
                Ok(res) => {
                    tracing::warn!(
                        task_seq = task.seq,
                        reply = ?res.get("reply"),
                        "debate converge terminal block rejected"
                    );
                    None
                }
                Err(err) => {
                    tracing::warn!(task_seq = task.seq, error = %err, "debate converge failed");
                    None
                }
            }
        }
    }
}

fn fenced_line_flags(lines: &[&str]) -> Vec<bool> {
    let mut flags = vec![false; lines.len()];
    let mut active: Option<(char, usize)> = None;
    for (i, line) in lines.iter().enumerate() {
        let leading_spaces = line.bytes().take_while(|b| *b == b' ').count();
        let trimmed = if leading_spaces <= 3 {
            line.get(leading_spaces..).unwrap_or("")
        } else {
            line.trim_start()
        };
        if leading_spaces <= 3 {
            if let Some(ch) = trimmed.chars().next().filter(|c| *c == '`' || *c == '~') {
                let count = trimmed.chars().take_while(|c| *c == ch).count();
                if count >= 3 {
                    let rest = &trimmed[count..];
                    flags[i] = true;
                    match active {
                        None => active = Some((ch, count)),
                        Some((open_ch, open_len))
                            if open_ch == ch
                                && count >= open_len
                                && rest.trim().is_empty() =>
                        {
                            active = None;
                        }
                        _ => {}
                    }
                    continue;
                }
            }
        }
        if active.is_some() {
            flags[i] = true;
        }
    }
    flags
}

fn is_horizontal_rule(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    let mut marker: Option<char> = None;
    let mut count = 0usize;
    for ch in t.chars() {
        if matches!(ch, ' ' | '\t') {
            continue;
        }
        if matches!(ch, '-' | '*' | '_') {
            match marker {
                None => {
                    marker = Some(ch);
                    count = 1;
                }
                Some(m) if m == ch => count += 1,
                _ => return false,
            }
        } else {
            return false;
        }
    }
    count >= 3
}

fn strip_markdown_block_prefix(line: &str) -> &str {
    let mut s = line.trim_start();
    loop {
        if let Some(rest) = s.strip_prefix('>') {
            s = rest.trim_start();
            continue;
        }
        let hashes = s.bytes().take_while(|b| *b == b'#').count();
        if hashes > 0 {
            let after_h = s.get(hashes..).unwrap_or("");
            if after_h.starts_with(' ') || after_h.starts_with('\t') {
                s = after_h.trim_start();
                continue;
            }
        }
        if let Some(rest) = s
            .strip_prefix("- ")
            .or_else(|| s.strip_prefix("* "))
            .or_else(|| s.strip_prefix("+ "))
            .or_else(|| s.strip_prefix("-\t"))
            .or_else(|| s.strip_prefix("*\t"))
            .or_else(|| s.strip_prefix("+\t"))
        {
            s = rest.trim_start();
            continue;
        }
        break;
    }
    s
}

fn strip_ascii_keyword_prefix<'a>(s: &'a str, keyword: &str) -> Option<&'a str> {
    let head = s.get(..keyword.len())?;
    if head.eq_ignore_ascii_case(keyword) {
        s.get(keyword.len()..)
    } else {
        None
    }
}

/// Match a standalone contract line such as `TASK COMPLETE: ...`, `**TASK COMPLETE:** ...`,
/// `**TASK COMPLETE**: ...`, `` `TASK COMPLETE:` ... ``, `### TASK COMPLETE: ...`, or
/// `- **NEEDS DECISION:** ...` without ever panicking on UTF-8 byte boundaries.
fn match_contract_line<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let mut s = strip_markdown_block_prefix(line);
    let opener = if let Some(r) = s.strip_prefix("**") {
        s = r;
        Some("**")
    } else if let Some(r) = s.strip_prefix("__") {
        s = r;
        Some("__")
    } else if let Some(r) = s.strip_prefix('`') {
        s = r;
        Some("`")
    } else if let Some(r) = s.strip_prefix('*') {
        s = r;
        Some("*")
    } else if let Some(r) = s.strip_prefix('_') {
        s = r;
        Some("_")
    } else {
        None
    };

    let mut rest = strip_ascii_keyword_prefix(s, keyword)?;
    let mut closed = false;
    if let Some(op) = opener {
        if let Some(r) = rest.strip_prefix(op) {
            rest = r;
            closed = true;
        }
    }
    let rest_trimmed = rest.trim_start_matches([' ', '\t']);
    let mut after_colon = rest_trimmed
        .strip_prefix(':')
        .or_else(|| rest_trimmed.strip_prefix('：'))?;
    if !closed {
        if let Some(op) = opener {
            if let Some(r) = after_colon.strip_prefix(op) {
                after_colon = r;
                closed = true;
            }
        }
    }
    let mut val = after_colon.trim_start_matches([' ', '\t']);
    if !closed {
        if let Some(op) = opener {
            if let Some(stripped_end) = val.trim_end().strip_suffix(op) {
                val = stripped_end.trim_end();
            }
        }
    }
    Some(val)
}

fn is_plain_continuation_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() || is_horizontal_rule(t) {
        return false;
    }
    if match_contract_line(t, "TASK COMPLETE").is_some()
        || match_contract_line(t, "NEEDS DECISION").is_some()
    {
        return false;
    }
    if t.starts_with('>') {
        return false;
    }
    let hashes = t.bytes().take_while(|b| *b == b'#').count();
    if hashes > 0
        && t.get(hashes..)
            .is_some_and(|r| r.starts_with(' ') || r.starts_with('\t'))
    {
        return false;
    }
    !(t.starts_with("- ")
        || t.starts_with("* ")
        || t.starts_with("+ ")
        || t.starts_with("-\t")
        || t.starts_with("*\t")
        || t.starts_with("+\t"))
}

fn parse_task_complete(text: &str) -> Option<ParsedCompletion> {
    let normalized = text.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let in_fence = fenced_line_flags(&lines);

    let mut last_idx = lines.len();
    while last_idx > 0 {
        let i = last_idx - 1;
        if !in_fence[i] && (lines[i].trim().is_empty() || is_horizontal_rule(lines[i])) {
            last_idx = i;
            continue;
        }
        break;
    }
    if last_idx == 0 {
        return None;
    }
    let last_idx = last_idx - 1;
    if in_fence[last_idx] {
        return None;
    }

    let mut idx = last_idx;
    let inline = loop {
        if let Some(val) = match_contract_line(lines[idx], "TASK COMPLETE") {
            break val;
        }
        if idx == 0 || in_fence[idx - 1] || !is_plain_continuation_line(lines[idx]) {
            return None;
        }
        idx -= 1;
    };

    let mut parts = Vec::new();
    let first = inline.trim();
    if !first.is_empty() {
        parts.push(first);
    }
    for cont in &lines[idx + 1..=last_idx] {
        let t = cont.trim();
        if !t.is_empty() {
            parts.push(t);
        }
    }
    let summary = if parts.is_empty() {
        "Completed".to_string()
    } else {
        parts.join(" ")
    };
    let prose = lines[..idx].join("\n").trim().to_string();
    Some(ParsedCompletion { summary, prose })
}

/// Strip a trailing `TASK COMPLETE:` contract line from seat prose when present, returning the
/// prose above it if non-empty (or the trimmed original if nothing else was written).
pub(crate) fn strip_trailing_task_complete(text: &str) -> String {
    match parse_task_complete(text) {
        Some(done) if !done.prose.is_empty() => done.prose,
        _ => text.trim().to_string(),
    }
}

fn parse_needs_decision(text: &str) -> Option<ParsedDecision> {
    let normalized = text.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let in_fence = fenced_line_flags(&lines);
    let (idx, rest) = lines.iter().enumerate().rev().find_map(|(i, line)| {
        if in_fence[i] {
            return None;
        }
        match_contract_line(line, "NEEDS DECISION").map(|val| (i, val.trim()))
    })?;
    let (kind, question) = if let Some(q) = rest.strip_prefix("[multi]") {
        ("multi", q.trim())
    } else if rest.to_ascii_lowercase().contains("(multi-select)")
        || rest.to_ascii_lowercase().contains("(select all that apply)")
    {
        ("multi", rest)
    } else {
        ("choice", rest)
    };
    if question.is_empty() {
        return None;
    }
    let mut options = Vec::new();
    for line in &lines[idx + 1..] {
        let t = line.trim();
        let Some(body) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) else {
            break;
        };
        let (label, detail) = if let Some((l, d)) = body.split_once(" \u{2014} ") {
            (l.trim(), Some(d.trim()))
        } else {
            (body.trim(), None)
        };
        if !label.is_empty() {
            options.push(json!({
                "id": format!("opt-{}", options.len() + 1),
                "label": label,
                "detail": detail,
            }));
        }
        if options.len() >= 8 {
            break;
        }
    }
    let prose = lines[..idx].join("\n").trim().to_string();
    Some(ParsedDecision {
        kind,
        question: question.to_string(),
        options,
        prose,
    })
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
    let diagnostics = if session_failed {
        state.sessions.diagnostics(session_id)
    } else {
        None
    };
    if session_failed {
        tracing::warn!(
            session_id = %session_id,
            exit_code = ?exit_code,
            diagnostics = ?diagnostics,
            "session exited with failure"
        );
    }

    // Always close the session row if it exists.
    let _ = state.db.write(|tx| {
        tx.execute(
            "update sessions set state = ?, closed_at = coalesce(closed_at, ?) where id = ?",
            (session_state, now, session_id),
        )?;
        Ok(())
    });

    // Release any open resource claims held directly by this session even if no run row exists.
    let freed_claim_early = release_session_claims(state, session_id, None, None, now);

    // Handle exit of a dedicated or in-flight Epoch Brief wrap-up session.
    if let Some(pending) = tracker.take_epoch_wrapup(session_id) {
        if freed_claim_early {
            state.nudge_scheduler();
        }
        return crate::runtime::epoch::complete_epoch_wrapup(
            state,
            tracker,
            session_id,
            pending,
            &acc.closing_reply,
            session_failed,
            now,
        );
    }

    let Some(run) = latest_run_for_session(state, session_id) else {
        if freed_claim_early {
            state.nudge_scheduler();
        }
        return TurnOutcome::Ignored;
    };
    let run_already_ended = run.ended_at.is_some();
    let Some(task_id) = run.task_id.clone() else {
        if freed_claim_early {
            state.nudge_scheduler();
        }
        return TurnOutcome::Ignored;
    };
    let Ok(Some(task)) = state.db.get_task(&task_id) else {
        if freed_claim_early {
            state.nudge_scheduler();
        }
        return TurnOutcome::Ignored;
    };

    let release_trunk = (!run_already_ended
        || matches!(task.status.as_str(), "idle" | "waiting_workers"))
        && !tracker.is_task_landing(&task.id)
        && !has_other_open_run(state, &task.id, &run.id);
    let freed_claim_task = release_session_claims(
        state,
        session_id,
        release_trunk.then_some(task.id.as_str()),
        task.project_id.as_deref(),
        now,
    );
    // Avoid releasing a trunk lease acquired by an active landing or a freshly dispatched retry
    // when a delayed SessionExit arrives for an already-ended run (t1717).
    if release_trunk {
        tracker.release_all_trunks_for_task(&task.id);
    }

    let was_restarting_for_reply = tracker.take_restarting_for_reply(&task.id);
    let task_already_completed = matches!(task.status.as_str(), "completed" | "landing_queued");
    let run_outcome = if was_restarting_for_reply {
        "terminated"
    } else if task_already_completed {
        "completed"
    } else if session_failed {
        "failed"
    } else {
        "ended"
    };
    let run_note = if was_restarting_for_reply {
        Some(PAUSED_FOR_REPLY_NOTE)
    } else {
        diagnostics.as_deref()
    };
    // Read reassembled peephole closing reply BEFORE `consume_run_activity_json_stripped` clears it.
    let peephole_reply = state.sessions.peephole.closing_reply(&run.id);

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

    let adapter_opt = session_row
        .as_ref()
        .and_then(|s| state.adapters.get(&s.adapter_id).ok());
    let is_delta_adapter = adapter_opt.as_ref().is_some_and(|ad| {
        ad.info().capabilities.output_framing.value
            == warmstart_adapters::capabilities::OutputFraming::Delta
    });
    let effective_exit_reply = if acc.result_seen && !acc.closing_reply.trim().is_empty() {
        acc.closing_reply.clone()
    } else if is_delta_adapter && !peephole_reply.trim().is_empty() {
        peephole_reply.clone()
    } else if !acc.closing_reply.trim().is_empty() {
        acc.closing_reply.clone()
    } else {
        peephole_reply.clone()
    };

    let is_arbitrating = crate::runtime::debate::is_debate_arbitrating(state, &task);
    let candidate_closing_prose = if !acc.is_error
        && !was_restarting_for_reply
        && acc.settled_run_id.as_deref() != Some(run.id.as_str())
    {
        prose_for_reply(is_arbitrating, &effective_exit_reply)
            .filter(|prose| !run_has_equivalent_agent_message(state, &run.id, prose))
    } else {
        None
    };
    let will_post_closing = candidate_closing_prose.is_some();
    let activity_json = consume_run_activity_json_stripped(state, &run.id, will_post_closing);

    // Persist metering, cost, and activity first without closing `ended_at`/`outcome` so a
    // terminal contract handler below can still record the exact `completed`/`blocked` outcome.
    let _ = state.db.write(|tx| {
        if will_post_closing && activity_json.is_some() {
            tx.execute(
                "update runs
                    set input_tokens = max(input_tokens, ?),
                        output_tokens = max(output_tokens, ?),
                        cache_read_tokens = max(cache_read_tokens, ?),
                        cache_write_tokens = max(cache_write_tokens, ?),
                        model = coalesce(?, model),
                        cost_model_id = coalesce(?, cost_model_id),
                        list_usd = coalesce(?, list_usd),
                        activity_json = ?
                  where id = ?",
                (
                    acc.input_tokens,
                    acc.output_tokens,
                    acc.cache_read_tokens,
                    acc.cache_write_tokens,
                    effective_model,
                    cost_model_id.as_deref(),
                    list_usd,
                    activity_json.as_deref(),
                    &run.id,
                ),
            )?;
        } else {
            tx.execute(
                "update runs
                    set input_tokens = max(input_tokens, ?),
                        output_tokens = max(output_tokens, ?),
                        cache_read_tokens = max(cache_read_tokens, ?),
                        cache_write_tokens = max(cache_write_tokens, ?),
                        model = coalesce(?, model),
                        cost_model_id = coalesce(?, cost_model_id),
                        list_usd = coalesce(?, list_usd),
                        activity_json = coalesce(?, activity_json)
                  where id = ?",
                (
                    acc.input_tokens,
                    acc.output_tokens,
                    acc.cache_read_tokens,
                    acc.cache_write_tokens,
                    effective_model,
                    cost_model_id.as_deref(),
                    list_usd,
                    activity_json.as_deref(),
                    &run.id,
                ),
            )?;
        }
        Ok(())
    });

    if !run_already_ended
        && !task_already_completed
        && !session_failed
        && !deliberate_close
        && !was_restarting_for_reply
        && acc.settled_run_id.as_deref() != Some(run.id.as_str())
        && task.status == "running"
    {
        if let Some(outcome) = try_settle_terminal_contracts(
            state,
            tracker,
            session_id,
            &run.id,
            &task,
            &effective_exit_reply,
            &peephole_reply,
            false,
            now,
        ) {
            state.sessions.peephole.forget_reply(&run.id);
            if freed_claim_early || freed_claim_task {
                state.nudge_scheduler();
            }
            return outcome;
        }
    }

    let _ = state.db.write(|tx| {
        tx.execute(
            "update runs
                set ended_at = coalesce(ended_at, ?),
                    outcome = coalesce(outcome, ?),
                    note = coalesce(note, ?)
              where id = ?",
            (now, run_outcome, run_note, &run.id),
        )?;
        Ok(())
    });

    stamp_closing_plan_and_quota(state, &run.id, now);

    // Post closing assistant reply once for this run when non-empty and not already settled.
    let mut posted_closing = false;
    if let Some(prose) = candidate_closing_prose {
        if let Ok(mid) = append_task_message(&state.db, &task.id, "agent", &prose, Some(&run.id), None, None, now) {
            crate::rpc::tasks::anchor_thread_message(state, &task.id, mid);
            posted_closing = true;
        }
    }
    state.sessions.peephole.forget_reply(&run.id);

    if freed_claim_early || freed_claim_task || task.status == "ready" {
        state.nudge_scheduler();
    }

    if task_already_completed {
        if posted_closing {
            if let Ok(Some(fresh)) = state.db.get_task(&task.id) {
                broadcast_task_changed(state, &fresh);
            }
        }
        let should_land = task.kind == "work"
            && task.landed_head_sha.is_none()
            && !tracker.is_task_landing(&task.id)
            && (task.status == "landing_queued"
                || (task.branch.is_none()
                    && !matches!(task.finish_policy.as_str(), "await-human" | "report-only"))
                || crate::runtime::auto_land::task_needs_auto_land(state, &task))
            && task
                .project_id
                .as_deref()
                .is_none_or(|pid| tracker.project_landing_holder(pid).is_none());
        if should_land {
            return TurnOutcome::NeedsAutoLand { task_id: task.id };
        }
        return TurnOutcome::Updated;
    }

    if matches!(task.status.as_str(), "cancelled" | "failed") {
        if posted_closing {
            if let Ok(Some(fresh)) = state.db.get_task(&task.id) {
                broadcast_task_changed(state, &fresh);
            }
        }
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
        return park_task(state, &task.id, TaskStatus::AwaitingHuman, Some(reason), now);
    }

    if was_restarting_for_reply {
        if task.status == "cancelling" {
            if let Ok(updated) = set_status(
                &state.db,
                &task.id,
                TaskStatus::Ready,
                StatusExtra {
                    assignee: Some(None),
                    hold_reason: Some(None),
                    ..Default::default()
                },
                now,
            ) {
                let _ = admit(&state.db, &task.id, now);
                let updated = state.db.get_task(&task.id).ok().flatten().unwrap_or(updated);
                broadcast_task_changed(state, &updated);
                if updated.status == "ready" {
                    state.nudge_scheduler();
                }
                return TurnOutcome::Requeued {
                    task_id: updated.id,
                };
            }
        }
        return TurnOutcome::Updated;
    }

    // If a helper call (`deferQuestion` / `agent.awaitHuman`) already ended this run, do not
    // clobber the task status or hold_reason (the operator may even have answered and requeued it).
    if run_already_ended {
        if posted_closing {
            if let Ok(Some(fresh)) = state.db.get_task(&task.id) {
                broadcast_task_changed(state, &fresh);
            }
        }
        if !has_other_open_run(state, &task.id, &run.id) && should_resume_ended_turn(state, &task) {
            if let Ok(updated) = set_status(
                &state.db,
                &task.id,
                TaskStatus::Ready,
                StatusExtra {
                    assignee: Some(None),
                    hold_reason: Some(None),
                    hold_until: Some(None),
                    ..Default::default()
                },
                now,
            ) {
                let _ = admit(&state.db, &task.id, now);
                let updated = state.db.get_task(&task.id).ok().flatten().unwrap_or(updated);
                broadcast_task_changed(state, &updated);
                if updated.status == "ready" {
                    state.nudge_scheduler();
                }
                return TurnOutcome::Requeued {
                    task_id: updated.id,
                };
            }
        }
        if task.status == "awaiting_human" {
            return TurnOutcome::Parked {
                task_id: task.id,
                status: "awaiting_human".to_string(),
            };
        }
        return TurnOutcome::Updated;
    }

    // Requeue when the human left queued follow-up messages (or a delegation/brief wake arrived)
    // while the turn was running.
    let queued_count = count_queued_followups(state, &task.id);
    if !deliberate_close && (queued_count > 0 || should_requeue_for_delegation_wake(state, &task.id)) {
        let _ = crate::runtime::epoch::maybe_trigger_turn_end_rollout(
            state,
            tracker,
            &task,
            session_id,
            acc.vendor_compact_seen,
            true,
            false,
            now,
        );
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
            let _ = admit(&state.db, &task.id, now);
            let updated = state.db.get_task(&task.id).ok().flatten().unwrap_or(updated);
            broadcast_task_changed(state, &updated);
            if updated.status == "ready" {
                state.nudge_scheduler();
            }
            return TurnOutcome::Requeued {
                task_id: updated.id,
            };
        }
    }

    if !deliberate_close
        && !session_failed
        && (task.status == "waiting_workers"
            || (exit_code == Some(0) && (acc.result_seen || posted_closing)))
    {
        let target = peaceful_rest_status(state, &task.id);
        return park_task(state, &task.id, target, None, now);
    }

    // Completion invariant (AGENTS.md): a clean exit without `task_complete` NEVER completes a task.
    let target_status = if task.kind == "conversation" && !session_failed {
        TaskStatus::PausedUser
    } else {
        TaskStatus::AwaitingHuman
    };
    let exit_note = match exit_code {
        Some(code) => format!("exit {code}"),
        None => "no exit code".to_string(),
    };
    let reason = if acc.is_error {
        match diagnostics.as_deref().filter(|d| !d.trim().is_empty()) {
            Some(diag) => format!(
                "Run ended with an error ({exit_note}) without calling task_complete: {diag}"
            ),
            None => format!("Run ended with an error ({exit_note}) without calling task_complete."),
        }
    } else if !deliberate_close && exit_code.is_some_and(|c| c != 0) {
        match diagnostics.as_deref().filter(|d| !d.trim().is_empty()) {
            Some(diag) => format!(
                "Run exited unexpectedly ({exit_note}) without calling task_complete: {diag}"
            ),
            None => format!(
                "Run exited unexpectedly ({exit_note}) without calling task_complete."
            ),
        }
    } else {
        format!("Run exited ({exit_note}) without calling task_complete; handed back for review.")
    };
    if diagnostics.is_none() && session_failed {
        // Nothing emitted on stderr; keep the run note aligned with the failure reason.
        let _ = state.db.write(|tx| {
            tx.execute(
                "update runs set note = coalesce(note, ?) where id = ?",
                (&reason, &run.id),
            )?;
            Ok(())
        });
    }
    if let Ok(mid) = append_task_message(
        &state.db,
        &task.id,
        "system",
        &reason,
        Some(&run.id),
        None,
        None,
        now,
    ) {
        crate::rpc::tasks::anchor_thread_message(state, &task.id, mid);
    }
    let parked = park_task(state, &task.id, target_status, Some(reason), now);
    if !session_failed && !deliberate_close {
        let _ = crate::runtime::epoch::maybe_trigger_turn_end_rollout(
            state,
            tracker,
            &task,
            session_id,
            acc.vendor_compact_seen,
            false,
            false,
            now,
        );
    }
    parked
}

pub(crate) fn stamp_closing_plan_and_quota(state: &RpcState, run_id: &str, now: i64) {
    // Stamp plan and closing quota snapshot when available (never clobbering existing values).
    if let Ok(Some((worker_id, started_at, plan_id, plan_source, quota_after_json))) =
        state.db.read(|conn| {
            let mut stmt = conn.prepare(
                "select worker_id, started_at, plan_id, plan_source, quota_after_json
                   from runs where id = ?",
            )?;
            let mut rows = stmt.query((run_id,))?;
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
            crate::pricing::stamp_run_plan(state, run_id, &[]);
        }
        if quota_after_json.is_none() {
            if let Some(q) = crate::pricing::snapshot_to_run_quota_json(state, &worker_id, now) {
                let sampled_at = q.get("sampledAt").and_then(serde_json::Value::as_i64).unwrap_or(0);
                if sampled_at >= started_at {
                    crate::pricing::set_run_quota(state, run_id, "after", Some(&q));
                }
            }
        }
    }
}

fn park_task(
    state: &RpcState,
    task_id: &str,
    status: TaskStatus,
    reason: Option<String>,
    now: i64,
) -> TurnOutcome {
    match set_status(
        &state.db,
        task_id,
        status,
        StatusExtra {
            hold_reason: Some(reason),
            assignee: matches!(status, TaskStatus::Idle | TaskStatus::WaitingWorkers)
                .then_some(None),
            ..Default::default()
        },
        now,
    ) {
        Ok(updated) => {
            // A brief may have arrived after the run closed but before the task parked.
            if matches!(status, TaskStatus::Idle | TaskStatus::WaitingWorkers)
                && should_resume_ended_turn(state, &updated)
            {
                if let Ok(task) =
                    warmstart_workflow::lifecycle::resume_task(&state.db, task_id, now)
                {
                    broadcast_task_changed(state, &task);
                    if task.status == "ready" {
                        state.nudge_scheduler();
                    }
                    return TurnOutcome::Requeued {
                        task_id: updated.id,
                    };
                }
            }
            broadcast_task_changed(state, &updated);
            TurnOutcome::Parked {
                task_id: updated.id,
                status: updated.status,
            }
        }
        Err(_) => TurnOutcome::Updated,
    }
}

fn broadcast_session_changed(state: &RpcState, session_id: &str) {
    if let Some(session) = crate::rpc::sessions::session_json_by_id(state, session_id) {
        state.broadcast(&json!({
            "type": "session.changed",
            "sessionId": session_id,
            "session": session,
        }));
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

fn release_session_claims(
    state: &RpcState,
    session_id: &str,
    task_id: Option<&str>,
    project_id: Option<&str>,
    now: i64,
) -> bool {
    let affected = state
        .db
        .write(|tx| {
            let mut resources = Vec::<String>::new();
            {
                let mut stmt = tx.prepare(
                    "select distinct resource_id from resource_claims
                      where holder = ? and released_at is null",
                )?;
                let rows = stmt.query_map((session_id,), |r| r.get::<_, String>(0))?;
                for r in rows {
                    resources.push(r?);
                }
            }
            tx.execute(
                "update resource_claims set released_at = ? where holder = ? and released_at is null",
                (now, session_id),
            )?;
            if let (Some(tid), Some(pid)) = (task_id, project_id) {
                let trunk_res = format!("trunk:{pid}");
                let changed = tx.execute(
                    "update resource_claims set released_at = ?
                      where resource_id = ? and holder = ? and released_at is null",
                    (now, &trunk_res, tid),
                )?;
                if changed > 0 && !resources.contains(&trunk_res) {
                    resources.push(trunk_res);
                }
            }
            Ok(resources)
        })
        .unwrap_or_default();
    let freed = !affected.is_empty();
    for rid in affected {
        crate::rpc::system::broadcast_resource_changed(state, &rid);
    }
    freed
}

pub(crate) fn run_has_equivalent_agent_message(state: &RpcState, run_id: &str, candidate: &str) -> bool {
    let cand = candidate.trim();
    if cand.is_empty() {
        return false;
    }
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select text, event from task_messages where run_id = ? and role = 'agent'",
            )?;
            let mut rows = stmt.query((run_id,))?;
            while let Some(row) = rows.next()? {
                let existing_raw: String = row.get(0)?;
                let event: Option<String> = row.get(1)?;
                let existing = existing_raw.trim();
                if existing == cand {
                    return Ok(true);
                }
                if event.is_none()
                    && existing.len().min(cand.len()) >= 64
                    && (existing.starts_with(cand) || cand.starts_with(existing))
                {
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .unwrap_or(false)
}

pub(crate) fn peaceful_rest_status(state: &RpcState, task_id: &str) -> TaskStatus {
    if state.db.read(|conn| {
        Ok(conn.query_row(
            "select exists(select 1 from delegation_brief_alarms a where a.task_id = ? and a.enabled = 1
                and (a.worker_watch = 1 or exists(select 1 from tasks c where c.parent_task_id = a.task_id
                    and c.deleted_at is null and c.status not in ('completed', 'cancelled', 'failed'))))",
            (task_id,),
            |row| row.get::<_, bool>(0),
        )?)
    }).unwrap_or(false)
    {
        TaskStatus::WaitingWorkers
    } else {
        TaskStatus::Idle
    }
}

fn should_resume_ended_turn(state: &RpcState, task: &warmstart_db::Task) -> bool {
    match task.status.as_str() {
        "idle" | "waiting_workers" => {
            count_queued_followups(state, &task.id) > 0
                || should_requeue_for_delegation_wake(state, &task.id)
        }
        "awaiting_human" => {
            !crate::runtime::subtask_brief::get_subtask_brief_alarm(&state.db, &task.id)
                .ok()
                .flatten()
                .is_some_and(|alarm| alarm.worker_watch)
                && should_requeue_for_delegation_wake(state, &task.id)
        }
        _ => false,
    }
}

fn should_requeue_for_delegation_wake(state: &RpcState, task_id: &str) -> bool {
    crate::runtime::delegation::has_undelivered_delegation_wake(state, task_id)
        && open_questions(&state.db, Some(task_id))
            .unwrap_or_default()
            .is_empty()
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

fn session_uses_delta_framing(
    state: &RpcState,
    session_id: &str,
    acc: &mut TurnAccumulator,
) -> bool {
    if let Some(cached) = acc.is_delta_framing {
        return cached;
    }
    let Some(row) = read_session_row(state, session_id) else {
        return false;
    };
    let is_delta = state.adapters.get(&row.adapter_id).ok().is_some_and(|ad| {
        ad.info().capabilities.output_framing.value
            == warmstart_adapters::capabilities::OutputFraming::Delta
    });
    acc.is_delta_framing = Some(is_delta);
    is_delta
}

fn extract_raw_text(event: &Value) -> Option<&str> {
    if let Some(s) = event.get("text").and_then(Value::as_str) {
        if !s.is_empty() {
            return Some(s);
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
