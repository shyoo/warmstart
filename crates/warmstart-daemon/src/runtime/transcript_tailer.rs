//! Incremental metering for adapters that publish usage in a JSONL transcript.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::DateTime;
use serde_json::{json, Value};
use warmstart_adapters::capabilities::Metering;
use warmstart_cost::{CostModel, CostModelFile, RunUsage};

use crate::rpc::RpcState;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageTotals {
    pub input: i64,
    pub output: i64,
    pub thinking: i64,
    pub cache_read: i64,
    pub cache_write_1h: i64,
    pub cache_write_5m: i64,
}

impl UsageTotals {
    fn context_tokens(&self) -> i64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_writes())
    }

    fn cache_writes(&self) -> i64 {
        self.cache_write_1h.saturating_add(self.cache_write_5m)
    }

    fn tokens_since_compact(&self) -> i64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_writes())
    }

    /// Keep a high-water mark for each counter even if a later snapshot omits it.
    fn credit_snapshot(&mut self, snapshot: &Self) -> Self {
        fn credit(high: &mut i64, current: i64) -> i64 {
            let delta = (current - *high).max(0);
            *high = (*high).max(current);
            delta
        }

        Self {
            input: credit(&mut self.input, snapshot.input),
            output: credit(&mut self.output, snapshot.output),
            thinking: credit(&mut self.thinking, snapshot.thinking),
            cache_read: credit(&mut self.cache_read, snapshot.cache_read),
            cache_write_1h: credit(&mut self.cache_write_1h, snapshot.cache_write_1h),
            cache_write_5m: credit(&mut self.cache_write_5m, snapshot.cache_write_5m),
        }
    }
}

fn count(value: &Value) -> i64 {
    value.as_i64().unwrap_or(0).max(0)
}

fn optional_string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

