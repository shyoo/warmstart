//! Controller judgment loop, closed-set JSON validators, title summary sweep, PR summary helper,
//! and warm interactive controller chat (`chat.send`).
//!
//! Restores the full parity of the deleted TypeScript `src/daemon/{controller,judgment,chat}.ts`
//! modules inside the Rust daemon:
//!
//! - **Never in the critical path.** The scheduler enqueues consults and carries on; a separate
//!   30-second background loop drains one consult at a time, soonest deadline first, with an
//!   hourly cap of 20 and deterministic fallbacks that fire on expiry or refusal.
//! - **Zero tools for unattended judgment.** Consult sessions spawn without `agent_url` and with
//!   the adapter's `read_only_permission_mode` capability. Replies are extracted as JSON and
//!   validated against closed sets before mutating any task.
//! - **One eligibility gate.** Every controller check calls
//!   `warmstart_scheduler::eligibility::check_eligibility(&account, EligibilityPurpose::Judgment)`.
//! - **Per-worker dedicated model.** Title summaries prefer `summarising_model`/`effort` (falling
//!   back to `judgment_model`/`effort`); all other consults and chat prefer `judgment_model`/`effort`
//!   (falling back to `summarising_model`/`effort`). Effort is passed only when the adapter
//!   declares `selectable_effort` and a model is set.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;
use warmstart_adapters::capabilities::{OutputFraming as AdapterOutputFraming, StreamPrompts};
use warmstart_adapters::{DecodeOptions, PlanContext, SpawnRequest, Transport};
use warmstart_cost::quota::{is_refusal, stamp_quota_freshness};
use warmstart_db::{NewSession, Task, Worker};
use warmstart_protocol::TaskStatus;
use warmstart_runner::{OutputFraming, RunnerEvent, StreamSpawnSpec};
use warmstart_scheduler::eligibility::{check_eligibility, EligibilityPurpose};
use warmstart_workflow::lifecycle::{
    append_task_message, create_task, set_status, StatusExtra, TaskCreateInput,
};

use crate::performance::now_ms;
use crate::rpc::tasks::task_to_json;
use crate::rpc::RpcState;
use crate::runtime::prompt_dispatch::permission_mode_for;
use crate::scheduler_loop::build_dispatch_eligibility;

// --------------------------------------------------------------------------- constants

pub const CONTROLLER_LOOP_MS: u64 = 30_000;
pub const HOURLY_CAP: i64 = 20;
pub const HOUR_MS: i64 = 60 * 60 * 1000;
pub const ANSWER_TIMEOUT_MS: i64 = 4 * 60 * 1000;
pub const MIN_ANSWER_MS: i64 = 20 * 1000;
pub const CONTROLLER_HIGH_WATER: f64 = 80.0;
pub const PROMPT_DELAY_MS: u64 = 2_500;
pub const CHAT_REPLY_TIMEOUT_MS: u64 = 5 * 60 * 1000;
pub const MAX_DECOMPOSE_CHILDREN: usize = 8;
pub const MAX_TITLE_SUMMARY: usize = 80;
pub const TITLE_SUMMARY_THRESHOLD: usize = 120;
const TITLE_SWEEP_BATCH_LIMIT: usize = 3;

static DRAINING: AtomicBool = AtomicBool::new(false);

pub fn can_judge(role: &str) -> bool {
    role == "controller" || role == "both"
}

pub fn consult_ttl_ms(kind: &str) -> i64 {
    match kind {
        "smart_route" => 45 * 1000,
        "route" => 90 * 1000,
        "title" => 30 * 60 * 1000,
        // decompose, triage, gate
        _ => 10 * 60 * 1000,
    }
}

pub fn consult_ttl_ms_for(state: &RpcState, kind: &str) -> i64 {
    if kind == "smart_route" {
        let policy = crate::rpc::system::load_smart_route_policy(&state.db);
        return policy.timeout_seconds.saturating_mul(1000);
    }
    consult_ttl_ms(kind)
}

pub fn consult_cooldown_ms(kind: &str) -> i64 {
    match kind {
        "smart_route" => 30 * 1000,
        "route" => 5 * 60 * 1000,
        "title" => 24 * 60 * 60 * 1000,
        // decompose, triage, gate
        _ => 30 * 60 * 1000,
    }
}

pub fn consult_deadline(kind: &str, created_at: i64) -> i64 {
    created_at.saturating_add(consult_ttl_ms(kind))
}

pub fn consult_deadline_for(state: &RpcState, kind: &str, created_at: i64) -> i64 {
    created_at.saturating_add(consult_ttl_ms_for(state, kind))
}

pub fn answer_timeout_for(kind: &str, created_at: i64, now: i64) -> i64 {
    let remaining = consult_deadline(kind, created_at).saturating_sub(now);
    remaining.clamp(0, ANSWER_TIMEOUT_MS)
}

pub fn answer_timeout_for_state(state: &RpcState, kind: &str, created_at: i64, now: i64) -> i64 {
    let remaining = consult_deadline_for(state, kind, created_at).saturating_sub(now);
    remaining.clamp(0, ANSWER_TIMEOUT_MS)
}

// --------------------------------------------------------------------------- data types

#[derive(Debug, Clone)]
pub struct ConsultRecord {
    pub id: String,
    pub kind: String,
    pub subject_id: Option<String>,
    pub status: String,
    pub question: String,
    pub detail: Option<String>,
    pub worker_id: Option<String>,
    pub session_id: Option<String>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct ControllerChoice {
    pub worker: Option<Worker>,
    pub reason: String,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DrainResult {
    pub answered: usize,
    pub pending: i64,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecomposedChild {
    pub title: String,
    pub acceptance: String,
    pub depends_on: Vec<usize>,
    pub est_tokens: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriageDecision {
    Retry { why: String },
    Rewrite { prompt: String, why: String },
    Escalate { model: String, why: String },
    Human { why: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateVerdict {
    Accept { why: String },
    Rescope { title: String, why: String },
    Reject { why: String },
    Human { why: String },
}

#[derive(Debug, Clone)]
pub struct RouteCandidateSpec {
    pub worker_id: String,
    pub model: Option<String>,
    pub score: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartRouteAnswer {
    pub tier: String,
    pub feature_tags: Vec<String>,
    pub delegation_tiers: Vec<String>,
    pub why: String,
}

#[derive(Debug, Clone)]
pub struct SmartRouteTierSummary {
    pub tag: String,
    pub slug: String,
    pub heading: String,
    pub rule: String,
    pub entries: Vec<String>,
    pub available_count: usize,
    pub blocked_count: usize,
    pub bucket_lines: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SmartRouteContext {
    pub allowed_tiers: Vec<String>,
    pub allowed_features: Vec<String>,
    pub tier_summaries: Vec<SmartRouteTierSummary>,
}

// --------------------------------------------------------------------------- model resolution

/// Resolve the `(model, effort)` pair a worker should use for a consult kind (or chat when `kind`
/// is `None`).
///
/// Title summaries prefer `summarising_model` (falling back to `judgment_model`); all other
/// consults and chat prefer `judgment_model` (falling back to `summarising_model`).
/// Effort is returned only when a model is selected and the adapter declares `selectable_effort`.
pub fn resolve_controller_model(
    state: &RpcState,
    worker: &Worker,
    kind: Option<&str>,
) -> (Option<String>, Option<String>) {
    let selectable_effort = state
        .adapters
        .get(&worker.adapter_id)
        .ok()
        .is_some_and(|ad| ad.info().capabilities.selectable_effort.value);

    let (model, raw_effort) = if kind == Some("title") {
        if let Some(m) = worker
            .summarising_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            (Some(m.to_string()), worker.summarising_effort.as_deref())
        } else if let Some(m) = worker
            .judgment_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            (Some(m.to_string()), worker.judgment_effort.as_deref())
        } else {
            (None, None)
        }
    } else if let Some(m) = worker
        .judgment_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        (Some(m.to_string()), worker.judgment_effort.as_deref())
    } else if let Some(m) = worker
        .summarising_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        (Some(m.to_string()), worker.summarising_effort.as_deref())
    } else {
        (None, None)
    };

    let effort = if model.is_some() && selectable_effort {
        raw_effort
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    } else {
        None
    };

    (model, effort)
}

// --------------------------------------------------------------------------- eligibility & choice

fn controller_window_percent(state: &RpcState, worker_id: &str, now: i64) -> Option<f64> {
    let snap = state.db.latest_quota_snapshot(worker_id).ok().flatten()?;
    let stamped = stamp_quota_freshness(snap, false, now);
    if stamped.stale {
        return None;
    }
    stamped
        .snapshot
        .windows
        .iter()
        .find(|w| w.id == "session" || w.id == "5h")
        .map(|w| w.percent)
}

fn controller_headroom(state: &RpcState, worker_id: &str, now: i64) -> f64 {
    let Some(snap) = state.db.latest_quota_snapshot(worker_id).ok().flatten() else {
        return 0.5;
    };
    let stamped = stamp_quota_freshness(snap, false, now);
    if stamped.stale {
        return 0.5;
    }
    stamped
        .snapshot
        .windows
        .iter()
        .find(|w| w.id == "session" || w.id == "5h")
        .map(|w| (1.0_f64 - w.percent / 100.0_f64).clamp(0.0_f64, 1.0_f64))
        .unwrap_or(1.0)
}

fn fresh_rate_limit_refusal(state: &RpcState, worker_id: &str, now: i64) -> Option<String> {
    let row: Option<(String, Option<i64>, i64)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select status, resets_at, sampled_at from rate_limit_samples
                  where worker_id = ?
                  order by sampled_at desc
                  limit 1",
            )?;
            let mut rows = stmt.query((worker_id,))?;
            if let Some(r) = rows.next()? {
                Ok(Some((r.get(0)?, r.get(1)?, r.get(2)?)))
            } else {
                Ok(None)
            }
        })
        .ok()
        .flatten();
    let (status, resets_at, ts) = row?;
    if !is_refusal(&status) {
        return None;
    }
    if let Some(resets) = resets_at {
        if resets <= now {
            return None;
        }
    } else if now.saturating_sub(ts) > 15 * 60 * 1000 {
        return None;
    }
    Some(status)
}

fn worker_has_active_consult(state: &RpcState, worker_id: &str) -> bool {
    let live_ids: HashSet<String> = state
        .sessions
        .sessions_for_worker(worker_id)
        .into_iter()
        .map(|s| s.session_id)
        .collect();
    if live_ids.is_empty() {
        return false;
    }
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from sessions
                  where worker_id = ? and purpose = 'consult' and closed_at is null",
            )?;
            let mut rows = stmt.query((worker_id,))?;
            while let Some(r) = rows.next()? {
                let sid: String = r.get(0)?;
                if live_ids.contains(&sid) {
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .unwrap_or(false)
}

/// Explain why `worker` cannot answer the next judgment turn, or `None` if it is eligible.
pub fn controller_unavailability(state: &RpcState, worker: &Worker, now: i64) -> Option<String> {
    if !can_judge(&worker.role) {
        return Some(if worker.role == "none" {
            format!("{} is held out of both work and judgment", worker.label)
        } else {
            format!("{} does work only", worker.label)
        });
    }

    let account = build_dispatch_eligibility(worker, &state.adapters);
    if let Some(refusal) = check_eligibility(&account, EligibilityPurpose::Judgment) {
        let why = refusal.why.trim();
        return Some(if why.is_empty() {
            format!("{} unavailable for judgment", worker.label)
        } else {
            why.to_string()
        });
    }

    let supports_stream = state
        .adapters
        .get(&worker.adapter_id)
        .ok()
        .is_some_and(|ad| {
            ad.info()
                .capabilities
                .transports
                .value
                .contains(&Transport::Stream)
        });
    if !supports_stream {
        return Some(format!("{} cannot run a non-interactive session", worker.label));
    }

    if worker_has_active_consult(state, &worker.id) {
        return Some(format!("{} is already answering one", worker.label));
    }

    if let Some(status) = fresh_rate_limit_refusal(state, &worker.id, now) {
        return Some(format!("{} is rate-limited ({status})", worker.label));
    }

    if let Some(pct) = controller_window_percent(state, &worker.id, now) {
        if pct >= CONTROLLER_HIGH_WATER {
            return Some(format!(
                "{} is at {}% of its 5h window",
                worker.label,
                pct.round() as i64
            ));
        }
    }

    None
}

fn list_active_workers(state: &RpcState) -> Vec<Worker> {
    let ids: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from workers where retired_at is null order by sort_order asc, created_at asc",
            )?;
            let mut out = Vec::new();
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .unwrap_or_default();

    ids.into_iter()
        .filter_map(|id| state.db.get_worker(&id).ok().flatten())
        .collect()
}

/// Choose the highest-scoring eligible controller account for `kind` (or chat when `None`).
pub fn choose_controller(state: &RpcState, kind: Option<&str>, now: i64) -> ControllerChoice {
    let mut reasons = Vec::new();
    let mut candidates: Vec<(f64, Worker, Option<String>, Option<String>)> = Vec::new();

    for worker in list_active_workers(state) {
        if !can_judge(&worker.role) {
            continue;
        }
        let (model, effort) = resolve_controller_model(state, &worker, kind);
        if kind == Some("title") && model.is_none() {
            reasons.push(format!("{} has no title-summary model", worker.label));
            continue;
        }
        if let Some(blocked) = controller_unavailability(state, &worker, now) {
            reasons.push(blocked);
            continue;
        }
        let headroom = controller_headroom(state, &worker.id, now);
        let dedicated_bonus = if worker.role == "controller" { 1.0 } else { 0.0 };
        candidates.push((dedicated_bonus + headroom, worker, model, effort));
    }

    if candidates.is_empty() {
        let reason = if reasons.is_empty() {
            "no worker is designated a controller".to_string()
        } else {
            reasons.into_iter().take(2).collect::<Vec<_>>().join("; ")
        };
        return ControllerChoice {
            worker: None,
            reason,
            model: None,
            effort: None,
        };
    }

    candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
    let (_, worker, model, effort) = candidates.remove(0);
    ControllerChoice {
        worker: Some(worker),
        reason: String::new(),
        model,
        effort,
    }
}

// --------------------------------------------------------------------------- JSON extraction

/// Extract the last valid JSON object from a model reply (preferring fenced ```json blocks).
pub fn extract_json(text: &str) -> Option<Value> {
    let fenced_candidates = extract_fenced_blocks(text);
    for candidate in fenced_candidates.into_iter().rev() {
        if let Some(obj) = parse_json_object(&candidate) {
            return Some(obj);
        }
    }

    let mut depth: i32 = 0;
    let mut start: Option<usize> = None;
    let mut in_string = false;
    let mut escaped = false;
    let mut best: Option<&str> = None;

    for (idx, ch) in text.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => {
                if depth == 0 {
                    start = Some(idx);
                }
                depth += 1;
            }
            '}' => {
                depth -= 1;
                if depth == 0 {
                    if let Some(s) = start {
                        best = Some(&text[s..=idx]);
                    }
                    start = None;
                } else if depth < 0 {
                    depth = 0;
                    start = None;
                }
            }
            _ => {}
        }
    }

    best.and_then(parse_json_object)
}

fn extract_fenced_blocks(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(open_pos) = rest.find("```") {
        let after_open = &rest[open_pos + 3..];
        let Some(nl_pos) = after_open.find('\n') else {
            break;
        };
        let lang = after_open[..nl_pos].trim().to_ascii_lowercase();
        let body_start = &after_open[nl_pos + 1..];
        let Some(close_pos) = body_start.find("```") else {
            break;
        };
        if lang.is_empty() || lang == "json" {
            let candidate = body_start[..close_pos].trim();
            if !candidate.is_empty() {
                out.push(candidate.to_string());
            }
        }
        rest = &body_start[close_pos + 3..];
    }
    out
}

fn parse_json_object(raw: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(raw).ok()?;
    v.is_object().then_some(v)
}

// --------------------------------------------------------------------------- closed-set validators

pub fn validate_decomposition(
    answer: &Value,
    max_children: usize,
) -> Result<Vec<DecomposedChild>, String> {
    let raw = answer
        .get("children")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| "no children in the answer".to_string())?;
    if raw.len() > max_children {
        return Err(format!(
            "{} children exceeds the cap of {max_children}",
            raw.len()
        ));
    }

    let mut children = Vec::with_capacity(raw.len());
    for (i, entry) in raw.iter().enumerate() {
        let obj = entry
            .as_object()
            .ok_or_else(|| format!("child {i} is not an object"))?;
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("child {i} has no title"))?;
        let acceptance = obj
            .get("acceptance")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();

        let mut depends_on = Vec::new();
        if let Some(deps_val) = obj.get("dependsOn") {
            let deps = deps_val
                .as_array()
                .ok_or_else(|| format!("child {i} has a non-list dependsOn"))?;
            for dep in deps {
                let idx = dep
                    .as_u64()
                    .filter(|n| dep.is_u64() && (*n as usize) < i)
                    .ok_or_else(|| {
                        format!("child {i} depends on {dep}, which is not an earlier child")
                    })? as usize;
                depends_on.push(idx);
            }
        }

        let est_tokens = obj
            .get("estTokens")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n > 0.0)
            .map(|n| n.round() as i64);

        children.push(DecomposedChild {
            title: title.to_string(),
            acceptance,
            depends_on,
            est_tokens,
        });
    }
    Ok(children)
}

pub fn validate_title_summary(answer: &Value) -> Option<String> {
    let raw = answer
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if raw.contains('\n') || raw.contains('\r') {
        return None;
    }
    if raw.chars().count() > MAX_TITLE_SUMMARY {
        return None;
    }
    Some(raw.to_string())
}

pub fn validate_triage(
    answer: &Value,
    known_models: &[String],
) -> Result<TriageDecision, String> {
    let action = answer
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let why = answer
        .get("why")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    match action {
        "retry" => Ok(TriageDecision::Retry { why }),
        "human" => Ok(TriageDecision::Human { why }),
        "rewrite" => {
            let prompt = answer
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "rewrite chosen with no replacement prompt".to_string())?;
            Ok(TriageDecision::Rewrite {
                prompt: prompt.to_string(),
                why,
            })
        }
        "escalate" => {
            let model = answer
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "escalate chosen with no model".to_string())?;
            if !known_models.iter().any(|m| m == model) {
                return Err(format!("'{model}' is not a model this cost model can price"));
            }
            Ok(TriageDecision::Escalate {
                model: model.to_string(),
                why,
            })
        }
        other => Err(format!(
            "'{other}' is not one of retry, rewrite, escalate, human"
        )),
    }
}

pub fn validate_gate(answer: &Value) -> Result<GateVerdict, String> {
    let verdict = answer
        .get("verdict")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let why = answer
        .get("why")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    match verdict {
        "accept" => Ok(GateVerdict::Accept { why }),
        "reject" => Ok(GateVerdict::Reject { why }),
        "human" => Ok(GateVerdict::Human { why }),
        "rescope" => {
            let title = answer
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "rescope chosen with no replacement title".to_string())?;
            Ok(GateVerdict::Rescope {
                title: title.to_string(),
                why,
            })
        }
        other => Err(format!(
            "'{other}' is not one of accept, rescope, reject, human"
        )),
    }
}

pub fn validate_route(
    answer: &Value,
    candidates: &[RouteCandidateSpec],
) -> Result<(String, Option<String>, String), String> {
    let worker_id = answer
        .get("workerId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "no workerId in the answer".to_string())?;
    let mut matching: Vec<&RouteCandidateSpec> = candidates
        .iter()
        .filter(|c| c.worker_id == worker_id)
        .collect();
    if matching.is_empty() {
        let short: String = worker_id.chars().take(12).collect();
        return Err(format!("'{short}' was not one of the candidates"));
    }
    let why = answer
        .get("why")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if let Some(model) = answer
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !matching.iter().any(|c| c.model.as_deref() == Some(model)) {
            let short: String = worker_id.chars().take(12).collect();
            return Err(format!(
                "'{short}' with model '{model}' was not one of the candidate pairs"
            ));
        }
        return Ok((worker_id.to_string(), Some(model.to_string()), why));
    }
    matching.sort_by(|a, b| b.score.total_cmp(&a.score));
    Ok((worker_id.to_string(), matching[0].model.clone(), why))
}

/// Closed-set validator for Smart Route judgment replies.
pub fn validate_smart_route(
    answer: &Value,
    allowed_tiers: &[String],
    allowed_features: &[String],
) -> Result<SmartRouteAnswer, String> {
    use warmstart_core::modeltags::{tag_display, tag_key};

    let raw_tier = answer
        .get("tier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "no tier in the answer".to_string())?;
    let tier_key = tag_key(raw_tier);
    let tier = allowed_tiers
        .iter()
        .find(|t| tag_key(t) == tier_key)
        .cloned()
        .ok_or_else(|| format!("tier '{raw_tier}' is not one of the configured Auto tiers"))?;

    let mut feature_tags: Vec<String> = Vec::new();
    if let Some(raw_features) = answer.get("featureTags") {
        if !raw_features.is_null() {
            let arr = raw_features
                .as_array()
                .ok_or_else(|| "featureTags must be an array of strings".to_string())?;
            for item in arr {
                let name = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "featureTags entries must be non-empty strings".to_string())?;
                let key = tag_key(name);
                let canonical = allowed_features
                    .iter()
                    .find(|f| tag_key(f) == key)
                    .cloned()
                    .ok_or_else(|| format!("feature tag '{name}' is not available in the fleet"))?;
                if !feature_tags.iter().any(|f| tag_key(f) == key) {
                    feature_tags.push(canonical);
                }
            }
        }
    }

    let mut delegation_tiers: Vec<String> = Vec::new();
    if let Some(raw_del) = answer.get("delegationTiers") {
        if !raw_del.is_null() {
            let arr = raw_del
                .as_array()
                .ok_or_else(|| "delegationTiers must be an array of strings".to_string())?;
            for item in arr {
                let name = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "delegationTiers entries must be non-empty strings".to_string())?;
                let key = tag_key(name);
                let canonical = allowed_tiers
                    .iter()
                    .find(|t| tag_key(t) == key)
                    .cloned()
                    .ok_or_else(|| {
                        format!(
                            "delegation tier '{name}' ({}) is not one of the configured Auto tiers",
                            tag_display(name)
                        )
                    })?;
                if !delegation_tiers.iter().any(|t| tag_key(t) == key) {
                    delegation_tiers.push(canonical);
                }
            }
        }
    }

    let why = answer
        .get("why")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .chars()
        .take(300)
        .collect();

    Ok(SmartRouteAnswer {
        tier,
        feature_tags,
        delegation_tiers,
        why,
    })
}

fn task_allows_spawn_tasks(task: &Task) -> bool {
    serde_json::from_str::<Value>(&task.mandate_json)
        .ok()
        .and_then(|v| v.get("allowed").and_then(Value::as_array).cloned())
        .is_some_and(|arr| arr.iter().any(|item| item.as_str() == Some("spawn_tasks")))
}

fn count_task_attachments(state: &RpcState, task_id: &str) -> usize {
    state
        .db
        .read(|conn| {
            let n: i64 = conn.query_row(
                "select count(*) from attachments where task_id = ?",
                (task_id,),
                |r| r.get(0),
            )?;
            Ok(n.max(0) as usize)
        })
        .unwrap_or(0)
}

fn count_task_dependents(state: &RpcState, task_id: &str) -> usize {
    state
        .db
        .read(|conn| {
            let n: i64 = conn.query_row(
                "select count(*) from task_deps where depends_on = ?",
                (task_id,),
                |r| r.get(0),
            )?;
            Ok(n.max(0) as usize)
        })
        .unwrap_or(0)
}

fn format_reset_in(ms: i64) -> String {
    if ms <= 0 {
        return "now".to_string();
    }
    let total_mins = ((ms as f64) / 60_000.0).round().max(1.0) as i64;
    let hours = total_mins / 60;
    let mins = total_mins % 60;
    if hours >= 24 {
        let days = hours / 24;
        let rem_h = hours % 24;
        if rem_h > 0 {
            format!("{days}d{rem_h}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        if mins > 0 {
            format!("{hours}h{mins}m")
        } else {
            format!("{hours}h")
        }
    } else {
        format!("{mins}m")
    }
}

/// Build the live per-tier bucket snapshot and allowed tag sets for Smart Route.
pub fn collect_smart_route_context(
    state: &RpcState,
    policy: &warmstart_core::smartroute::SmartRoutePolicy,
    now: i64,
) -> SmartRouteContext {
    use warmstart_core::modelroutes::{
        read_auto_model_tiers, read_routes, routes_from_auto_model_tiers, tiers_from_workers,
        WorkerRouteIdentity, WorkerRouteView,
    };
    use warmstart_core::modeltags::{
        as_tier_tag, clean_tags, is_tier_tag, matches_model_tags, tag_key, tier_heading,
        tier_slug, BUILTIN_TAGS,
    };
    use warmstart_core::quotapace::{pool_pace_for, QuotaPacingMode};
    use warmstart_cost::quota::{pool_verdict, windows_for_pool};

    let workers = list_active_workers(state);
    let stored_tiers = state
        .db
        .get_setting::<Value>("autoModelTiers")
        .ok()
        .flatten()
        .filter(|(v, _)| v.is_array())
        .map(|(v, _)| read_auto_model_tiers(&v));

    let route_views: Vec<Option<WorkerRouteView>> = workers
        .iter()
        .map(|w| {
            let routes = w
                .model_routes_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .map(|v| read_routes(&v));
            let identity = w
                .identity_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .and_then(|v| serde_json::from_value::<WorkerRouteIdentity>(v).ok());
            Some(WorkerRouteView {
                label: Some(w.label.clone()),
                model_routes: routes,
                default_model: w.default_model.clone(),
                default_effort: w.default_effort.clone(),
                default_models: w
                    .default_models_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .and_then(|v| serde_json::from_value(v).ok()),
                identity,
                orchestrator_presets: None,
            })
        })
        .collect();

    let has_explicit_tiers = stored_tiers.as_ref().is_some_and(|ts| !ts.is_empty());
    let mut auto_tiers = match stored_tiers {
        Some(ts) if !ts.is_empty() => ts,
        _ => tiers_from_workers(&route_views, &[]),
    };
    if auto_tiers.is_empty() {
        for b in BUILTIN_TAGS {
            auto_tiers.push(warmstart_core::modelroutes::AutoModelTier {
                tag: b.to_string(),
                entries: Vec::new(),
            });
        }
    }

    let allowed_tiers: Vec<String> = auto_tiers.iter().map(|t| as_tier_tag(&t.tag)).collect();

    let mut feature_tags_raw = Vec::new();
    for rv in route_views.iter().flatten() {
        for r in rv.model_routes.as_deref().unwrap_or(&[]) {
            if !r.auto {
                continue;
            }
            for t in &r.tags {
                if !is_tier_tag(t) {
                    feature_tags_raw.push(t.clone());
                }
            }
        }
    }
    let allowed_features = clean_tags(&feature_tags_raw);

    let mut tier_summaries = Vec::with_capacity(auto_tiers.len());
    for tier in &auto_tiers {
        let tag = as_tier_tag(&tier.tag);
        let slug = tier_slug(&tag);
        let heading = tier_heading(&tag);
        let rule = policy
            .tier_rules
            .iter()
            .find(|(k, _)| tag_key(k) == tag_key(&tag))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();

        let entries: Vec<String> = tier
            .entries
            .iter()
            .map(|e| match e.effort.as_deref().filter(|s| !s.is_empty()) {
                Some(eff) => format!("{} ({eff})", e.model),
                None => e.model.clone(),
            })
            .collect();

        let mut available_count = 0usize;
        let mut blocked_count = 0usize;
        let mut bucket_lines = Vec::new();

        for w in &workers {
            let account = build_dispatch_eligibility(w, &state.adapters);
            if check_eligibility(&account, EligibilityPurpose::Work).is_some() {
                continue;
            }
            let info = state.adapters.get(&w.adapter_id).ok().map(|a| a.info());
            let cm = info
                .as_ref()
                .and_then(|i| state.cost_models.get(&i.policy.cost_model_id));
            let custom_orchestrator = info
                .as_ref()
                .is_some_and(|i| i.capabilities.custom_orchestrator.value);
            let identity_val = w
                .identity_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .unwrap_or(Value::Null);
            let available_models: Option<Vec<String>> = identity_val
                .get("availableModels")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .filter(|v: &Vec<String>| !v.is_empty());
            let offered_for_worker = |id: &str| {
                available_models
                    .as_ref()
                    .is_none_or(|ids| ids.iter().any(|m| m == id))
            };
            let mut known: HashSet<String> = HashSet::new();
            if let Some(cm) = cm {
                for id in cm.offered_model_ids() {
                    if offered_for_worker(id) {
                        known.insert(id.to_string());
                    }
                }
            }
            for item in identity_val["discoveredModels"].as_array().into_iter().flatten() {
                if let Some(id) = item["id"].as_str().filter(|s| !s.is_empty()) {
                    if offered_for_worker(id) {
                        known.insert(id.to_string());
                    }
                }
            }
            if let Some(def) = w.default_model.as_deref().filter(|s| !s.is_empty()) {
                if offered_for_worker(def) {
                    known.insert(def.to_string());
                }
            }
            let mut worker_presets: Vec<warmstart_core::orchestrator::OrchestratorPreset> =
                Vec::new();
            if custom_orchestrator {
                if let Some(raw_presets) = w
                    .orchestrator_presets_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                {
                    worker_presets =
                        warmstart_core::orchestrator::read_orchestrator_presets(&raw_presets);
                    for p in &worker_presets {
                        if offered_for_worker(&p.planner_model)
                            && offered_for_worker(&p.executor_model)
                        {
                            known.insert(p.id.clone());
                        }
                    }
                }
            }
            let stored = w
                .model_routes_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .map(|v| read_routes(&v))
                .unwrap_or_default();
            let projected = if has_explicit_tiers && (cm.is_some() || !known.is_empty()) {
                routes_from_auto_model_tiers(&auto_tiers, Some(&known), Some(&stored))
            } else {
                stored
            };
            let matching_rows: Vec<_> = projected
                .iter()
                .filter(|r| r.auto && matches_model_tags(Some(&r.tags), Some(std::slice::from_ref(&tag))))
                .collect();
            if matching_rows.is_empty() {
                continue;
            }
            let snap = state
                .db
                .latest_quota_snapshot(&w.id)
                .ok()
                .flatten()
                .map(|s| stamp_quota_freshness(s, false, now));
            let pacing = QuotaPacingMode::parse_json(w.quota_pacing_json.as_deref());

            for row in matching_rows.into_iter().take(2) {
                let pool = cm.and_then(|c| {
                    crate::pricing::resolve_model_pool(c, &row.model, &worker_presets, &[])
                });
                let mut line_status = "quota unknown".to_string();
                let mut is_blocked = false;

                if let Some(ref q) = snap {
                    if !q.snapshot.windows.is_empty() {
                        let pool_wins: Vec<_> =
                            windows_for_pool(&q.snapshot.windows, pool.as_deref())
                                .into_iter()
                                .cloned()
                                .collect();
                        let verdict = pool_verdict(&pool_wins, now);
                        let pace = pool_pace_for(&verdict.active, now, pacing);
                        let pace_label = if pace.basis.contains("no measurable") {
                            String::new()
                        } else if pace.value >= 0.1 {
                            format!(" spare (+{:.0}%)", pace.value * 100.0)
                        } else if pace.value <= -0.1 {
                            format!(" hot ({:.0}%)", pace.value * 100.0)
                        } else {
                            " on pace".to_string()
                        };
                        let win_parts: Vec<String> = verdict
                            .active
                            .iter()
                            .take(2)
                            .map(|win| {
                                let lbl = if win.label.is_empty() {
                                    win.id.as_str()
                                } else {
                                    win.label.as_str()
                                };
                                format!("{lbl}:{:.0}%", win.percent)
                            })
                            .collect();
                        if let Some(blocking) = verdict.blocking {
                            is_blocked = true;
                            let reset = blocking
                                .window
                                .resets_at
                                .map(|r| format!(", resets in {}", format_reset_in(r - now)))
                                .unwrap_or_default();
                            line_status = format!(
                                "BLOCKED {:.0}%{}",
                                blocking.window.percent, reset
                            );
                        } else if !win_parts.is_empty() {
                            line_status = format!("{}{pace_label}", win_parts.join(" "));
                        }
                    }
                }
                if is_blocked {
                    blocked_count += 1;
                } else {
                    available_count += 1;
                }
                let eff_suffix = row
                    .effort
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|e| format!("·{e}"))
                    .unwrap_or_default();
                let pool_suffix = pool
                    .as_deref()
                    .map(|p| format!(" [{p}]"))
                    .unwrap_or_default();
                bucket_lines.push(format!(
                    "  - {} / {}{eff_suffix}{pool_suffix}: {line_status}",
                    w.label, row.model
                ));
            }
        }

        tier_summaries.push(SmartRouteTierSummary {
            tag,
            slug,
            heading,
            rule,
            entries,
            available_count,
            blocked_count,
            bucket_lines,
        });
    }

    SmartRouteContext {
        allowed_tiers,
        allowed_features,
        tier_summaries,
    }
}