pub fn sum_usage_block(usage: &Value) -> UsageTotals {
    let parts = usage["iterations"]
        .as_array()
        .filter(|parts| !parts.is_empty())
        .map_or_else(|| std::slice::from_ref(usage), Vec::as_slice);
    let mut totals = UsageTotals::default();
    for part in parts {
        let cache = &part["cache_creation"];
        let (one_hour, five_minutes) = if cache.is_object() {
            (
                count(&cache["ephemeral_1h_input_tokens"]),
                count(&cache["ephemeral_5m_input_tokens"]),
            )
        } else {
            (0, count(&part["cache_creation_input_tokens"]))
        };
        totals.input = totals.input.saturating_add(count(&part["input_tokens"]));
        totals.output = totals.output.saturating_add(count(&part["output_tokens"]));
        totals.cache_read = totals
            .cache_read
            .saturating_add(count(&part["cache_read_input_tokens"]));
        totals.cache_write_1h = totals.cache_write_1h.saturating_add(one_hour);
        totals.cache_write_5m = totals.cache_write_5m.saturating_add(five_minutes);
    }
    // Claude reports thinking once per turn, outside the sampling iterations.
    totals.thinking = count(&usage["output_tokens_details"]["thinking_tokens"]);
    totals
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptEvent {
    Turn {
        request_id: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        totals: UsageTotals,
        context_tokens: i64,
        ts_ms: Option<i64>,
    },
    CompactBoundary {
        trigger: Option<String>,
        pre_tokens: Option<i64>,
        duration_ms: Option<i64>,
        ts_ms: Option<i64>,
    },
}

pub fn parse_transcript_line(line: &str) -> Option<TranscriptEvent> {
    let record: Value = serde_json::from_str(line).ok()?;
    if record["payload_type"] == "runtime.session" {
        return parse_muse_record(&record);
    }
    let ts_ms = record["timestamp"]
        .as_str()
        .and_then(|stamp| DateTime::parse_from_rfc3339(stamp).ok())
        .map(|stamp| stamp.timestamp_millis());
    match record["type"].as_str()? {
        "assistant" => {
            let message = &record["message"];
            if message["model"] == "<synthetic>" || !message["usage"].is_object() {
                return None;
            }
            let totals = sum_usage_block(&message["usage"]);
            Some(TranscriptEvent::Turn {
                request_id: optional_string(&record["requestId"]),
                model: optional_string(&message["model"]),
                effort: optional_string(&record["effort"]),
                context_tokens: totals.context_tokens(),
                totals,
                ts_ms,
            })
        }
        "system" if record["subtype"] == "compact_boundary" => {
            let meta = &record["compactMetadata"];
            Some(TranscriptEvent::CompactBoundary {
                trigger: optional_string(&meta["trigger"]),
                pre_tokens: meta["preTokens"].as_i64(),
                duration_ms: meta["durationMs"].as_i64(),
                ts_ms,
            })
        }
        _ => None,
    }
}

fn parse_muse_record(record: &Value) -> Option<TranscriptEvent> {
    let payload = &record["payload"];
    let event = &payload["event"];
    let usage = &event["usage"];
    if event["kind"] != "model_completed" || !usage.is_object() {
        return None;
    }
    let cache_read = match count(&usage["cache_read_tokens"]) {
        0 => count(&usage["cached_tokens"]),
        tokens => tokens,
    };
    let cache_write = count(&usage["cache_write_tokens"]);
    // Muse includes the cached prefix in input and reports no write TTL.
    let totals = UsageTotals {
        input: (count(&usage["input_tokens"]) - cache_read)
            .saturating_sub(cache_write)
            .max(0),
        output: count(&usage["output_tokens"]),
        thinking: count(&usage["reasoning_tokens"]),
        cache_read,
        cache_write_1h: cache_write,
        cache_write_5m: 0,
    };
    Some(TranscriptEvent::Turn {
        request_id: optional_string(&payload["source_run_record_id"]),
        model: optional_string(&event["model"]),
        effort: None,
        context_tokens: totals.context_tokens(),
        totals,
        ts_ms: record["recorded_at"]
            .as_i64()
            .map(|micros| micros.div_euclid(1000) + i64::from(micros.rem_euclid(1000) >= 500)),
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PollSessionResult {
    pub events_processed: usize,
    pub turns_credited: usize,
    pub compact_boundaries: usize,
    pub context_tokens: Option<i64>,
}

#[derive(Default)]
struct Cursor {
    path: PathBuf,
    offset: u64,
    partial_line: Vec<u8>,
    credited: HashMap<String, UsageTotals>,
}

#[derive(Clone, Default)]
pub struct TranscriptTailer {
    sessions: Arc<Mutex<HashMap<String, Cursor>>>,
}

impl TranscriptTailer {
    pub fn forget_session(&self, session_id: &str) {
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.remove(session_id);
        }
    }
}

pub fn poll_session(
    state: &RpcState,
    tailer: &TranscriptTailer,
    session_id: &str,
    now: i64,
) -> PollSessionResult {
    // Serialize reads and credits for a cursor. Advance it only after the DB transaction commits.
    let Ok(mut cursors) = tailer.sessions.lock() else {
        return PollSessionResult::default();
    };
    let Ok(Some(session)) = state.db.get_session(session_id) else {
        return PollSessionResult::default();
    };
    if session.closed_at.is_some() || !matches!(session.state.as_str(), "live" | "idle") {
        return PollSessionResult::default();
    }
    let Ok(adapter) = state.adapters.get(&session.adapter_id) else {
        return PollSessionResult::default();
    };
    let info = adapter.info();
    if info.capabilities.metering.value != Metering::Transcript {
        return PollSessionResult::default();
    }
    let Some(path) = session.transcript_path.as_deref().map(PathBuf::from) else {
        return PollSessionResult::default();
    };
    let Ok(mut file) = File::open(&path) else {
        return PollSessionResult::default();
    };
    let Ok(metadata) = file.metadata() else {
        return PollSessionResult::default();
    };
    if !metadata.is_file() {
        return PollSessionResult::default();
    }

    let cursor = cursors.entry(session_id.to_owned()).or_default();
    let continuing =
        warmstart_os::same_path(&cursor.path, &path) && cursor.offset <= metadata.len();
    let offset = if continuing { cursor.offset } else { 0 };
    if offset == metadata.len() {
        // Remember truncation to an empty file so the next append starts at byte zero.
        if !continuing {
            cursor.path = path;
            cursor.offset = 0;
            cursor.partial_line.clear();
        }
        return PollSessionResult::default();
    }
    let mut bytes = if continuing {
        cursor.partial_line.clone()
    } else {
        Vec::new()
    };
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return PollSessionResult::default();
    }
    let Ok(read) = file.take(metadata.len() - offset).read_to_end(&mut bytes) else {
        return PollSessionResult::default();
    };
    let mut lines = bytes.rsplitn(2, |byte| *byte == b'\n');
    let partial_line = lines.next().unwrap_or_default();
    let events: Vec<_> = lines
        .next()
        .into_iter()
        .flat_map(|complete| complete.split(|byte| *byte == b'\n'))
        .filter_map(|line| parse_transcript_line(std::str::from_utf8(line).ok()?))
        .collect();

    let mut credited = HashMap::new();
    let mut result = PollSessionResult::default();
    let mut changed_run = None;
    if !events.is_empty() {
        let write = state.db.write(|tx| {
            // Recheck the session after I/O, before applying this batch.
            let live = tx.query_row(
                "select exists(select 1 from sessions where id = ? and closed_at is null
                    and state in ('live', 'idle') and transcript_path = ?)",
                (session_id, &session.transcript_path),
                |row| row.get::<_, bool>(0),
            )?;
            if !live {
                return Ok(false);
            }
            let mut active = tx.prepare_cached(
                "select id, started_at, model, cost_model_id from runs
                  where session_id = ? and ended_at is null order by started_at desc, id desc limit 1",
            )?;
            let mut runs = active.query([session_id])?;
            let run = match runs.next()? {
                Some(row) => Some((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                )),
                None => None,
            };
            let cost_model_id = run
                .as_ref()
                .and_then(|(_, _, _, id)| id.as_deref())
                .unwrap_or(&info.policy.cost_model_id);
            let cost_model = state.cost_models.get(cost_model_id);
            let mut session_model = session.model.as_deref();
            let mut run_model = run.as_ref().and_then(|(_, _, model, _)| model.as_deref());

            for event in &events {
                result.events_processed += 1;
                let TranscriptEvent::Turn {
                    request_id, model, effort, totals, ts_ms, ..
                } = event else {
                    let TranscriptEvent::CompactBoundary {
                        trigger,
                        pre_tokens,
                        duration_ms,
                        ts_ms,
                    } = event
                    else {
                        continue;
                    };
                    let cts = ts_ms.unwrap_or(now);
                    let trig = trigger.as_deref().unwrap_or("auto");
                    let task_id_opt: Option<String> = {
                        let mut q = tx.prepare_cached(
                            "select task_id from runs where session_id = ? and task_id is not null order by started_at desc limit 1",
                        )?;
                        let mut rs = q.query([session_id])?;
                        match rs.next()? {
                            Some(r) => r.get(0)?,
                            None => None,
                        }
                    };
                    let exists: bool = tx.query_row(
                        "select exists(select 1 from compactions where session_id = ? and landed_at = ? and trigger = ?)",
                        (session_id, cts, trig),
                        |r| r.get(0),
                    )?;
                    if !exists {
                        tx.execute(
                            "insert into compactions (session_id, task_id, trigger, reason, pre_tokens, post_tokens, duration_ms, asked_at, landed_at, ts)
                             values (?, ?, ?, null, ?, null, ?, null, ?, ?)",
                            (session_id, task_id_opt.as_deref(), trig, pre_tokens, duration_ms, cts, cts),
                        )?;
                    }
                    tx.execute(
                        "update sessions set tokens_since_compact = 0 where id = ?",
                        [session_id],
                    )?;
                    result.compact_boundaries += 1;
                    continue;
                };

                let (delta, high_water) = if let Some(id) = request_id {
                    let previous = match credited.get(id).or_else(|| cursor.credited.get(id)) {
                        Some(totals) => Some(totals.clone()),
                        None => {
                            // The turn row also protects replays after a cursor is evicted.
                            let mut query = tx.prepare_cached(
                                "select input_tokens, output_tokens, thinking_tokens, cache_read_tokens,
                                        cache_write_1h_tokens, cache_write_5m_tokens
                                   from turns where session_id = ? and request_id = ?",
                            )?;
                            let mut rows = query.query((session_id, id))?;
                            match rows.next()? {
                                Some(row) => Some(UsageTotals {
                                    input: row.get(0)?,
                                    output: row.get(1)?,
                                    thinking: row.get(2)?,
                                    cache_read: row.get(3)?,
                                    cache_write_1h: row.get(4)?,
                                    cache_write_5m: row.get(5)?,
                                }),
                                None => None,
                            }
                        }
                    };
                    let seen = previous.is_some();
                    let mut high_water = previous.unwrap_or_default();
                    let delta = high_water.credit_snapshot(totals);
                    if seen && delta == UsageTotals::default() {
                        continue;
                    }
                    credited.insert(id.clone(), high_water.clone());
                    (delta, high_water)
                } else {
                    (totals.clone(), totals.clone())
                };

                let effective_model = model.as_deref().or(run_model).or(session_model);
                let tokenizer = cost_model
                    .zip(effective_model)
                    .and_then(|(cm, model)| cm.model_spec(model))
                    .map(|spec| spec.tokenizer);
                let context_tokens = high_water.context_tokens();
                tx.execute(
                    "insert into turns (session_id, request_id, ts, model, effort, input_tokens,
                        output_tokens, thinking_tokens, cache_read_tokens, cache_write_1h_tokens,
                        cache_write_5m_tokens, context_tokens, tokenizer, cost_model_id)
                     values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                     on conflict (session_id, request_id) do update set
                        model = coalesce(excluded.model, turns.model),
                        effort = coalesce(excluded.effort, turns.effort),
                        input_tokens = excluded.input_tokens, output_tokens = excluded.output_tokens,
                        thinking_tokens = excluded.thinking_tokens, cache_read_tokens = excluded.cache_read_tokens,
                        cache_write_1h_tokens = excluded.cache_write_1h_tokens,
                        cache_write_5m_tokens = excluded.cache_write_5m_tokens,
                        context_tokens = excluded.context_tokens",
                    (session_id, request_id, ts_ms.unwrap_or(now), effective_model, effort,
                     high_water.input, high_water.output, high_water.thinking, high_water.cache_read,
                     high_water.cache_write_1h, high_water.cache_write_5m, context_tokens, tokenizer,
                     cost_model.map(CostModel::id)),
                )?;
                let turn_ts = ts_ms.unwrap_or(now);
                let cache_exp = cost_model.and_then(|cm| cm.cache_expiry_for(turn_ts));
                tx.execute(
                    "update sessions set context_tokens = ?, tokens_since_compact = tokens_since_compact + ?,
                        model = coalesce(?, model), effort = coalesce(?, effort),
                        last_request_started_at = max(coalesce(last_request_started_at, 0), ?),
                        cache_expires_at = case
                            when ? is not null then max(coalesce(cache_expires_at, 0), ?)
                            else cache_expires_at
                        end
                      where id = ?",
                    (
                        context_tokens,
                        delta.tokens_since_compact(),
                        model,
                        effort,
                        turn_ts,
                        cache_exp,
                        cache_exp,
                        session_id,
                    ),
                )?;
                session_model = model.as_deref().or(session_model);
                result.context_tokens = Some(context_tokens);
                result.turns_credited += 1;

                if let Some((id, started_at, _, _)) = &run {
                    // A resumed transcript can include turns from before the active run.
                    if ts_ms.unwrap_or(now) < *started_at {
                        continue;
                    }
                    let price = cost_model.zip(effective_model)
                        .and_then(|(cm, model)| list_price(cm, model, &delta));
                    tx.execute(
                        "update runs set list_usd = case
                              when list_usd is not null then list_usd + ?1
                              when input_tokens = 0 and output_tokens = 0
                               and cache_read_tokens = 0 and cache_write_tokens = 0 then ?1
                            end,
                            input_tokens = input_tokens + ?, output_tokens = output_tokens + ?,
                            cache_read_tokens = cache_read_tokens + ?, cache_write_tokens = cache_write_tokens + ?,
                            model = coalesce(?, model), cost_model_id = coalesce(cost_model_id, ?)
                          where id = ?",
                        (price, delta.input, delta.output, delta.cache_read, delta.cache_writes(),
                         model, cost_model.map(CostModel::id), id),
                    )?;
                    run_model = effective_model;
                    changed_run = Some(id.clone());
                }
            }
            Ok(true)
        });
        match write {
            Ok(true) => {}
            Ok(false) => return PollSessionResult::default(),
            Err(error) => {
                tracing::warn!(%session_id, %error, "could not record transcript usage");
                return PollSessionResult::default();
            }
        }
    }

    cursor.path = path;
    cursor.offset = offset + read as u64;
    cursor.partial_line = partial_line.to_vec();
    cursor.credited.extend(credited);
    if let Some(run_id) = changed_run {
        broadcast_run(state, &run_id);
    }
    if result.turns_credited > 0 || result.compact_boundaries > 0 {
        broadcast_session(state, session_id, &info.policy.cost_model_id);
    }
    result
}

/// Poll every live session and return the number of transcript events processed.
pub fn poll_all_live(state: &RpcState, tailer: &TranscriptTailer, now: i64) -> usize {
    let sessions = state.db.read(|conn| {
        let mut query = conn.prepare(
            "select id from sessions where state in ('live', 'idle')
                and closed_at is null and transcript_path is not null",
        )?;
        let ids = query.query_map([], |row| row.get::<_, String>(0))?;
        Ok(ids.collect::<Result<Vec<_>, _>>()?)
    });
    sessions
        .unwrap_or_default()
        .iter()
        .map(|id| poll_session(state, tailer, id, now).events_processed)
        .sum()
}

fn list_price(cm: &CostModel, model: &str, totals: &UsageTotals) -> Option<f64> {
    if totals.cache_read > 0 && !cm.can_price_cache() {
        return None;
    }
    let usage = RunUsage {
        input_tokens: totals.input as u64,
        output_tokens: totals.output as u64,
        cache_read_tokens: totals.cache_read as u64,
        cache_write_tokens: 0,
    };
    let mut price = *cm.list_price_usd(model, usage).value()?;
    for (seconds, tokens) in [(3600, totals.cache_write_1h), (300, totals.cache_write_5m)] {
        if tokens == 0 {
            continue;
        }
        let tier = cm
            .cache()
            .ttls
            .iter()
            .find(|tier| tier.seconds == seconds)?;
        tier.write_multiplier.filter(|_| cm.can_price_cache())?;

        // The cost API prices writes at the model's default TTL. Select the measured tier
        // from the loaded catalog for this component and let the same API price it.
        let write_usage = RunUsage {
            cache_write_tokens: tokens as u64,
            ..RunUsage::default()
        };
        if cm.default_ttl() == Some(tier) {
            price += cm.list_price_usd(model, write_usage).value()?;
        } else {
            let mut cache = cm.cache().clone();
            cache.default_ttl = Some(tier.id.clone());
            let tier_model = CostModel::new(
                CostModelFile {
                    id: cm.id().to_owned(),
                    provider: cm.provider().to_owned(),
                    channel: cm.channel().map(str::to_owned),
                    schema_version: 1,
                    effective_from: cm.effective_from().to_owned(),
                    cache,
                    compaction: cm.compaction().clone(),
                    models: vec![cm.model_spec(model)?],
                    dynamic_models: None,
                    discovered_models: None,
                    quota: None,
                    plans: None,
                },
                cm.source(),
                None,
            );
            price += tier_model.list_price_usd(model, write_usage).value()?;
        }
    }
    Some(price)
}