/// Zero-token deterministic fallback used when no controller is available, the Smart Route hourly
/// cap is reached, a consult times out, or a reply fails closed-set validation.
pub fn deterministic_smart_route(
    state: &RpcState,
    task: &Task,
    policy: &warmstart_core::smartroute::SmartRoutePolicy,
    allowed_tiers: &[String],
) -> SmartRouteAnswer {
    use warmstart_core::modeltags::{as_tier_tag, tag_key, tier_slug};
    use warmstart_scheduler::complexity::{complexity_of, ComplexityInput};
    use warmstart_scheduler::scoring::ComplexityBand;

    let requires: Vec<String> = serde_json::from_str(&task.requires_json).unwrap_or_default();
    let att_count = count_task_attachments(state, &task.id);
    let fan_out = count_task_dependents(state, &task.id);
    let cx = complexity_of(&ComplexityInput {
        title: &task.title,
        kind: &task.kind,
        est_tokens: task.est_tokens,
        needs_count: requires.len(),
        attachment_count: att_count,
        fan_out,
    });

    let preferred = if task.kind == "conversation" || task.kind == "plan" {
        "Med"
    } else {
        match cx.band {
            ComplexityBand::High => "High",
            ComplexityBand::Low => "Low",
            ComplexityBand::Medium => policy.fallback_tier.as_str(),
        }
    };

    let pick_tier = |want: &str| -> Option<String> {
        let key = tag_key(want);
        allowed_tiers.iter().find(|t| tag_key(t) == key).cloned()
    };

    let tier = pick_tier(preferred)
        .or_else(|| pick_tier(&policy.fallback_tier))
        .or_else(|| allowed_tiers.first().cloned())
        .unwrap_or_else(|| as_tier_tag(preferred));

    let mut delegation_tiers: Vec<String> = Vec::new();
    let tier_k = tag_key(&tier);
    if (tier_k == "high" || tier_k == "med") && task_allows_spawn_tasks(task) {
        if let Some(ref want_del) = policy.default_delegation_tier {
            if let Some(resolved_del) = pick_tier(want_del) {
                delegation_tiers.push(resolved_del);
            }
        }
    }

    let why = if task.kind == "conversation" || task.kind == "plan" {
        format!(
            "Fallback ({}): {} tasks default to {}",
            cx.basis,
            task.kind,
            tier_slug(&tier)
        )
    } else {
        format!(
            "Fallback: {} complexity ({}) → {}",
            cx.band.as_str(),
            cx.basis,
            tier_slug(&tier)
        )
    };

    SmartRouteAnswer {
        tier,
        feature_tags: Vec::new(),
        delegation_tiers,
        why,
    }
}

/// Build `(question_for_llm, detail_for_human)` for a `smart_route` consult.
pub fn smart_route_question(
    state: &RpcState,
    task: &Task,
    policy: &warmstart_core::smartroute::SmartRoutePolicy,
    ctx: &SmartRouteContext,
) -> (String, String) {
    use warmstart_core::smartroute::SmartRouteQuotaPolicy;
    use warmstart_scheduler::complexity::{complexity_of, ComplexityInput};

    let project_name = task
        .project_id
        .as_deref()
        .and_then(|pid| state.db.get_project(pid).ok().flatten())
        .map(|p| p.name)
        .unwrap_or_else(|| "none".to_string());

    let attachments: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select file, kind, media_type from attachments where task_id = ? order by created_at asc",
            )?;
            let mut out = Vec::new();
            let mut rows = stmt.query((&task.id,))?;
            while let Some(r) = rows.next()? {
                let file: String = r.get(0)?;
                let kind: String = r.get(1)?;
                let media: String = r.get(2)?;
                out.push(format!("{file} ({kind}, {media})"));
            }
            Ok(out)
        })
        .unwrap_or_default();

    let requires: Vec<String> = serde_json::from_str(&task.requires_json).unwrap_or_default();
    let fan_out = count_task_dependents(state, &task.id);
    let cx = complexity_of(&ComplexityInput {
        title: &task.title,
        kind: &task.kind,
        est_tokens: task.est_tokens,
        needs_count: requires.len(),
        attachment_count: attachments.len(),
        fan_out,
    });

    let prompt_excerpt: String = if task.title.chars().count() > 4_000 {
        let head: String = task.title.chars().take(4_000).collect();
        format!("{head}\n…(truncated)")
    } else {
        task.title.clone()
    };

    let quota_guidance = match policy.quota_policy {
        SmartRouteQuotaPolicy::RuleGuided => {
            "Rule-guided quota policy: borderline tasks may step down toward a tier with spare quota when the preferred tier is hot or BLOCKED, but tasks that strictly require a higher capability tier (e.g. complex design or 3D modeling) must keep that tier and wait for reset."
        }
        SmartRouteQuotaPolicy::AvailabilityFirst => {
            "Availability-first quota policy: prefer stepping across or down to a capable tier with spare quota so work rarely waits on a hot or BLOCKED bucket."
        }
        SmartRouteQuotaPolicy::StrictCapability => {
            "Strict capability policy: choose the tier purely from task capability rules; ignore quota pressure (Warmstart balances buckets inside the chosen tier)."
        }
    };

    let mut lines = vec![
        "You are the Smart Route classifier for Warmstart, a multi-agent coding scheduler.".to_string(),
        "Choose the single best Auto Model tier for this task based on the operator's rules, task metadata, and live bucket status.".to_string(),
        "You do NOT pick a specific worker or model — Warmstart's zero-token scheduler handles exact bucket/model selection inside the tier you choose.".to_string(),
        String::new(),
        format!("# Task t{}", task.seq),
        format!("Kind: {} | Priority: {} | Project: {project_name}", task.kind, task.priority),
    ];
    if !attachments.is_empty() {
        lines.push(format!("Attachments: {}", attachments.join(", ")));
    }
    if !requires.is_empty() {
        lines.push(format!("Required capabilities: {}", requires.join(", ")));
    }
    lines.push(String::new());
    lines.push(prompt_excerpt);
    lines.push(String::new());

    lines.push("# Available Auto tiers & rules".to_string());
    let mut detail_lines = vec![
        format!(
            "Complexity baseline: {} ({:.2} — {})",
            cx.band.as_str(),
            cx.score,
            cx.basis
        ),
        format!("Quota policy: {}", policy.quota_policy.as_str()),
        String::new(),
        "Live tier bucket snapshot:".to_string(),
    ];
    for ts in &ctx.tier_summaries {
        let rule_text = if ts.rule.trim().is_empty() {
            "(no custom rule specified)"
        } else {
            ts.rule.trim()
        };
        let status_summary = if ts.available_count == 0 && ts.blocked_count == 0 {
            "no eligible active worker/model".to_string()
        } else if ts.available_count == 0 {
            format!("0 ready, {} BLOCKED", ts.blocked_count)
        } else {
            format!("{} ready, {} blocked", ts.available_count, ts.blocked_count)
        };
        lines.push(format!("- `{}` [{}] ({status_summary}): {rule_text}", ts.tag, ts.slug));
        detail_lines.push(format!("{} [{}] ({status_summary})", ts.heading, ts.slug));
        if !ts.entries.is_empty() {
            detail_lines.push(format!("  models: {}", ts.entries.join(", ")));
        }
        if policy.quota_policy != SmartRouteQuotaPolicy::StrictCapability {
            for bl in &ts.bucket_lines {
                lines.push(bl.clone());
                detail_lines.push(bl.clone());
            }
        } else {
            for bl in &ts.bucket_lines {
                detail_lines.push(bl.clone());
            }
        }
    }

    if !ctx.allowed_features.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "# Optional feature tags (include ONLY when clearly required)\n{}",
            ctx.allowed_features.join(", ")
        ));
    }

    lines.push(String::new());
    lines.push("# Routing policy".to_string());
    if !policy.general_rules.trim().is_empty() {
        lines.push(policy.general_rules.trim().to_string());
    }
    lines.push(quota_guidance.to_string());

    if task_allows_spawn_tasks(task) {
        if let Some(ref del_tier) = policy.default_delegation_tier {
            lines.push(format!(
                "Delegation is enabled on this task. If you pick a higher tier (`Med`/`High`), set `delegationTiers` (default `[\"{del_tier}\"]`) to guide routine dev subtasks."
            ));
        }
    }

    let allowed_tiers_str = ctx
        .allowed_tiers
        .iter()
        .map(|t| format!("\"{t}\""))
        .collect::<Vec<_>>()
        .join("|");
    lines.extend([
        String::new(),
        "# How to answer".to_string(),
        "Reply with a single JSON object and nothing else that matters:".to_string(),
        "```json".to_string(),
        format!(
            "{{\"tier\":{allowed_tiers_str},\"featureTags\":[],\"delegationTiers\":[],\"why\":\"one-line rationale\"}}"
        ),
        "```".to_string(),
        "Rules (strictly enforced — invalid replies fall back deterministically):".to_string(),
        format!("- `tier` must be EXACTLY one of: {}.", ctx.allowed_tiers.join(", ")),
        if ctx.allowed_features.is_empty() {
            "- `featureTags` must be `[]` (no extra feature tags are configured).".to_string()
        } else {
            format!(
                "- `featureTags` entries must come strictly from: {}.",
                ctx.allowed_features.join(", ")
            )
        },
        format!(
            "- `delegationTiers` entries (if non-empty) must come strictly from: {}.",
            ctx.allowed_tiers.join(", ")
        ),
        "- `why` must be a concise one-line explanation.".to_string(),
    ]);
    lines.extend(summary_ask(task));

    (lines.join("\n"), detail_lines.join("\n"))
}

// --------------------------------------------------------------------------- question builders

fn summary_ask(task: &Task) -> Vec<String> {
    if task.title.chars().count() <= TITLE_SUMMARY_THRESHOLD {
        return Vec::new();
    }
    vec![
        String::new(),
        format!(
            "Also set `summary`: one line of at most {MAX_TITLE_SUMMARY} characters naming what this task"
        ),
        "is, for a board where the full text does not fit. Name the work as it stands — this only ever".to_string(),
        "changes a label in the UI, never the instruction the agent is given, and the full text is still".to_string(),
        "shown in the task thread. An over-long or multi-line summary is dropped and the rest of your".to_string(),
        "answer stands.".to_string(),
    ]
}