/// Refresh `sessions.context_tokens` from an adapter's on-disk session log (when that adapter
/// provides single-request context readings outside its stream `final` usage).
pub fn refresh_session_context_from_adapter(state: &RpcState, session_id: &str) -> Option<i64> {
    let session = state.db.get_session(session_id).ok().flatten()?;
    let adapter = state.adapters.get(&session.adapter_id).ok()?;
    let info = adapter.info();
    if info.capabilities.metering.value != Metering::Stream {
        return None;
    }
    let vendor_sid = session
        .vendor_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let worker = state.db.get_worker(&session.worker_id).ok().flatten()?;
    let root = worker.isolation_root.trim();
    if root.is_empty() {
        return None;
    }
    let reading = adapter.read_session_context_tokens(std::path::Path::new(root), vendor_sid)?;
    if reading.context_tokens == 0 {
        return None;
    }
    let ctx = reading.context_tokens.min(i64::MAX as u64) as i64;
    if session.context_tokens != Some(ctx) {
        let _ = state.db.write(|tx| {
            tx.execute(
                "update sessions set context_tokens = ? where id = ?",
                (ctx, session_id),
            )?;
            Ok(())
        });
        broadcast_session(state, session_id, &info.policy.cost_model_id);
    }
    Some(ctx)
}