pub fn title_question(task: &Task) -> String {
    [
        "Name this task in one line, for a board where the full text does not fit.".to_string(),
        String::new(),
        format!("# Task t{}", task.seq),
        task.title.clone(),
        String::new(),
        "# How to answer".to_string(),
        "Reply with a single JSON object and nothing else that matters:".to_string(),
        String::new(),
        "```json".to_string(),
        "{\"summary\":\"...\"}".to_string(),
        "```".to_string(),
        String::new(),
        format!("- At most {MAX_TITLE_SUMMARY} characters, on one line, as you would say it to a colleague."),
        "- Name the work; do not restate the instructions. \"Fix the quota reset horizon in routing\", not".to_string(),
        "  \"The user wants the assistant to look at the routing code and consider whether ...\".".to_string(),
        String::new(),
        "This changes a label and nothing else. The text above stays exactly as it is and is still what".to_string(),
        "the agent is given, so nothing you write here can alter, narrow or improve the work itself.".to_string(),
    ]
    .join("\n")
}

pub fn decompose_question(state: &RpcState, task: &Task) -> String {
    let constraints: Value = serde_json::from_str(&task.constraints_json).unwrap_or(Value::Null);
    let max_children = constraints
        .get("pieceLimit")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .filter(|n| *n > 0)
        .unwrap_or(MAX_DECOMPOSE_CHILDREN);

    let project_line = task
        .project_id
        .as_deref()
        .and_then(|pid| state.db.get_project(pid).ok().flatten())
        .map(|p| format!("# Project\n{} ({})", p.name, p.root))
        .unwrap_or_else(|| "# Project\nnone".to_string());

    let human_msgs: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select text from task_messages where task_id = ? and role = 'human' order by ts asc, id asc",
            )?;
            let mut out = Vec::new();
            let mut rows = stmt.query((&task.id,))?;
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .unwrap_or_default();

    let mut goal = vec![task.title.clone()];
    goal.extend(human_msgs);

    let open = list_open_tasks_summary(state, task.project_id.as_deref(), &task.id, 40);

    let mut lines = vec![
        "You are the planning controller for Warmstart, a scheduler that routes coding-agent work.".to_string(),
        "Break the goal below into a small number of sequenced pieces of work.".to_string(),
        String::new(),
        "# Goal".to_string(),
        goal.join("\n\n"),
        String::new(),
        project_line,
    ];
    if !open.is_empty() {
        lines.push(String::new());
        lines.push("# Work already on the board — do not duplicate any of it".to_string());
        lines.extend(open);
    }
    lines.extend([
        String::new(),
        "# How to answer".to_string(),
        "Reply with a single JSON object and nothing else that matters:".to_string(),
        String::new(),
        "```json".to_string(),
        "{\"children\":[{\"title\":\"...\",\"acceptance\":\"...\",\"dependsOn\":[0],\"estTokens\":250000}],\"note\":\"...\",\"summary\":\"...\"}".to_string(),
        "```".to_string(),
        String::new(),
        "Rules, all of which are enforced — an answer that breaks one is discarded entirely:".to_string(),
        format!("- At most {max_children} children. Prefer whole pieces of work; split only where the work is genuinely wide."),
        "- List them in dependency order. Every index in `dependsOn` must be SMALLER than the child's own position in the array.".to_string(),
        "- `title` is one line, as you would say it to a colleague. `acceptance` is how someone would know it is done.".to_string(),
        "- `estTokens` is a rough total token cost, or omit it.".to_string(),
        String::new(),
        "Do NOT write prompts, instructions, or implementation notes for these children.".to_string(),
        "They are created paused and the prompt for each is written later when it is resumed.".to_string(),
    ]);
    lines.extend(summary_ask(task));
    lines.join("\n")
}

pub fn gate_question(state: &RpcState, task: &Task, why: &str) -> String {
    let parent = task
        .parent_task_id
        .as_deref()
        .and_then(|pid| state.db.get_task(pid).ok().flatten());
    let from_conversation = parent.as_ref().is_some_and(|p| p.kind == "conversation");
    let siblings = list_open_tasks_summary(state, task.project_id.as_deref(), &task.id, 30);

    let mandate: Value = serde_json::from_str(&task.mandate_json).unwrap_or(Value::Null);
    let allowed = mandate
        .get("allowed")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();

    let mut lines = vec![
        if from_conversation {
            "You are the controller for Warmstart. A follow-up task was filed from an interactive conversation with the operator.".to_string()
        } else {
            "You are the controller for Warmstart. An agent filed this task while working on something else.".to_string()
        },
        if from_conversation {
            "Decide whether it should be admitted or handed to the operator rather than rejecting user-directed follow-ups lightly.".to_string()
        } else {
            "Decide whether it should exist, and in what form. Cheap to reject; expensive to let a fleet generate its own work unchecked.".to_string()
        },
        String::new(),
        format!("# Filed task t{}", task.seq),
        task.title.clone(),
        String::new(),
        format!("# Why it reached you\n{why}"),
        format!("# Authority it would run under\n{allowed}"),
    ];
    if !siblings.is_empty() {
        lines.push(String::new());
        lines.push("# Other open work in this project".to_string());
        lines.extend(siblings);
    }
    lines.extend([
        String::new(),
        "# How to answer".to_string(),
        "```json".to_string(),
        "{\"verdict\":\"accept\"|\"rescope\"|\"reject\"|\"human\",\"title\":\"...\",\"why\":\"...\",\"summary\":\"...\"}".to_string(),
        "```".to_string(),
        String::new(),
        "- `accept` — worth doing as filed. It joins the queue.".to_string(),
        "- `rescope` — worth doing, but not like this. Supply a narrower `title`.".to_string(),
        "- `reject` — duplicate, out of scope, or not worth the tokens. The task is cancelled, not deleted.".to_string(),
        "- `human` — the call is not yours to make.".to_string(),
        String::new(),
        "`why` is one line and will be shown on the task.".to_string(),
    ]);
    lines.extend(summary_ask(task));
    lines.join("\n")
}

pub fn pr_summary_question(commits: &str, diff_stat: Option<&str>, task_hint: Option<&str>) -> String {
    let mut lines = vec![
        "You are generating a pull request title and description for a Git pull request on a public repository.".to_string(),
        String::new(),
        "# Git Commits".to_string(),
        if commits.trim().is_empty() {
            "(no commit messages)".to_string()
        } else {
            commits.to_string()
        },
        String::new(),
    ];
    if let Some(stat) = diff_stat.filter(|s| !s.trim().is_empty()) {
        lines.push("# Diff Stat".to_string());
        lines.push(stat.to_string());
        lines.push(String::new());
    }
    if let Some(hint) = task_hint.filter(|s| !s.trim().is_empty()) {
        lines.push("# High-Level Context".to_string());
        lines.push(hint.to_string());
        lines.push(String::new());
    }
    lines.extend([
        "# Instructions".to_string(),
        "Reply with a single JSON object and nothing else:".to_string(),
        "```json".to_string(),
        "{\"title\": \"...\", \"body\": \"...\"}".to_string(),
        "```".to_string(),
        String::new(),
        "- \"title\": concise one-line summary (at most 100 characters) describing the change.".to_string(),
        "- \"body\": concise description (1-3 short paragraphs or bullet points) explaining what changed and why based on the commits.".to_string(),
        String::new(),
        "CRITICAL SECURITY AND PRIVACY RULE:".to_string(),
        "This pull request will be posted publicly. Do NOT include personal information, private user prompts, personal names, account identifiers, passwords, credentials, tokens, or private conversational details. Focus ONLY on the technical code changes.".to_string(),
    ]);
    lines.join("\n")
}

fn list_open_tasks_summary(
    state: &RpcState,
    project_id: Option<&str>,
    exclude_task_id: &str,
    limit: usize,
) -> Vec<String> {
    state
        .db
        .read(|conn| {
            let mut out = Vec::new();
            let sql = if project_id.is_some() {
                "select seq, status, title from tasks
                  where deleted_at is null and project_id = ? and id != ?
                    and status not in ('completed', 'cancelled', 'failed')
                  order by created_at desc limit ?"
            } else {
                "select seq, status, title from tasks
                  where deleted_at is null and id != ?
                    and status not in ('completed', 'cancelled', 'failed')
                  order by created_at desc limit ?"
            };
            let mut stmt = conn.prepare(sql)?;
            let mut rows = if let Some(pid) = project_id {
                stmt.query((pid, exclude_task_id, limit as i64))?
            } else {
                stmt.query((exclude_task_id, limit as i64))?
            };
            while let Some(r) = rows.next()? {
                let seq: i64 = r.get(0)?;
                let status: String = r.get(1)?;
                let title: String = r.get(2)?;
                let first: String = title.lines().next().unwrap_or("").chars().take(120).collect();
                out.push(format!("- t{seq} ({status}): {first}"));
            }
            Ok(out)
        })
        .unwrap_or_default()
}

// --------------------------------------------------------------------------- queue helpers

pub fn pending_consults(state: &RpcState) -> Vec<ConsultRecord> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, kind, subject_id, status, question, detail,
                        worker_id, session_id, created_at, started_at, ended_at
                   from consults
                  where status = 'pending'
                  order by created_at asc",
            )?;
            let mut out = Vec::new();
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                out.push(ConsultRecord {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    subject_id: r.get(2)?,
                    status: r.get(3)?,
                    question: r.get(4)?,
                    detail: r.get(5)?,
                    worker_id: r.get(6)?,
                    session_id: r.get(7)?,
                    created_at: r.get(8)?,
                    started_at: r.get(9)?,
                    ended_at: r.get(10)?,
                });
            }
            Ok(out)
        })
        .unwrap_or_default()
}

pub fn consults_started_since(state: &RpcState, since: i64) -> i64 {
    state
        .db
        .read(|conn| {
            let n: i64 = conn.query_row(
                "select count(*) from consults where kind != 'smart_route' and started_at is not null and started_at >= ?",
                (since,),
                |r| r.get(0),
            )?;
            Ok(n)
        })
        .unwrap_or(0)
}

pub fn smart_route_consults_started_since(state: &RpcState, since: i64) -> i64 {
    state
        .db
        .read(|conn| {
            let n: i64 = conn.query_row(
                "select count(*) from consults where kind = 'smart_route' and started_at is not null and started_at >= ?",
                (since,),
                |r| r.get(0),
            )?;
            Ok(n)
        })
        .unwrap_or(0)
}

fn broadcast_consult_changed(state: &RpcState, consult_id: &str) {
    let row = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select c.id, c.kind, c.subject_id, t.seq, coalesce(t.title_summary, t.title),
                        c.status, c.question, c.detail, c.worker_id, w.label, c.session_id,
                        c.answer_json, c.outcome, c.fallback_reason, c.created_at, c.started_at, c.ended_at,
                        coalesce((
                            select sum(tr.input_tokens + tr.output_tokens + tr.cache_read_tokens +
                                       tr.cache_write_1h_tokens + tr.cache_write_5m_tokens)
                              from turns tr
                             where tr.session_id = c.session_id
                        ), 0) as spent_tokens
                   from consults c
              left join tasks t on t.id = c.subject_id
              left join workers w on w.id = c.worker_id
                  where c.id = ?",
            )?;
            let mut rows = stmt.query((consult_id,))?;
            if let Some(r) = rows.next()? {
                let answer_json: Option<String> = r.get(11)?;
                let answer = answer_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .unwrap_or(Value::Null);
                let session_id: Option<String> = r.get(10)?;
                let spent_tokens: i64 = if session_id.is_some() { r.get(17)? } else { 0 };
                Ok(Some(json!({
                    "id": r.get::<_, String>(0)?,
                    "kind": r.get::<_, String>(1)?,
                    "subjectId": r.get::<_, Option<String>>(2)?,
                    "subjectSeq": r.get::<_, Option<i64>>(3)?,
                    "subjectTitle": r.get::<_, Option<String>>(4)?,
                    "status": r.get::<_, String>(5)?,
                    "question": r.get::<_, String>(6)?,
                    "detail": r.get::<_, Option<String>>(7)?,
                    "workerId": r.get::<_, Option<String>>(8)?,
                    "workerLabel": r.get::<_, Option<String>>(9)?,
                    "sessionId": session_id,
                    "answer": answer,
                    "outcome": r.get::<_, Option<String>>(12)?,
                    "fallbackReason": r.get::<_, Option<String>>(13)?,
                    "spentTokens": spent_tokens,
                    "createdAt": r.get::<_, i64>(14)?,
                    "startedAt": r.get::<_, Option<i64>>(15)?,
                    "endedAt": r.get::<_, Option<i64>>(16)?,
                })))
            } else {
                Ok(None)
            }
        })
        .ok()
        .flatten();
    if let Some(consult) = row {
        state.broadcast(&json!({ "type": "consult.changed", "consult": consult }));
    }
}

fn broadcast_task_changed(state: &RpcState, task_id: &str) {
    if let Ok(Some(task)) = state.db.get_task(task_id) {
        let task_json = task_to_json(state, &task);
        state.broadcast(&json!({ "type": "task.changed", "task": task_json }));
    }
}

/// Queue a consult idempotently with per-`(kind, subject_id)` cooldown.
pub fn enqueue_consult(
    state: &RpcState,
    kind: &str,
    subject_id: Option<&str>,
    question: &str,
    detail: Option<&str>,
    now: i64,
) -> Option<String> {
    type ConsultRow = (String, String, Option<String>, i64, Option<i64>);
    let existing: Option<ConsultRow> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, status, outcome, created_at, ended_at from consults
                  where kind = ? and subject_id is ?
                  order by created_at desc limit 1",
            )?;
            let mut rows = stmt.query((kind, subject_id))?;
            if let Some(r) = rows.next()? {
                Ok(Some((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            } else {
                Ok(None)
            }
        })
        .ok()
        .flatten();

    if let Some((existing_id, status, outcome, created_at, ended_at)) = existing {
        if status == "pending" {
            return Some(existing_id);
        }
        let explicitly_dropped = kind == "smart_route"
            && status == "failed"
            && outcome
                .as_deref()
                .is_some_and(|o| o.starts_with("Dropped:"));
        if !explicitly_dropped {
            let age = now.saturating_sub(ended_at.unwrap_or(created_at));
            if age < consult_cooldown_ms(kind) {
                return None;
            }
        }
    }

    let id = format!("consult-{}", Uuid::new_v4().simple());
    let inserted = state.db.write(|tx| {
        tx.execute(
            "insert into consults (id, kind, subject_id, status, question, detail, created_at)
             values (?, ?, ?, 'pending', ?, ?, ?)",
            (&id, kind, subject_id, question, detail, now),
        )?;
        Ok(())
    });
    if inserted.is_ok() {
        broadcast_consult_changed(state, &id);
        Some(id)
    } else {
        None
    }
}

fn settle_consult(
    state: &RpcState,
    id: &str,
    status: &str,
    answer: Option<&Value>,
    outcome: Option<&str>,
    fallback_reason: Option<&str>,
    now: i64,
) {
    let answer_json = answer.and_then(|v| serde_json::to_string(v).ok());
    let _ = state.db.write(|tx| {
        tx.execute(
            "update consults
                set status = ?,
                    answer_json = coalesce(?, answer_json),
                    outcome = coalesce(?, outcome),
                    fallback_reason = coalesce(?, fallback_reason),
                    ended_at = ?
              where id = ?",
            (status, answer_json, outcome, fallback_reason, now, id),
        )?;
        Ok(())
    });
    broadcast_consult_changed(state, id);
}

// --------------------------------------------------------------------------- title sweep

/// Enqueue `title` consults for long, unlabelled, active tasks when `settings.summariseTitles` is on.
pub fn sweep_title_summaries(state: &RpcState, now: i64) -> usize {
    let enabled = state
        .db
        .get_setting::<bool>("summariseTitles")
        .ok()
        .flatten()
        .map(|(v, _)| v)
        .unwrap_or(false);
    if !enabled {
        return 0;
    }

    let candidate_ids: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, title from tasks
                  where deleted_at is null
                    and title_summary is null
                    and status not in ('completed', 'cancelled', 'failed')
                  order by created_at desc
                  limit 60",
            )?;
            let mut out = Vec::new();
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let id: String = r.get(0)?;
                let title: String = r.get(1)?;
                if title.chars().count() > TITLE_SUMMARY_THRESHOLD {
                    out.push(id);
                }
            }
            Ok(out)
        })
        .unwrap_or_default();

    let mut queued = 0usize;
    for id in candidate_ids {
        if queued >= TITLE_SWEEP_BATCH_LIMIT {
            break;
        }
        let Some(task) = state.db.get_task(&id).ok().flatten() else {
            continue;
        };
        if task.title_summary.is_some() {
            continue;
        }
        // Skip if a title consult is already pending or inside cooldown.
        let recent_exists = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select status, created_at, ended_at from consults
                      where kind = 'title' and subject_id = ?
                      order by created_at desc limit 1",
                )?;
                let mut rows = stmt.query((&task.id,))?;
                if let Some(r) = rows.next()? {
                    let status: String = r.get(0)?;
                    let created_at: i64 = r.get(1)?;
                    let ended_at: Option<i64> = r.get(2)?;
                    if status == "pending" {
                        return Ok(true);
                    }
                    let age = now.saturating_sub(ended_at.unwrap_or(created_at));
                    return Ok(age < consult_cooldown_ms("title"));
                }
                Ok(false)
            })
            .unwrap_or(true);
        if recent_exists {
            continue;
        }
        let q = title_question(&task);
        if enqueue_consult(state, "title", Some(&task.id), &q, None, now).is_some() {
            queued += 1;
        }
    }
    queued
}

// --------------------------------------------------------------------------- standing & applying

pub fn question_still_stands(state: &RpcState, consult: &ConsultRecord) -> Result<(), String> {
    let Some(ref subject_id) = consult.subject_id else {
        return Ok(());
    };
    let Some(task) = state.db.get_task(subject_id).ok().flatten() else {
        return Err("the task is gone".to_string());
    };
    if task.deleted_at.is_some() {
        return Err("the task was deleted".to_string());
    }
    match consult.kind.as_str() {
        "decompose" => {
            if matches!(task.status.as_str(), "assigned" | "ready") {
                Ok(())
            } else {
                Err(format!("the plan task is {}", task.status))
            }
        }
        "route" => {
            if task.status == "ready" {
                Ok(())
            } else {
                Err(format!("the task is {}", task.status))
            }
        }
        "smart_route" => {
            if task.status != "ready" {
                return Err(format!("the task is {}", task.status));
            }
            let c: Value = serde_json::from_str(&task.constraints_json).unwrap_or(Value::Null);
            if c.get("modelPolicy").and_then(Value::as_str) != Some("smart") {
                return Err("the task is no longer using Smart Route".to_string());
            }
            if c.get("workerId").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
                || c.get("model").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
            {
                return Err("the task was pinned manually".to_string());
            }
            let sr_status = c
                .get("smartRoute")
                .and_then(|v| v.get("status"))
                .and_then(Value::as_str);
            if matches!(sr_status, Some("decided" | "fallback")) {
                return Err("Smart Route already decided this task".to_string());
            }
            Ok(())
        }
        "gate" => {
            if task.status == "paused_user" {
                Ok(())
            } else {
                Err(format!("the task is already {}", task.status))
            }
        }
        "title" => {
            if matches!(task.status.as_str(), "completed" | "cancelled" | "failed") {
                Err(format!("the task is already {}", task.status))
            } else {
                Ok(())
            }
        }
        // triage
        _ => {
            if matches!(task.status.as_str(), "awaiting_human" | "failed") {
                Ok(())
            } else {
                Err(format!("the task moved on to {}", task.status))
            }
        }
    }
}

fn note_title_summary(state: &RpcState, task: &Task, answer: &Value, now: i64) {
    let Some(summary) = validate_title_summary(answer) else {
        return;
    };
    if task.title_summary.as_deref() == Some(summary.as_str()) {
        return;
    }
    let _ = state.db.write(|tx| {
        tx.execute(
            "update tasks set title_summary = ?, updated_at = ? where id = ?",
            (&summary, now, &task.id),
        )?;
        Ok(())
    });
    broadcast_task_changed(state, &task.id);
}

fn known_models_for_task(state: &RpcState, task: &Task) -> Vec<String> {
    let constraints: Value = serde_json::from_str(&task.constraints_json).unwrap_or(Value::Null);
    let adapter_id = constraints
        .get("adapterId")
        .and_then(Value::as_str)
        .unwrap_or("claude-code");
    let Some(cm_id) = state
        .adapters
        .get(adapter_id)
        .ok()
        .map(|ad| ad.info().policy.cost_model_id.clone())
    else {
        return Vec::new();
    };
    let Some(cm) = state.cost_models.get(&cm_id) else {
        return Vec::new();
    };
    cm.model_ids().into_iter().map(str::to_string).collect()
}

pub fn apply_smart_route_outcome(
    state: &RpcState,
    task: &Task,
    answer: &SmartRouteAnswer,
    basis: &str,
    consult_id: Option<&str>,
    now: i64,
) -> String {
    use warmstart_core::modeltags::{clean_tags, tags_label, tier_slug};
    use warmstart_core::smartroute::SmartRouteDecision;

    let mut combined_tags = Vec::with_capacity(1 + answer.feature_tags.len());
    combined_tags.push(answer.tier.clone());
    combined_tags.extend(answer.feature_tags.iter().cloned());
    let model_tags = clean_tags(&combined_tags);

    let status = if basis == "controller" {
        "decided"
    } else {
        "fallback"
    };
    let decision = SmartRouteDecision {
        status: status.to_string(),
        tier: Some(answer.tier.clone()),
        feature_tags: answer.feature_tags.clone(),
        delegation_tiers: answer.delegation_tiers.clone(),
        why: answer.why.clone(),
        basis: basis.to_string(),
        consult_id: consult_id.map(ToOwned::to_owned),
        decided_at: Some(now),
        worker_label: None,
        model: None,
        effort: None,
        dispatch_why: None,
    };

    let mut map = serde_json::from_str::<serde_json::Map<String, Value>>(&task.constraints_json)
        .unwrap_or_default();
    map.insert("modelPolicy".to_string(), json!("smart"));
    map.insert("modelTags".to_string(), json!(model_tags));
    if let Ok(sr_val) = serde_json::to_value(&decision) {
        map.insert("smartRoute".to_string(), sr_val);
    }
    let constraints_json = serde_json::to_string(&Value::Object(map)).unwrap_or_else(|_| "{}".to_string());

    let _ = state.db.write(|tx| {
        tx.execute(
            "update tasks
                set constraints_json = ?,
                    hold_reason = null,
                    hold_until = null,
                    updated_at = ?
              where id = ?",
            (&constraints_json, now, &task.id),
        )?;
        Ok(())
    });

    let tag_text = tags_label(&model_tags);
    let del_note = if !answer.delegation_tiers.is_empty() {
        let slugs: Vec<String> = answer.delegation_tiers.iter().map(|t| format!("[{}]", tier_slug(t))).collect();
        format!(" · delegate dev subtasks to {}", slugs.join(", "))
    } else {
        String::new()
    };
    let headline = if basis == "controller" {
        format!("Smart Route chose {tag_text}{del_note}")
    } else {
        format!("Smart Route fallback chose {tag_text}{del_note}")
    };
    let detail = if answer.why.trim().is_empty() {
        None
    } else {
        Some(answer.why.trim())
    };
    let _ = append_task_message(
        &state.db,
        &task.id,
        "system",
        &headline,
        None,
        Some("smart_route.decided"),
        detail,
        now,
    );
    broadcast_task_changed(state, &task.id);
    state.nudge_scheduler();
    format!("t{} routed to {tag_text}", task.seq)
}

/// Immediately apply a deterministic Smart Route fallback and record an audit row in `consults`.
pub fn apply_immediate_smart_route_fallback(
    state: &RpcState,
    task: &Task,
    policy: &warmstart_core::smartroute::SmartRoutePolicy,
    reason: &str,
    now: i64,
) -> SmartRouteAnswer {
    let ctx = collect_smart_route_context(state, policy, now);
    let ans = deterministic_smart_route(state, task, policy, &ctx.allowed_tiers);
    let (question, detail) = smart_route_question(state, task, policy, &ctx);
    let consult_id = format!("consult-{}", Uuid::new_v4().simple());
    let outcome = apply_smart_route_outcome(state, task, &ans, "fallback", Some(&consult_id), now);
    let ans_json = json!({
        "tier": ans.tier,
        "featureTags": ans.feature_tags,
        "delegationTiers": ans.delegation_tiers,
        "why": ans.why,
    });
    let _ = state.db.write(|tx| {
        tx.execute(
            "insert into consults (id, kind, subject_id, status, question, detail, answer_json, outcome, fallback_reason, created_at, ended_at)
             values (?, 'smart_route', ?, 'fallback', ?, ?, ?, ?, ?, ?, ?)",
            (
                &consult_id,
                &task.id,
                &question,
                &detail,
                ans_json.to_string(),
                &outcome,
                reason,
                now,
                now,
            ),
        )?;
        Ok(())
    });
    broadcast_consult_changed(state, &consult_id);
    ans
}