fn broadcast_run(state: &RpcState, run_id: &str) {
    if let Ok(Some(run)) = state.db.get_run(run_id) {
        state.broadcast(&json!({"type": "run.changed", "run": {
            "id": run.id, "taskId": run.task_id, "sessionId": run.session_id,
            "workerId": run.worker_id, "startedAt": run.started_at, "endedAt": run.ended_at,
            "kind": run.kind, "outcome": run.outcome, "adapterId": run.adapter_id,
            "model": run.model, "costModelId": run.cost_model_id, "quotaUnverified": run.quota_unverified,
            "inputTokens": run.input_tokens, "outputTokens": run.output_tokens,
            "cacheReadTokens": run.cache_read_tokens, "cacheWriteTokens": run.cache_write_tokens,
            "listUsd": run.list_usd, "startedWarm": run.started_warm, "note": run.note, "prompt": run.prompt,
        }}));
    }
}

fn broadcast_session(state: &RpcState, session_id: &str, cost_model_id: &str) {
    if let Ok(Some(s)) = state.db.get_session(session_id) {
        let context_window = state
            .cost_models
            .get(cost_model_id)
            .zip(s.model.as_deref())
            .and_then(|(cm, model)| cm.model_spec(model))
            .and_then(|spec| spec.context_window);
        state.broadcast(&json!({"type": "session.changed", "session": {
            "id": s.id, "workerId": s.worker_id, "adapterId": s.adapter_id, "transport": s.transport,
            "projectId": s.project_id, "cwd": s.cwd, "model": s.model, "effort": s.effort,
            "state": s.state, "pid": s.pid, "purpose": s.purpose, "transcriptPath": s.transcript_path,
            "vendorSessionId": s.vendor_session_id, "currentBranch": s.current_branch,
            "contextTokens": s.context_tokens, "contextWindow": context_window,
            "lastRequestStartedAt": s.last_request_started_at, "cacheExpiresAt": s.cache_expires_at,
            "tokensSinceCompact": s.tokens_since_compact, "clockMove": s.clock_move,
            "clockMoveAt": s.clock_move_at, "clockMoveAttempts": s.clock_move_attempts,
            "clockMoveContext": s.clock_move_context, "startedAt": s.started_at, "closedAt": s.closed_at,
        }}));
    }
}