fn apply_consult(state: &RpcState, consult: &ConsultRecord, answer: &Value, now: i64) -> Result<String, String> {
    let Some(ref subject_id) = consult.subject_id else {
        return Err("the task this was about is gone".to_string());
    };
    let Some(task) = state.db.get_task(subject_id).ok().flatten() else {
        return Err("the task this was about is gone".to_string());
    };

    match consult.kind.as_str() {
        "title" => {
            let summary = validate_title_summary(answer).ok_or_else(|| {
                format!("no usable one-line summary (at most {MAX_TITLE_SUMMARY} characters)")
            })?;
            let _ = state.db.write(|tx| {
                tx.execute(
                    "update tasks set title_summary = ?, updated_at = ? where id = ?",
                    (&summary, now, &task.id),
                )?;
                Ok(())
            });
            broadcast_task_changed(state, &task.id);
            Ok(format!("t{} labelled “{summary}”", task.seq))
        }
        "decompose" => {
            let constraints: Value =
                serde_json::from_str(&task.constraints_json).unwrap_or(Value::Null);
            let max_children = constraints
                .get("pieceLimit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .filter(|n| *n > 0)
                .unwrap_or(MAX_DECOMPOSE_CHILDREN);
            let children = validate_decomposition(answer, max_children)?;
            note_title_summary(state, &task, answer, now);

            let piece_priority = constraints
                .get("piecePriority")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| task.priority.clone());
            let piece_finish = constraints
                .get("pieceFinishPolicy")
                .and_then(Value::as_str)
                .unwrap_or("commit-and-merge");
            let piece_sharing = constraints
                .get("pieceSessionSharing")
                .and_then(Value::as_str)
                .unwrap_or("on");
            let piece_constraints = constraints
                .get("pieceConstraints")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let piece_constraints_json =
                serde_json::to_string(&piece_constraints).unwrap_or_else(|_| "{}".to_string());

            let mut created_ids = Vec::with_capacity(children.len());
            for child in &children {
                let input = TaskCreateInput {
                    id: None,
                    title: child.title.clone(),
                    project_id: task.project_id.clone(),
                    parent_task_id: Some(task.id.clone()),
                    priority: piece_priority.clone(),
                    kind: "work".to_string(),
                    status: Some(TaskStatus::PausedUser),
                    finish_policy: piece_finish.to_string(),
                    constraints_json: piece_constraints_json.clone(),
                    created_by_json: json!({ "kind": "controller" }).to_string(),
                    ..Default::default()
                };
                let made = create_task(&state.db, input, now).map_err(|e| e.to_string())?;
                let _ = append_task_message(
                    &state.db,
                    &made.id,
                    "controller",
                    &made.title,
                    None,
                    None,
                    None,
                    now,
                );
                if child.est_tokens.is_some() || piece_sharing != "on" {
                    let _ = state.db.write(|tx| {
                        tx.execute(
                            "update tasks set est_tokens = coalesce(?, est_tokens), session_sharing = ? where id = ?",
                            (child.est_tokens, piece_sharing, &made.id),
                        )?;
                        Ok(())
                    });
                }
                if !child.acceptance.is_empty() {
                    let one_line: String = child.acceptance.lines().next().unwrap_or("").trim().to_string();
                    let _ = append_task_message(
                        &state.db,
                        &made.id,
                        "system",
                        &format!("Done when: {one_line}"),
                        None,
                        None,
                        Some(&child.acceptance),
                        now,
                    );
                }
                for &dep_idx in &child.depends_on {
                    if let Some(dep_id) = created_ids.get(dep_idx) {
                        let _ = state.db.write(|tx| {
                            tx.execute(
                                "insert or ignore into task_deps (task_id, depends_on) values (?, ?)",
                                (&made.id, dep_id),
                            )?;
                            Ok(())
                        });
                    }
                }
                broadcast_task_changed(state, &made.id);
                created_ids.push(made.id);
            }
            let _ = append_task_message(
                &state.db,
                &task.id,
                "controller",
                &format!("Proposed {} piece(s), created paused for your review.", created_ids.len()),
                None,
                None,
                None,
                now,
            );
            let _ = set_status(
                &state.db,
                &task.id,
                TaskStatus::AwaitingHuman,
                StatusExtra {
                    assignee: Some(Some("human".to_string())),
                    hold_reason: Some(Some("review the proposed breakdown and resume each piece".to_string())),
                    ..Default::default()
                },
                now,
            );
            broadcast_task_changed(state, &task.id);
            Ok(format!("created {} paused child task(s)", created_ids.len()))
        }
        "triage" => {
            let known = known_models_for_task(state, &task);
            let decision = validate_triage(answer, &known)?;
            note_title_summary(state, &task, answer, now);
            match decision {
                TriageDecision::Human { why } => {
                    let tail = if why.is_empty() { String::new() } else { format!(" {why}") };
                    let _ = append_task_message(
                        &state.db,
                        &task.id,
                        "system",
                        "Controller needs you",
                        None,
                        None,
                        Some(&format!("This needs a person.{tail}")),
                        now,
                    );
                    let _ = set_status(
                        &state.db,
                        &task.id,
                        TaskStatus::AwaitingHuman,
                        StatusExtra {
                            assignee: Some(Some("human".to_string())),
                            hold_reason: Some(Some(format!("the controller decided this needs a person.{tail}"))),
                            ..Default::default()
                        },
                        now,
                    );
                    broadcast_task_changed(state, &task.id);
                    Ok("handed to a person".to_string())
                }
                TriageDecision::Retry { why } => {
                    let _ = append_task_message(
                        &state.db,
                        &task.id,
                        "system",
                        "Controller: retrying unchanged",
                        None,
                        None,
                        (!why.is_empty()).then_some(why.as_str()),
                        now,
                    );
                    let _ = set_status(&state.db, &task.id, TaskStatus::Ready, StatusExtra::default(), now);
                    broadcast_task_changed(state, &task.id);
                    state.nudge_scheduler();
                    Ok("queued for another attempt".to_string())
                }
                TriageDecision::Rewrite { prompt, why } => {
                    let _ = append_task_message(
                        &state.db,
                        &task.id,
                        "system",
                        "Controller rewrote the instruction",
                        None,
                        None,
                        (!why.is_empty()).then_some(why.as_str()),
                        now,
                    );
                    let _ = append_task_message(&state.db, &task.id, "controller", &prompt, None, None, None, now);
                    let _ = set_status(&state.db, &task.id, TaskStatus::Ready, StatusExtra::default(), now);
                    broadcast_task_changed(state, &task.id);
                    state.nudge_scheduler();
                    Ok("instruction rewritten and requeued".to_string())
                }
                TriageDecision::Escalate { model, why } => {
                    let mut c: Value = serde_json::from_str(&task.constraints_json).unwrap_or_else(|_| json!({}));
                    if let Some(obj) = c.as_object_mut() {
                        obj.insert("model".to_string(), json!(model));
                    }
                    let c_json = serde_json::to_string(&c).unwrap_or_else(|_| "{}".to_string());
                    let _ = state.db.write(|tx| {
                        tx.execute(
                            "update tasks set constraints_json = ?, updated_at = ? where id = ?",
                            (&c_json, now, &task.id),
                        )?;
                        Ok(())
                    });
                    let _ = append_task_message(
                        &state.db,
                        &task.id,
                        "system",
                        &format!("Controller escalated to {model}"),
                        None,
                        None,
                        (!why.is_empty()).then_some(why.as_str()),
                        now,
                    );
                    let _ = set_status(&state.db, &task.id, TaskStatus::Ready, StatusExtra::default(), now);
                    broadcast_task_changed(state, &task.id);
                    state.nudge_scheduler();
                    Ok(format!("escalated to {model}"))
                }
            }
        }
        "gate" => {
            let verdict = validate_gate(answer)?;
            note_title_summary(state, &task, answer, now);
            match verdict {
                GateVerdict::Accept { why } => {
                    let _ = append_task_message(
                        &state.db,
                        &task.id,
                        "system",
                        "Controller admitted this task",
                        None,
                        None,
                        (!why.is_empty()).then_some(why.as_str()),
                        now,
                    );
                    let _ = set_status(&state.db, &task.id, TaskStatus::Ready, StatusExtra::default(), now);
                    broadcast_task_changed(state, &task.id);
                    state.nudge_scheduler();
                    Ok("admitted".to_string())
                }
                GateVerdict::Rescope { title, why } => {
                    let _ = state.db.write(|tx| {
                        tx.execute(
                            "update tasks set title = ?, updated_at = ? where id = ?",
                            (&title, now, &task.id),
                        )?;
                        Ok(())
                    });
                    let _ = append_task_message(
                        &state.db,
                        &task.id,
                        "system",
                        "Controller rescoped and admitted this task",
                        None,
                        None,
                        (!why.is_empty()).then_some(why.as_str()),
                        now,
                    );
                    let _ = set_status(&state.db, &task.id, TaskStatus::Ready, StatusExtra::default(), now);
                    broadcast_task_changed(state, &task.id);
                    state.nudge_scheduler();
                    Ok("rescoped and admitted".to_string())
                }
                GateVerdict::Reject { why } => {
                    let _ = append_task_message(
                        &state.db,
                        &task.id,
                        "system",
                        "Controller rejected this task",
                        None,
                        None,
                        (!why.is_empty()).then_some(why.as_str()),
                        now,
                    );
                    let _ = set_status(
                        &state.db,
                        &task.id,
                        TaskStatus::Cancelled,
                        StatusExtra {
                            hold_reason: Some(Some(if why.is_empty() {
                                "rejected by controller".to_string()
                            } else {
                                why
                            })),
                            ..Default::default()
                        },
                        now,
                    );
                    broadcast_task_changed(state, &task.id);
                    crate::runtime::delegation::on_task_settled(state, &task.id, now);
                    Ok("rejected (cancelled)".to_string())
                }
                GateVerdict::Human { why } => {
                    let _ = append_task_message(
                        &state.db,
                        &task.id,
                        "system",
                        "Controller left this for your review",
                        None,
                        None,
                        (!why.is_empty()).then_some(why.as_str()),
                        now,
                    );
                    let _ = set_status(
                        &state.db,
                        &task.id,
                        TaskStatus::AwaitingHuman,
                        StatusExtra {
                            assignee: Some(Some("human".to_string())),
                            hold_reason: Some(Some(if why.is_empty() {
                                "left for your review".to_string()
                            } else {
                                why
                            })),
                            ..Default::default()
                        },
                        now,
                    );
                    broadcast_task_changed(state, &task.id);
                    Ok("handed to a person".to_string())
                }
            }
        }
        "route" => {
            let candidates: Vec<RouteCandidateSpec> = list_active_workers(state)
                .into_iter()
                .map(|w| RouteCandidateSpec {
                    worker_id: w.id,
                    model: w.default_model,
                    score: 0.0,
                })
                .collect();
            let (worker_id, model, _why) = validate_route(answer, &candidates)?;
            note_title_summary(state, &task, answer, now);
            let label = state
                .db
                .get_worker(&worker_id)
                .ok()
                .flatten()
                .map(|w| w.label)
                .unwrap_or_else(|| worker_id.chars().take(8).collect());
            let suffix = model.as_deref().map(|m| format!(" ({m})")).unwrap_or_default();
            Ok(format!("t{} routed to {label}{suffix}", task.seq))
        }
        "smart_route" => {
            let policy = crate::rpc::system::load_smart_route_policy(&state.db);
            let ctx = collect_smart_route_context(state, &policy, now);
            let parsed = validate_smart_route(answer, &ctx.allowed_tiers, &ctx.allowed_features)?;
            note_title_summary(state, &task, answer, now);
            Ok(apply_smart_route_outcome(
                state,
                &task,
                &parsed,
                "controller",
                Some(&consult.id),
                now,
            ))
        }
        other => Err(format!("unknown consult kind '{other}'")),
    }
}

fn apply_fallback(state: &RpcState, consult: &ConsultRecord, reason: &str, now: i64) -> String {
    let outcome = if let Some(ref subject_id) = consult.subject_id {
        if let Some(task) = state.db.get_task(subject_id).ok().flatten() {
            match consult.kind.as_str() {
                "decompose" => {
                    let _ = append_task_message(
                        &state.db,
                        &task.id,
                        "system",
                        "Needs decomposing — no controller was available",
                        None,
                        None,
                        Some("This needs decomposing and no controller was available to do it. Break it into tasks by hand, or designate a controller account and requeue it."),
                        now,
                    );
                    let _ = set_status(
                        &state.db,
                        &task.id,
                        TaskStatus::AwaitingHuman,
                        StatusExtra {
                            assignee: Some(Some("human".to_string())),
                            hold_reason: Some(Some("this needs breaking into tasks and no controller was available to do it".to_string())),
                            ..Default::default()
                        },
                        now,
                    );
                    broadcast_task_changed(state, &task.id);
                    "left for a person to decompose".to_string()
                }
                "triage" => {
                    let _ = append_task_message(
                        &state.db,
                        &task.id,
                        "system",
                        "Failed more than once — no controller was available",
                        None,
                        None,
                        Some("This has failed more than once and no controller was available to diagnose it."),
                        now,
                    );
                    let _ = set_status(
                        &state.db,
                        &task.id,
                        TaskStatus::AwaitingHuman,
                        StatusExtra {
                            assignee: Some(Some("human".to_string())),
                            hold_reason: Some(Some("this has failed more than once and no controller was available to diagnose it".to_string())),
                            ..Default::default()
                        },
                        now,
                    );
                    broadcast_task_changed(state, &task.id);
                    "left for a person to triage".to_string()
                }
                "gate" => {
                    let _ = append_task_message(
                        &state.db,
                        &task.id,
                        "system",
                        "Held for your review — no controller was available",
                        None,
                        None,
                        Some("Filed by an agent and held for review; no controller was available. It stays waiting on you until you resume or delete it."),
                        now,
                    );
                    let _ = set_status(
                        &state.db,
                        &task.id,
                        TaskStatus::AwaitingHuman,
                        StatusExtra {
                            assignee: Some(Some("human".to_string())),
                            hold_reason: Some(Some("filed by an agent and held for review — no controller was available".to_string())),
                            ..Default::default()
                        },
                        now,
                    );
                    broadcast_task_changed(state, &task.id);
                    "left for a person to review".to_string()
                }
                "route" => "the highest-scoring worker is used".to_string(),
                "smart_route" => {
                    let policy = crate::rpc::system::load_smart_route_policy(&state.db);
                    let ctx = collect_smart_route_context(state, &policy, now);
                    let ans = deterministic_smart_route(state, &task, &policy, &ctx.allowed_tiers);
                    apply_smart_route_outcome(state, &task, &ans, "fallback", Some(&consult.id), now)
                }
                // Silent by design: an unlabelled task keeps showing its prompt.
                "title" => "the task keeps showing its prompt".to_string(),
                _ => "deterministic fallback".to_string(),
            }
        } else {
            "nothing to do; the task is gone".to_string()
        }
    } else {
        "nothing to do; the task is gone".to_string()
    };

    settle_consult(
        state,
        &consult.id,
        "fallback",
        None,
        Some(&outcome),
        Some(reason),
        now,
    );
    outcome
}

// --------------------------------------------------------------------------- spawning & asking

fn consult_cwd(state: &RpcState) -> PathBuf {
    let dir = state.data_dir.join("scratch");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_controller_session(
    state: &RpcState,
    worker: &Worker,
    purpose: &str,
    model: Option<&str>,
    effort: Option<&str>,
    cwd: PathBuf,
    permission_mode: Option<String>,
    now: i64,
) -> Result<(String, StreamPrompts), String> {
    let adapter = state
        .adapters
        .get(&worker.adapter_id)
        .map_err(|e| e.to_string())?;
    let info = adapter.info();
    let session_id = Uuid::new_v4().to_string();

    let mut req = SpawnRequest::new(
        session_id.clone(),
        &worker.isolation_root,
        &cwd,
        Transport::Stream,
    );
    req.model = model.map(str::to_string);
    req.effort = effort.map(str::to_string);
    req.permission_mode = permission_mode;

    let ctx = state
        .adapters
        .get(&worker.adapter_id)
        .ok()
        .map(PlanContext::host_for)
        .unwrap_or_else(PlanContext::host);
    let plan = state
        .adapters
        .plan(&worker.adapter_id, &req, &ctx)
        .map_err(|e| e.to_string())?;
    for dir in &plan.prepare_dirs {
        let _ = std::fs::create_dir_all(dir);
    }

    state
        .db
        .insert_session(&NewSession {
            id: session_id.clone(),
            worker_id: worker.id.clone(),
            adapter_id: worker.adapter_id.clone(),
            transport: "stream".to_string(),
            cwd: cwd.to_string_lossy().to_string(),
            state: "live".to_string(),
            started_at: now,
            project_id: None,
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
        })
        .map_err(|e| e.to_string())?;

    let _ = state.db.write(|tx| {
        tx.execute(
            "update sessions set purpose = ? where id = ?",
            (purpose, &session_id),
        )?;
        Ok(())
    });

    let framing = match info.capabilities.output_framing.value {
        AdapterOutputFraming::Message => OutputFraming::Message,
        AdapterOutputFraming::Delta => OutputFraming::Delta,
    };
    let decoder = adapter.stream_decoder(DecodeOptions::default());

    // ⛔ `agent_url: None`: unattended consults get zero Warmstart tools.
    let spawned_sid = state
        .sessions
        .spawn_stream(StreamSpawnSpec {
            session_id: Some(session_id.clone()),
            worker_id: worker.id.clone(),
            adapter_id: worker.adapter_id.clone(),
            command: plan.command,
            args: plan.args,
            cwd,
            env_overrides: plan.env,
            task_id: None,
            run_id: None,
            output_framing: framing,
            decoder,
            agent_url: None,
        })
        .map_err(|e| e.to_string())?;

    Ok((spawned_sid, info.capabilities.stream_prompts.value))
}

fn send_encoded_prompt(
    state: &RpcState,
    adapter_id: &str,
    session_id: &str,
    prompt: &str,
    stream_prompts: StreamPrompts,
) -> Result<(), String> {
    let adapter = state.adapters.get(adapter_id).map_err(|e| e.to_string())?;
    let mut encoded = adapter.encode_stream_prompt(prompt, &[]);
    if !encoded.ends_with('\n') {
        encoded.push('\n');
    }
    state
        .sessions
        .write_input(session_id, encoded.as_bytes())
        .map_err(|e| e.to_string())?;
    if stream_prompts == StreamPrompts::Once {
        let _ = state.sessions.end_input(session_id);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn record_turn_usage(
    state: &RpcState,
    session_id: &str,
    model: Option<&str>,
    effort: Option<&str>,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    now: i64,
) {
    if input_tokens == 0 && output_tokens == 0 && cache_read_tokens == 0 && cache_write_tokens == 0 {
        return;
    }
    let _ = state.db.write(|tx| {
        tx.execute(
            "insert into turns (session_id, ts, model, effort, input_tokens, output_tokens, cache_read_tokens, cache_write_5m_tokens)
             values (?, ?, ?, ?, ?, ?, ?, ?)",
            (
                session_id,
                now,
                model,
                effort,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
            ),
        )?;
        Ok(())
    });
}

fn session_spent_tokens(state: &RpcState, session_id: &str) -> i64 {
    state
        .db
        .read(|conn| {
            let total: i64 = conn.query_row(
                "select coalesce(sum(input_tokens + output_tokens + cache_read_tokens + cache_write_1h_tokens + cache_write_5m_tokens), 0)
                   from turns where session_id = ?",
                (session_id,),
                |r| r.get(0),
            )?;
            Ok(total)
        })
        .unwrap_or(0)
}

fn extract_stream_usage(event: &Value) -> Option<(i64, i64, i64, i64)> {
    let usage = event.get("usage")?;
    let i = usage
        .get("input_tokens")
        .or_else(|| usage.get("input"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let o = usage
        .get("output_tokens")
        .or_else(|| usage.get("output"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cr = usage
        .get("cache_read_input_tokens")
        .or_else(|| usage.get("cacheRead"))
        .or_else(|| usage.get("cache_read"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cw = usage
        .get("cache_creation_input_tokens")
        .or_else(|| usage.get("cacheWrite"))
        .or_else(|| usage.get("cache_write"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    (i > 0 || o > 0 || cr > 0 || cw > 0).then_some((i, o, cr, cw))
}

#[allow(clippy::too_many_arguments)]
async fn ask_session(
    state: &RpcState,
    adapter_id: &str,
    session_id: &str,
    model: Option<&str>,
    effort: Option<&str>,
    question: &str,
    stream_prompts: StreamPrompts,
    timeout_ms: u64,
) -> Option<String> {
    let mut rx = state.sessions.subscribe();

    if stream_prompts != StreamPrompts::Once {
        tokio::time::sleep(Duration::from_millis(PROMPT_DELAY_MS)).await;
    }
    if let Err(err) = send_encoded_prompt(state, adapter_id, session_id, question, stream_prompts) {
        tracing::warn!("could not send controller prompt on {session_id}: {err}");
        return None;
    }

    let mut text = String::new();
    let mut input_tokens = 0i64;
    let mut output_tokens = 0i64;
    let mut cache_read_tokens = 0i64;
    let mut cache_write_tokens = 0i64;

    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let result = loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Err(_) => break None,
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                break (!text.trim().is_empty()).then_some(text);
            }
            Ok(Ok(RunnerEvent::SessionStream {
                session_id: sid,
                event,
            })) if sid == session_id => {
                let kind = event
                    .get("kind")
                    .or_else(|| event.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some((i, o, cr, cw)) = extract_stream_usage(&event) {
                    input_tokens = input_tokens.max(i);
                    output_tokens = output_tokens.max(o);
                    cache_read_tokens = cache_read_tokens.max(cr);
                    cache_write_tokens = cache_write_tokens.max(cw);
                }
                if kind == "assistant_text" {
                    if let Some(chunk) = event.get("text").and_then(Value::as_str) {
                        text.push_str(chunk);
                    }
                } else if kind == "result" {
                    let is_err = event
                        .get("isError")
                        .or_else(|| event.get("is_error"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if is_err {
                        break None;
                    }
                    if let Some(rtext) = event
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        break Some(rtext.to_string());
                    }
                    break (!text.trim().is_empty()).then_some(text);
                }
            }
            Ok(Ok(RunnerEvent::SessionExit {
                session_id: sid, ..
            })) if sid == session_id => {
                break (!text.trim().is_empty()).then_some(text);
            }
            _ => continue,
        }
    };

    record_turn_usage(
        state,
        session_id,
        model,
        effort,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        now_ms(),
    );
    result
}

// --------------------------------------------------------------------------- draining

/// Run one pass of the controller drain loop (at most one consult answered per call).
pub async fn drain_consults(state: &RpcState) -> DrainResult {
    if DRAINING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return DrainResult {
            answered: 0,
            pending: pending_consults(state).len() as i64,
            note: "already draining".to_string(),
        };
    }

    let out = drain_consults_inner(state).await;
    DRAINING.store(false, Ordering::SeqCst);
    out
}

async fn drain_consults_inner(state: &RpcState) -> DrainResult {
    let now = now_ms();
    let _ = sweep_title_summaries(state, now);

    let mut queue = pending_consults(state);
    queue.sort_by_key(|c| consult_deadline_for(state, &c.kind, c.created_at));

    let mut answered = 0usize;
    let mut notes = Vec::new();
    let smart_policy = crate::rpc::system::load_smart_route_policy(&state.db);

    for consult in queue {
        let now = now_ms();
        let timeout_ms = answer_timeout_for_state(state, &consult.kind, consult.created_at, now);
        if timeout_ms < MIN_ANSWER_MS {
            let _ = apply_fallback(state, &consult, "no controller answered within the window", now);
            notes.push(format!("{} fell back on time", consult.kind));
            continue;
        }

        if let Err(reason) = question_still_stands(state, &consult) {
            settle_consult(
                state,
                &consult.id,
                "failed",
                None,
                Some(&format!("Dropped: {reason}")),
                None,
                now,
            );
            notes.push(format!("{} dropped", consult.kind));
            continue;
        }

        if consult.kind == "smart_route" {
            if smart_route_consults_started_since(state, now - HOUR_MS) >= smart_policy.hourly_cap {
                let _ = apply_fallback(
                    state,
                    &consult,
                    &format!("Smart Route hourly cap of {} reached", smart_policy.hourly_cap),
                    now,
                );
                notes.push("smart_route fell back on hourly cap".to_string());
                continue;
            }
        } else if consults_started_since(state, now - HOUR_MS) >= HOURLY_CAP {
            notes.push(format!("hourly cap of {HOURLY_CAP} reached"));
            continue;
        }

        let choice = choose_controller(state, Some(&consult.kind), now);
        let Some(worker) = choice.worker else {
            if consult.kind == "smart_route" {
                let _ = apply_fallback(
                    state,
                    &consult,
                    &format!("no controller available: {}", choice.reason),
                    now,
                );
                notes.push("smart_route fell back (no controller)".to_string());
                continue;
            }
            notes.push(format!("no controller available: {}", choice.reason));
            break;
        };

        // Ensure structured prompts even for consult rows enqueued with legacy shorthand text.
        let question = resolve_consult_question(state, &consult);
        run_consult(
            state,
            &consult,
            &question,
            &worker,
            choice.model.as_deref(),
            choice.effort.as_deref(),
            timeout_ms as u64,
        )
        .await;
        answered += 1;
        // One per pass so a burst cannot spike spend.
        break;
    }

    let pending = pending_consults(state).len() as i64;
    let note = if !notes.is_empty() {
        notes.join("; ")
    } else if answered > 0 {
        "answered".to_string()
    } else {
        "nothing to decide".to_string()
    };
    DrainResult {
        answered,
        pending,
        note,
    }
}

fn resolve_consult_question(state: &RpcState, consult: &ConsultRecord) -> String {
    if consult.question.contains("```json") || consult.question.contains("\"summary\"") {
        return consult.question.clone();
    }
    let Some(ref subject_id) = consult.subject_id else {
        return consult.question.clone();
    };
    let Some(task) = state.db.get_task(subject_id).ok().flatten() else {
        return consult.question.clone();
    };
    match consult.kind.as_str() {
        "decompose" => decompose_question(state, &task),
        "gate" => gate_question(state, &task, &consult.question),
        "title" => title_question(&task),
        "smart_route" => {
            let policy = crate::rpc::system::load_smart_route_policy(&state.db);
            let ctx = collect_smart_route_context(state, &policy, now_ms());
            smart_route_question(state, &task, &policy, &ctx).0
        }
        _ => consult.question.clone(),
    }
}

async fn run_consult(
    state: &RpcState,
    consult: &ConsultRecord,
    question: &str,
    worker: &Worker,
    model: Option<&str>,
    effort: Option<&str>,
    timeout_ms: u64,
) {
    let now = now_ms();
    let perm_mode = state
        .adapters
        .get(&worker.adapter_id)
        .ok()
        .and_then(|ad| permission_mode_for(ad.info(), "consult", Transport::Stream, None, None));

    let spawned = spawn_controller_session(
        state,
        worker,
        "consult",
        model,
        effort,
        consult_cwd(state),
        perm_mode,
        now,
    );

    let (session_id, stream_prompts) = match spawned {
        Ok(pair) => pair,
        Err(err) => {
            apply_fallback(
                state,
                consult,
                &format!("could not ask {}: {err}", worker.label),
                now_ms(),
            );
            return;
        }
    };

    let _ = state.db.write(|tx| {
        tx.execute(
            "update consults set status = 'pending', worker_id = ?, session_id = ?, started_at = ? where id = ?",
            (&worker.id, &session_id, now, &consult.id),
        )?;
        Ok(())
    });
    broadcast_consult_changed(state, &consult.id);

    let reply = ask_session(
        state,
        &worker.adapter_id,
        &session_id,
        model,
        effort,
        question,
        stream_prompts,
        timeout_ms,
    )
    .await;

    state.sessions.close_session(&session_id);
    let _ = state.db.write(|tx| {
        tx.execute(
            "update sessions set closed_at = coalesce(closed_at, ?), state = 'closed' where id = ?",
            (now_ms(), &session_id),
        )?;
        Ok(())
    });

    let done_at = now_ms();
    let Some(text) = reply else {
        if timeout_ms as i64 >= ANSWER_TIMEOUT_MS && session_spent_tokens(state, &session_id) == 0 {
            tracing::warn!(
                "consult {} on {} produced zero tokens before timing out",
                consult.kind,
                worker.label
            );
        }
        apply_fallback(state, consult, "the controller did not answer in time", done_at);
        return;
    };

    let Some(parsed) = extract_json(&text) else {
        apply_fallback(state, consult, "the reply contained no JSON object", done_at);
        return;
    };

    match apply_consult(state, consult, &parsed, done_at) {
        Ok(outcome) => {
            settle_consult(
                state,
                &consult.id,
                "answered",
                Some(&parsed),
                Some(&outcome),
                None,
                done_at,
            );
            tracing::info!(
                "consult {} answered on {}: {outcome}",
                consult.kind,
                worker.label
            );
        }
        Err(reason) => {
            apply_fallback(state, consult, &reason, done_at);
        }
    }
}

// --------------------------------------------------------------------------- pull request summary

/// Ask a controller model to summarize a pull request from commits and diff stat.
pub async fn request_pull_request_summary(
    state: &RpcState,
    commits: &str,
    diff_stat: Option<&str>,
    task_hint: Option<&str>,
    timeout_ms: u64,
) -> Option<(String, String)> {
    if commits.trim().is_empty() && diff_stat.unwrap_or("").trim().is_empty() {
        return None;
    }
    let now = now_ms();
    let choice = {
        let c = choose_controller(state, Some("title"), now);
        if c.worker.is_some() {
            c
        } else {
            choose_controller(state, None, now)
        }
    };
    let worker = choice.worker?;
    let perm_mode = state
        .adapters
        .get(&worker.adapter_id)
        .ok()
        .and_then(|ad| permission_mode_for(ad.info(), "consult", Transport::Stream, None, None));

    let (session_id, stream_prompts) = spawn_controller_session(
        state,
        &worker,
        "consult",
        choice.model.as_deref(),
        choice.effort.as_deref(),
        consult_cwd(state),
        perm_mode,
        now,
    )
    .ok()?;

    let question = pr_summary_question(commits, diff_stat, task_hint);
    let reply = ask_session(
        state,
        &worker.adapter_id,
        &session_id,
        choice.model.as_deref(),
        choice.effort.as_deref(),
        &question,
        stream_prompts,
        timeout_ms,
    )
    .await;
    state.sessions.close_session(&session_id);
    let _ = state.db.write(|tx| {
        tx.execute(
            "update sessions set closed_at = coalesce(closed_at, ?), state = 'closed' where id = ?",
            (now_ms(), &session_id),
        )?;
        Ok(())
    });

    let parsed = extract_json(&reply?)?;
    let title = parsed
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let body = parsed
        .get("body")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    Some((title, body))
}

// --------------------------------------------------------------------------- live controller chat

pub fn append_chat_message(
    state: &RpcState,
    thread_id: &str,
    role: &str,
    text: &str,
    session_id: Option<&str>,
    now: i64,
) -> Result<Value, String> {
    let id = state
        .db
        .write(|tx| {
            tx.execute(
                "insert into chat_messages (thread_id, role, text, session_id, ts) values (?, ?, ?, ?, ?)",
                (thread_id, role, text, session_id, now),
            )?;
            Ok(tx.last_insert_rowid())
        })
        .map_err(|e| e.to_string())?;

    let worker_label: Option<String> = session_id.and_then(|sid| {
        state
            .db
            .get_session(sid)
            .ok()
            .flatten()
            .and_then(|s| state.db.get_worker(&s.worker_id).ok().flatten())
            .map(|w| w.label)
    });

    let message = json!({
        "id": id,
        "threadId": thread_id,
        "role": role,
        "text": text,
        "sessionId": session_id,
        "workerLabel": worker_label,
        "ts": now,
    });
    state.broadcast(&json!({
        "type": "chat.message",
        "message": message,
    }));
    Ok(message)
}

fn active_chat_session(state: &RpcState) -> Option<(String, String, StreamPrompts)> {
    let sid: String = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from sessions
                  where purpose = 'chat' and closed_at is null
                  order by started_at desc limit 1",
            )?;
            let mut rows = stmt.query([])?;
            if let Some(r) = rows.next()? {
                Ok(Some(r.get::<_, String>(0)?))
            } else {
                Ok(None)
            }
        })
        .ok()
        .flatten()?;
    let session = state.db.get_session(&sid).ok().flatten()?;
    let live = state
        .sessions
        .sessions_for_worker(&session.worker_id)
        .into_iter()
        .any(|s| s.session_id == sid);
    if !live {
        return None;
    }
    let sp = state
        .adapters
        .get(&session.adapter_id)
        .ok()
        .map(|ad| ad.info().capabilities.stream_prompts.value)?;
    Some((sid, session.adapter_id, sp))
}

/// Send a message into the warm controller chat session (opening one in the operator's home
/// directory in prompting mode if none is live).
pub fn send_chat(state: &RpcState, text: &str, thread_id: &str) -> Result<Value, String> {
    let body = text.trim();
    if body.is_empty() {
        return Err("chat text cannot be empty".to_string());
    }
    let now = now_ms();

    let (session_id, adapter_id, stream_prompts, cold) = if let Some((sid, aid, sp)) =
        active_chat_session(state)
    {
        (sid, aid, sp, false)
    } else {
        let choice = choose_controller(state, None, now);
        let Some(worker) = choice.worker else {
            let reason = if choice.reason.is_empty() {
                "no account is designated a controller. Set one to \"controller\" or \"both\" in Workers.".to_string()
            } else {
                choice.reason
            };
            let _ = append_chat_message(state, thread_id, "human", body, None, now);
            let _ = append_chat_message(
                state,
                thread_id,
                "system",
                &format!("Nobody to ask: {reason}"),
                None,
                now,
            );
            return Ok(json!({
                "ok": false,
                "threadId": thread_id,
                "reason": reason,
            }));
        };
        match spawn_controller_session(
            state,
            &worker,
            "chat",
            choice.model.as_deref(),
            choice.effort.as_deref(),
            home_dir(),
            Some("default".to_string()),
            now,
        ) {
            Ok((sid, sp)) => {
                let _ = append_chat_message(
                    state,
                    thread_id,
                    "system",
                    &format!(
                        "Controller session opened on {}. Its tool use goes through the Approvals bar, the same as an agent's.",
                        worker.label
                    ),
                    Some(&sid),
                    now,
                );
                (sid, worker.adapter_id, sp, true)
            }
            Err(err) => {
                let _ = append_chat_message(state, thread_id, "human", body, None, now);
                let _ = append_chat_message(
                    state,
                    thread_id,
                    "system",
                    &format!("Could not open a controller session: {err}"),
                    None,
                    now,
                );
                return Ok(json!({
                    "ok": false,
                    "threadId": thread_id,
                    "reason": err,
                }));
            }
        }
    };

    let _ = append_chat_message(state, thread_id, "human", body, Some(&session_id), now);

    // Spawn a listener task per chat session (deduplicated via `RuntimeTracker` or fresh listener
    // guarded by an AtomicBool? We track live chat listeners in `RuntimeTracker`).
    if state.runtime_tracker.register_chat_listener(&session_id) {
        let listen_state = state.clone();
        let listen_sid = session_id.clone();
        let listen_thread = thread_id.to_string();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut rx = listen_state.sessions.subscribe();
                let mut buffer = String::new();
                loop {
                    let recv = tokio::time::timeout(
                        Duration::from_millis(CHAT_REPLY_TIMEOUT_MS),
                        rx.recv(),
                    )
                    .await;
                    match recv {
                        Err(_) => {
                            let flushed = buffer.trim().to_string();
                            buffer.clear();
                            if !flushed.is_empty() {
                                let _ = append_chat_message(
                                    &listen_state,
                                    &listen_thread,
                                    "controller",
                                    &flushed,
                                    Some(&listen_sid),
                                    now_ms(),
                                );
                            }
                        }
                        Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                        Ok(Err(broadcast::error::RecvError::Closed)) => break,
                        Ok(Ok(RunnerEvent::SessionStream {
                            session_id: sid,
                            event,
                        })) if sid == listen_sid => {
                            let kind = event
                                .get("kind")
                                .or_else(|| event.get("type"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if kind == "assistant_text" {
                                if let Some(chunk) = event.get("text").and_then(Value::as_str) {
                                    buffer.push_str(chunk);
                                }
                            } else if kind == "result" {
                                if let Some(rtext) = event
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.trim().is_empty())
                                {
                                    if !buffer.contains(rtext) {
                                        buffer = rtext.to_string();
                                    }
                                }
                                let flushed = buffer.trim().to_string();
                                buffer.clear();
                                if !flushed.is_empty() {
                                    let _ = append_chat_message(
                                        &listen_state,
                                        &listen_thread,
                                        "controller",
                                        &flushed,
                                        Some(&listen_sid),
                                        now_ms(),
                                    );
                                }
                                let is_err = event
                                    .get("isError")
                                    .or_else(|| event.get("is_error"))
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                if is_err {
                                    let why = event
                                        .get("terminalReason")
                                        .and_then(Value::as_str)
                                        .unwrap_or("unknown");
                                    let _ = append_chat_message(
                                        &listen_state,
                                        &listen_thread,
                                        "system",
                                        &format!("The controller's turn ended in an error ({why})."),
                                        Some(&listen_sid),
                                        now_ms(),
                                    );
                                }
                            }
                        }
                        Ok(Ok(RunnerEvent::SessionExit {
                            session_id: sid, ..
                        })) if sid == listen_sid => {
                            let flushed = buffer.trim().to_string();
                            buffer.clear();
                            if !flushed.is_empty() {
                                let _ = append_chat_message(
                                    &listen_state,
                                    &listen_thread,
                                    "controller",
                                    &flushed,
                                    Some(&listen_sid),
                                    now_ms(),
                                );
                            }
                            let _ = append_chat_message(
                                &listen_state,
                                &listen_thread,
                                "system",
                                "The controller session ended. The next message opens a new one.",
                                Some(&listen_sid),
                                now_ms(),
                            );
                            let _ = listen_state.db.write(|tx| {
                                tx.execute(
                                    "update sessions set closed_at = coalesce(closed_at, ?), state = 'closed' where id = ?",
                                    (now_ms(), &listen_sid),
                                )?;
                                Ok(())
                            });
                            break;
                        }
                        _ => continue,
                    }
                }
                listen_state.runtime_tracker.unregister_chat_listener(&listen_sid);
            });
        }
    }

    let send_state = state.clone();
    let send_sid = session_id.clone();
    let send_aid = adapter_id;
    let send_text = body.to_string();
    let send_thread = thread_id.to_string();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            if cold && stream_prompts != StreamPrompts::Once {
                tokio::time::sleep(Duration::from_millis(PROMPT_DELAY_MS)).await;
            }
            if let Err(err) =
                send_encoded_prompt(&send_state, &send_aid, &send_sid, &send_text, stream_prompts)
            {
                let _ = append_chat_message(
                    &send_state,
                    &send_thread,
                    "system",
                    &format!("Could not deliver that: {err}"),
                    Some(&send_sid),
                    now_ms(),
                );
            }
        });
    }

    Ok(json!({
        "ok": true,
        "threadId": thread_id,
        "sessionId": session_id,
    }))
}

// --------------------------------------------------------------------------- background loop

pub struct ControllerLoop {
    handle: JoinHandle<()>,
}

impl ControllerLoop {
    pub fn spawn(
        state: RpcState,
        interval: Duration,
        mut shutdown: watch::Receiver<bool>,
    ) -> Self {
        let notify = state.controller_notify.clone();
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {}
                    _ = notify.notified() => {}
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                        continue;
                    }
                }
                if *shutdown.borrow() {
                    break;
                }
                let res = drain_consults(&state).await;
                if res.answered > 0 {
                    tracing::debug!("controller loop: {} answered ({})", res.answered, res.note);
                }
            }
        });
        Self { handle }
    }

    pub async fn stop(self) {
        let _ = self.handle.await;
    }
}

// --------------------------------------------------------------------------- unit tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_json_prefers_last_fenced_object_and_falls_back_to_balanced_braces() {
        let fenced = "Here you go:\n```json\n{\"summary\":\"first\"}\n```\nActually:\n```json\n{\"summary\":\"second\"}\n```";
        assert_eq!(extract_json(fenced).unwrap()["summary"], "second");

        let bare = "Preamble {\"note\":\"with } brace inside string\",\"ok\":true} epilogue";
        let obj = extract_json(bare).unwrap();
        assert_eq!(obj["note"], "with } brace inside string");
        assert_eq!(obj["ok"], true);

        assert!(extract_json("no json here at all").is_none());
        assert!(extract_json("[1, 2, 3]").is_none());
    }

    #[test]
    fn validate_decomposition_enforces_backwards_dependencies_and_cap() {
        let ok = json!({
            "children": [
                { "title": "First", "acceptance": "tests pass", "dependsOn": [] },
                { "title": "Second", "acceptance": "builds", "dependsOn": [0], "estTokens": 120000 }
            ]
        });
        let parsed = validate_decomposition(&ok, 8).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1].depends_on, vec![0]);
        assert_eq!(parsed[1].est_tokens, Some(120_000));

        // Forward or self dependency rejected
        let cycle = json!({
            "children": [
                { "title": "A", "dependsOn": [1] },
                { "title": "B", "dependsOn": [0] }
            ]
        });
        assert!(validate_decomposition(&cycle, 8).is_err());

        // Over cap rejected
        assert!(validate_decomposition(&ok, 1).is_err());
    }

    #[test]
    fn validate_title_summary_rejects_multiline_and_overlong() {
        assert_eq!(
            validate_title_summary(&json!({ "summary": "Fix quota reset horizon" })),
            Some("Fix quota reset horizon".to_string())
        );
        assert!(validate_title_summary(&json!({ "summary": "Line 1\nLine 2" })).is_none());
        assert!(validate_title_summary(&json!({ "summary": "x".repeat(81) })).is_none());
        assert!(validate_title_summary(&json!({ "summary": "   " })).is_none());
    }

    #[test]
    fn validate_triage_gate_and_route_enforce_closed_sets() {
        let known = vec!["claude-sonnet-5-5".to_string()];
        assert!(validate_triage(&json!({ "action": "retry", "why": "flake" }), &known).is_ok());
        assert!(validate_triage(&json!({ "action": "escalate", "model": "unknown-model" }), &known).is_err());
        assert!(validate_triage(&json!({ "action": "escalate", "model": "claude-sonnet-5-5" }), &known).is_ok());
        assert!(validate_triage(&json!({ "action": "rewrite" }), &known).is_err());

        assert!(validate_gate(&json!({ "verdict": "accept", "why": "small" })).is_ok());
        assert!(validate_gate(&json!({ "verdict": "rescope" })).is_err());
        assert!(validate_gate(&json!({ "verdict": "rescope", "title": "Narrow scope" })).is_ok());
        assert!(validate_gate(&json!({ "verdict": "invent" })).is_err());

        let cands = vec![
            RouteCandidateSpec { worker_id: "w1".into(), model: Some("m1".into()), score: 0.5 },
            RouteCandidateSpec { worker_id: "w2".into(), model: Some("m2".into()), score: 0.8 },
        ];
        assert_eq!(
            validate_route(&json!({ "workerId": "w2", "why": "higher" }), &cands).unwrap().0,
            "w2"
        );
        assert!(validate_route(&json!({ "workerId": "w999" }), &cands).is_err());
        assert!(validate_route(&json!({ "workerId": "w1", "model": "m2" }), &cands).is_err());
    }

    #[test]
    fn answer_timeout_is_bounded_by_consult_window() {
        let created = 1_000_000;
        // Route has a 90s TTL; 49s in, only 41s remain.
        assert_eq!(answer_timeout_for("route", created, created + 49_000), 41_000);
        // Smart route has a 45s default TTL.
        assert_eq!(answer_timeout_for("smart_route", created, created + 10_000), 35_000);
        assert_eq!(consult_ttl_ms("smart_route"), 45_000);
        // Decompose has a 10m TTL; at t=0, capped to 4m ANSWER_TIMEOUT_MS.
        assert_eq!(answer_timeout_for("decompose", created, created), ANSWER_TIMEOUT_MS);
        // Expired returns 0.
        assert_eq!(answer_timeout_for("route", created, created + 120_000), 0);
    }

    #[test]
    fn validate_smart_route_enforces_closed_sets_and_normalizes_tiers() {
        let tiers = vec!["High".to_string(), "Med".to_string(), "Low".to_string(), "Tier:3D".to_string()];
        let features = vec!["ZDR".to_string(), "Audio".to_string()];

        let ok = validate_smart_route(
            &json!({
                "tier": "tier:med",
                "featureTags": ["audio"],
                "delegationTiers": ["tier:low"],
                "why": "Ongoing orchestration task."
            }),
            &tiers,
            &features,
        )
        .unwrap();
        assert_eq!(ok.tier, "Med");
        assert_eq!(ok.feature_tags, vec!["Audio"]);
        assert_eq!(ok.delegation_tiers, vec!["Low"]);
        assert_eq!(ok.why, "Ongoing orchestration task.");

        let custom = validate_smart_route(
            &json!({ "tier": "tier:3d", "why": "3D mesh work" }),
            &tiers,
            &features,
        )
        .unwrap();
        assert_eq!(custom.tier, "Tier:3D");
        assert!(custom.feature_tags.is_empty());
        assert!(custom.delegation_tiers.is_empty());

        // Hallucinated tier rejected
        assert!(validate_smart_route(&json!({ "tier": "Ultra" }), &tiers, &features).is_err());
        // Hallucinated feature tag rejected
        assert!(validate_smart_route(
            &json!({ "tier": "Low", "featureTags": ["Vision"] }),
            &tiers,
            &features
        )
        .is_err());
        // Hallucinated delegation tier rejected
        assert!(validate_smart_route(
            &json!({ "tier": "High", "delegationTiers": ["Tiny"] }),
            &tiers,
            &features
        )
        .is_err());
        // Missing tier rejected
        assert!(validate_smart_route(&json!({ "why": "forgot tier" }), &tiers, &features).is_err());
    }
}
