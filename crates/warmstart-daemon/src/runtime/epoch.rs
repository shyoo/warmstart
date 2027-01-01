//! Epoch rollout policy resolution, deterministic brief assembly, hybrid graceful wrap-up,
//! and turn-boundary / pre-dispatch rollover orchestration.
//!
//! Invariants:
//! - Never branches on adapter IDs; reads `AdapterCapabilities` and `CostModel` data only.
//! - Never inlines cache-TTL or pricing arithmetic; asks `warmstart_cost::CostModel`.
//! - Anti-loop guard: records `task_epochs.status = 'rolling_out'` and `rollout_requested_at`
//!   before sending a graceful wrap-up prompt, bounds it to [`EPOCH_WRAPUP_TIMEOUT_MS`], and
//!   falls back immediately to a zero-token Daemon Brief without retrying.
//! - No direct `rusqlite` imports; all DB access flows through `state.db.read`/`write` and
//!   `warmstart_workflow`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_adapters::capabilities::StreamPrompts;
use warmstart_adapters::{DecodeOptions, Transport};
use warmstart_db::{NewSession, NewTaskEpoch, Project, Session, Task, TaskEpoch};
use warmstart_protocol::TaskStatus;
use warmstart_runner::{OutputFraming, StreamSpawnSpec};
use warmstart_workflow::lifecycle::{admit, set_status, StatusExtra};

use super::prompt_dispatch::{permission_mode_for, resolve_attachment_path};
use super::turn_handler::TurnOutcome;
use super::{PendingEpochWrapup, RuntimeTracker};
use crate::performance::now_ms;
use crate::rpc::tasks::task_to_json;
use crate::rpc::RpcState;

pub const DEFAULT_EPOCH_THRESHOLD_TOKENS: u64 = 500_000;
pub const DEFAULT_EPOCH_THRESHOLD_PCT: f64 = 0.65;
pub const DEFAULT_EPOCH_ROLLOUT_MODE: &str = "conversations";
pub const DEFAULT_EPOCH_ROLLOUT_ON_VENDOR_COMPACT: bool = true;
pub const DEFAULT_EPOCH_BRIEF_MODE: EpochBriefMode = EpochBriefMode::Hybrid;
pub const EPOCH_WRAPUP_TIMEOUT_MS: i64 = 90_000;
pub const MIN_CACHE_WARM_HEADROOM_MS: i64 = 15_000;
pub const MIN_THRESHOLD_TOKENS: u64 = 50_000;
pub const MAX_THRESHOLD_TOKENS: u64 = 2_000_000;
pub const MIN_THRESHOLD_PCT: f64 = 0.25;
pub const MAX_THRESHOLD_PCT: f64 = 0.95;
const MAX_BRIEF_CHARS: usize = 12_000;
const MAX_TASK_OBJECTIVE_CHARS: usize = 1_600;
const MAX_RECAP_ITEM_CHARS: usize = 1_200;
const MAX_RECAP_MESSAGES: usize = 6;
const MAX_SNAPSHOT_CHILDREN: usize = 25;
const MAX_SNAPSHOT_COMMITS: usize = 10;
const MAX_SNAPSHOT_BRANCH_COMMITS: usize = 8;
const MAX_SNAPSHOT_DIRTY_FILES: usize = 15;
const MAX_SNAPSHOT_RUNS: usize = 6;

/// Unified context strategy for a task (`Q4:A`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EpochStrategy {
    Epoch,
    Compact,
    Off,
}

impl EpochStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Epoch => "epoch",
            Self::Compact => "compact",
            Self::Off => "off",
        }
    }
}

/// How Epoch N+1's brief is produced when rolling over (`Q1:A`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EpochBriefMode {
    Hybrid,
    Daemon,
}

impl EpochBriefMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hybrid => "hybrid",
            Self::Daemon => "daemon",
        }
    }
}

/// Per-task epoch policy override persisted in `tasks.epoch_policy_json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskEpochPolicyPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollout_on_vendor_compact: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brief_mode: Option<EpochBriefMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// Resolved effective epoch policy returned in `task.get` and consumed by rollout triggers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedEpochPolicy {
    pub strategy: EpochStrategy,
    pub strategy_source: String,
    pub threshold_tokens: u64,
    pub threshold_pct: f64,
    pub effective_threshold_tokens: u64,
    pub context_window: Option<u64>,
    pub threshold_basis: String,
    pub rollout_on_vendor_compact: bool,
    pub brief_mode: EpochBriefMode,
    pub instructions: String,
    pub instructions_source: String,
}

/// Trigger decision evaluated at turn end or pre-dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloutDecision {
    pub trigger: String,
    pub trigger_context_tokens: Option<i64>,
    pub threshold_tokens: u64,
}

/// Result of the pre-dispatch epoch gate inside `prompt_dispatch`.
#[allow(clippy::large_enum_variant)] // Proceed is the common path and carries the epoch by value.
pub enum PreDispatchRollout {
    Proceed(TaskEpoch),
    Hold(String),
}

pub fn fmt_tokens_short(n: u64) -> String {
    if n >= 1_000_000 {
        let m = n as f64 / 1_000_000.0;
        if (m.fract()).abs() < 0.01 {
            format!("{:.0}M", m)
        } else {
            format!("{:.1}M", m)
        }
    } else if n >= 1_000 {
        format!("{}k", (n as f64 / 1_000.0).round() as u64)
    } else {
        n.to_string()
    }
}

pub fn clamp_threshold_tokens(v: u64) -> u64 {
    v.clamp(MIN_THRESHOLD_TOKENS, MAX_THRESHOLD_TOKENS)
}

pub fn clamp_threshold_pct(v: f64) -> f64 {
    if v.is_finite() {
        v.clamp(MIN_THRESHOLD_PCT, MAX_THRESHOLD_PCT)
    } else {
        DEFAULT_EPOCH_THRESHOLD_PCT
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

/// Truncate text at a readable boundary without leaving unclosed inline backticks or fenced code blocks.
fn truncate_markdown_safe(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let limit = max_chars.saturating_sub(1);
    let mut slice: String = text.chars().take(limit).collect();

    // Prefer trimming back to a clean boundary in the trailing 25% of the slice.
    let min_char_idx = (limit * 3) / 4;
    let min_byte = slice
        .char_indices()
        .nth(min_char_idx)
        .map(|(i, _)| i)
        .unwrap_or(0);
    let tail = &slice[min_byte..];
    let cut_offset = tail
        .rfind('\n')
        .map(|i| min_byte + i)
        .or_else(|| {
            tail.rfind(". ")
                .or_else(|| tail.rfind("! "))
                .or_else(|| tail.rfind("? "))
                .map(|i| min_byte + i + 1)
        })
        .or_else(|| tail.rfind([' ', '\t']).map(|i| min_byte + i));
    if let Some(byte_idx) = cut_offset {
        slice.truncate(byte_idx);
    }
    let trimmed_end = slice.trim_end_matches([' ', '\t']).len();
    slice.truncate(trimmed_end);

    // Track fenced code blocks so we never leave one dangling open.
    let mut open_fence: Option<&'static str> = None;
    for line in slice.lines() {
        let t = line.trim_start();
        if let Some(marker) = open_fence {
            if t.starts_with(marker) {
                open_fence = None;
            }
        } else if t.starts_with("```") {
            open_fence = Some("```");
        } else if t.starts_with("~~~") {
            open_fence = Some("~~~");
        }
    }

    if open_fence.is_none() {
        // Avoid leaving an unclosed inline backtick on the final line (e.g. `` `tauri-s… ``).
        let last_line_start = slice.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let last_line = &slice[last_line_start..];
        if last_line.chars().filter(|&c| c == '`').count() % 2 == 1 {
            if let Some(rel_tick) = last_line.rfind('`') {
                slice.truncate(last_line_start + rel_tick);
                let trimmed = slice.trim_end_matches([' ', '\t']).len();
                slice.truncate(trimmed);
            }
        }
    }

    if let Some(marker) = open_fence {
        format!("{slice}…\n{marker}")
    } else {
        format!("{slice}…")
    }
}

/// Demote embedded ATX headings (`#`–`######`) so quoted agent prose never collides with Epoch Brief sections.
fn demote_markdown_headings(text: &str) -> String {
    text.lines()
        .map(|line| {
            let trimmed = line.trim_start();
            let hashes = trimmed.chars().take_while(|&c| c == '#').count();
            if (1..=6).contains(&hashes) {
                let after = &trimmed[hashes..];
                if let Some(rest) = after.strip_prefix(' ').or_else(|| after.strip_prefix('\t')) {
                    let heading = rest.trim();
                    if !heading.is_empty() {
                        return format!("**{heading}**");
                    }
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Format a prior delivered message safely for `## Prior Thread Context`.
/// Multi-line messages render as a blockquote so embedded lists/fences stay contained.
fn format_recap_message(role: &str, text: &str, max_chars: usize) -> String {
    let clipped = truncate_markdown_safe(text.trim(), max_chars);
    let body = demote_markdown_headings(&clipped);
    if !body.contains('\n') {
        format!("- **[{role}]** {body}")
    } else {
        let mut lines = vec![format!("**[{role}]**")];
        for line in body.lines() {
            if line.trim().is_empty() {
                lines.push(">".to_string());
            } else {
                lines.push(format!("> {line}"));
            }
        }
        lines.join("\n")
    }
}

fn project_landing_target_for_snapshot(task: &Task, project: Option<&Project>) -> String {
    if let Some(t) = task
        .landing_target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return t.to_string();
    }
    if let Some(t) = project
        .and_then(|p| serde_json::from_str::<Value>(&p.config_json).ok())
        .and_then(|v| {
            v.get("landing")
                .and_then(|l| l.get("target"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
    {
        return t;
    }
    "main".to_string()
}

/// Zero-token, strictly read-only summary of VCS workspace state and recent prior runs.
fn build_workspace_state_section(
    state: &RpcState,
    task: &Task,
    project: Option<&Project>,
    workspace_path: &Path,
) -> Option<String> {
    let mut lines = Vec::new();

    if let Some(proj) = project {
        if matches!(proj.vcs.as_str(), "git" | "jj") && workspace_path.is_dir() {
            use warmstart_vcs::{GitBackend, JjBackend, VcsBackend};
            let target = project_landing_target_for_snapshot(task, Some(proj));
            let branch = if proj.vcs == "jj" {
                JjBackend.current_branch(workspace_path).ok().flatten()
            } else {
                GitBackend.current_branch(workspace_path).ok().flatten()
            }
            .or_else(|| task.branch.clone().filter(|s| !s.trim().is_empty()));
            if let Some(ref b) = branch {
                lines.push(format!("- Branch: `{b}` (target `{target}`)"));
            }

            let unlanded = warmstart_vcs::recent_branch_commits(
                workspace_path,
                Some(&target),
                MAX_SNAPSHOT_BRANCH_COMMITS,
            )
            .unwrap_or_default();
            if !unlanded.is_empty() {
                lines.push("- Unlanded commits on branch:".to_string());
                for c in unlanded {
                    lines.push(format!(
                        "  - `{}` {}",
                        c.short_sha,
                        truncate_markdown_safe(&c.subject, 120)
                    ));
                }
            }

            let changes_res = if proj.vcs == "jj" {
                JjBackend.changes(workspace_path)
            } else {
                GitBackend.changes(workspace_path)
            };
            if let Ok(changes) = changes_res {
                let dirty_count = changes.dirty_files.len();
                let untracked_count = changes.untracked_files.len();
                if dirty_count == 0 && untracked_count == 0 {
                    if branch.is_some() {
                        lines.push("- Working tree: clean".to_string());
                    }
                } else {
                    if dirty_count > 0 {
                        let shown: Vec<String> = changes
                            .dirty_files
                            .iter()
                            .take(MAX_SNAPSHOT_DIRTY_FILES)
                            .map(|p| format!("`{}`", p.display()))
                            .collect();
                        let extra = if dirty_count > MAX_SNAPSHOT_DIRTY_FILES {
                            format!(" (… and {} more)", dirty_count - MAX_SNAPSHOT_DIRTY_FILES)
                        } else {
                            String::new()
                        };
                        lines.push(format!(
                            "- Modified files ({dirty_count}): {}{extra}",
                            shown.join(", ")
                        ));
                    }
                    if untracked_count > 0 {
                        let shown: Vec<String> = changes
                            .untracked_files
                            .iter()
                            .take(MAX_SNAPSHOT_DIRTY_FILES)
                            .map(|p| format!("`{}`", p.display()))
                            .collect();
                        let extra = if untracked_count > MAX_SNAPSHOT_DIRTY_FILES {
                            format!(
                                " (… and {} more)",
                                untracked_count - MAX_SNAPSHOT_DIRTY_FILES
                            )
                        } else {
                            String::new()
                        };
                        lines.push(format!(
                            "- Untracked files ({untracked_count}): {}{extra}",
                            shown.join(", ")
                        ));
                    }
                }
            }
        }
    }

    struct RunSummaryRow {
        id: String,
        outcome: Option<String>,
        note: Option<String>,
        activity_json: Option<String>,
    }
    let runs: Vec<RunSummaryRow> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, outcome, note, activity_json
                   from runs
                  where task_id = ?
                  order by started_at asc",
            )?;
            let mut rows = stmt.query((&task.id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(RunSummaryRow {
                    id: r.get(0)?,
                    outcome: r.get(1)?,
                    note: r.get(2)?,
                    activity_json: r.get(3)?,
                });
            }
            Ok(out)
        })
        .unwrap_or_default();
    if !runs.is_empty() {
        let total = runs.len();
        let skip = total.saturating_sub(MAX_SNAPSHOT_RUNS);
        if skip > 0 {
            lines.push(format!("- _({skip} earlier run(s) omitted)_"));
        }
        for run in runs.into_iter().skip(skip) {
            let RunSummaryRow {
                id,
                outcome,
                note,
                activity_json,
            } = run;
            let short_id: String = id.chars().take(8).collect();
            let out_label = outcome.as_deref().unwrap_or("open");
            if let Some(n) = note.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                lines.push(format!(
                    "- Run `{short_id}` ({out_label}): {}",
                    truncate_markdown_safe(n, 300)
                ));
            } else if let Some(act_raw) = activity_json.as_deref() {
                let items: Vec<String> = serde_json::from_str::<Vec<Value>>(act_raw)
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|v| {
                        v.get("text")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| truncate_markdown_safe(s, 160))
                    })
                    .collect();
                if items.is_empty() {
                    lines.push(format!("- Run `{short_id}` ({out_label})"));
                } else {
                    let act_skip = items.len().saturating_sub(3);
                    let tail = items[act_skip..].join("; ");
                    lines.push(format!(
                        "- Run `{short_id}` ({out_label}) — recent activity: {tail}"
                    ));
                }
            } else {
                lines.push(format!("- Run `{short_id}` ({out_label})"));
            }
        }
    }

    if lines.is_empty() {
        None
    } else {
        Some(format!("## Workspace & Run State\n{}", lines.join("\n")))
    }
}

pub fn epoch_to_json(e: &TaskEpoch) -> Value {
    json!({
        "id": e.id,
        "taskId": e.task_id,
        "epochNum": e.epoch_num,
        "status": e.status,
        "sessionId": e.session_id,
        "trigger": e.trigger,
        "triggerContextTokens": e.trigger_context_tokens,
        "thresholdTokens": e.threshold_tokens,
        "handoffBrief": e.handoff_brief,
        "handoffSource": e.handoff_source,
        "rolloutRequestedAt": e.rollout_requested_at,
        "startedAt": e.started_at,
        "endedAt": e.ended_at,
    })
}

pub fn sanitize_task_epoch_policy_patch(raw: &Value) -> Result<Option<TaskEpochPolicyPatch>, String> {
    if raw.is_null() {
        return Ok(None);
    }
    let obj = raw
        .as_object()
        .ok_or_else(|| "epoch policy must be an object or null".to_string())?;
    let mut patch = TaskEpochPolicyPatch::default();
    if let Some(s) = obj.get("strategy") {
        if !s.is_null() {
            let v = s
                .as_str()
                .ok_or_else(|| "strategy must be a string".to_string())?
                .trim()
                .to_ascii_lowercase();
            if !matches!(v.as_str(), "inherit" | "epoch" | "compact" | "off") {
                return Err(format!("invalid epoch strategy '{v}'"));
            }
            if v != "inherit" {
                patch.strategy = Some(v);
            }
        }
    }
    if let Some(t) = obj.get("thresholdTokens") {
        if let Some(n) = t.as_u64() {
            patch.threshold_tokens = Some(clamp_threshold_tokens(n));
        } else if !t.is_null() {
            return Err("thresholdTokens must be a positive integer".to_string());
        }
    }
    if let Some(p) = obj.get("thresholdPct") {
        if let Some(f) = p.as_f64() {
            patch.threshold_pct = Some(clamp_threshold_pct(f));
        } else if !p.is_null() {
            return Err("thresholdPct must be a number".to_string());
        }
    }
    if let Some(b) = obj.get("rolloutOnVendorCompact") {
        if let Some(v) = b.as_bool() {
            patch.rollout_on_vendor_compact = Some(v);
        } else if !b.is_null() {
            return Err("rolloutOnVendorCompact must be a boolean".to_string());
        }
    }
    if let Some(m) = obj.get("briefMode") {
        if !m.is_null() {
            let v = m
                .as_str()
                .ok_or_else(|| "briefMode must be a string".to_string())?
                .trim()
                .to_ascii_lowercase();
            match v.as_str() {
                "hybrid" => patch.brief_mode = Some(EpochBriefMode::Hybrid),
                "daemon" => patch.brief_mode = Some(EpochBriefMode::Daemon),
                _ => return Err(format!("invalid briefMode '{v}'")),
            }
        }
    }
    if let Some(inst) = obj.get("instructions") {
        if let Some(s) = inst.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                patch.instructions = Some(trimmed.to_string());
            }
        } else if !inst.is_null() {
            return Err("instructions must be a string".to_string());
        }
    }

    let empty = patch.strategy.is_none()
        && patch.threshold_tokens.is_none()
        && patch.threshold_pct.is_none()
        && patch.rollout_on_vendor_compact.is_none()
        && patch.brief_mode.is_none()
        && patch.instructions.is_none();
    if empty {
        Ok(None)
    } else {
        Ok(Some(patch))
    }
}

pub fn sanitize_project_epoch_policy(raw: &Value) -> Result<Option<Value>, String> {
    if raw.is_null() {
        return Ok(None);
    }
    let obj = raw
        .as_object()
        .ok_or_else(|| "session.epoch must be an object or null".to_string())?;
    let mut out = serde_json::Map::new();
    if let Some(m) = obj.get("mode").and_then(Value::as_str) {
        let v = m.trim().to_ascii_lowercase();
        if v != "inherit" {
            if !matches!(v.as_str(), "conversations" | "epoch" | "compact" | "off") {
                return Err(format!("invalid project epoch mode '{v}'"));
            }
            out.insert("mode".to_string(), json!(v));
        }
    }
    if let Some(n) = obj.get("thresholdTokens").and_then(Value::as_u64) {
        out.insert("thresholdTokens".to_string(), json!(clamp_threshold_tokens(n)));
    }
    if let Some(f) = obj.get("thresholdPct").and_then(Value::as_f64) {
        out.insert("thresholdPct".to_string(), json!(clamp_threshold_pct(f)));
    }
    if let Some(b) = obj.get("rolloutOnVendorCompact").and_then(Value::as_bool) {
        out.insert("rolloutOnVendorCompact".to_string(), json!(b));
    }
    if let Some(m) = obj.get("briefMode").and_then(Value::as_str) {
        let v = m.trim().to_ascii_lowercase();
        if !matches!(v.as_str(), "hybrid" | "daemon") {
            return Err(format!("invalid project briefMode '{v}'"));
        }
        out.insert("briefMode".to_string(), json!(v));
    }
    if let Some(inst) = obj.get("instructions").and_then(Value::as_str) {
        let trimmed = inst.trim();
        if !trimmed.is_empty() {
            out.insert("instructions".to_string(), json!(trimmed));
        }
    }
    if out.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Value::Object(out)))
    }
}

fn parse_brief_mode(raw: &str) -> Option<EpochBriefMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hybrid" => Some(EpochBriefMode::Hybrid),
        "daemon" => Some(EpochBriefMode::Daemon),
        _ => None,
    }
}

fn parse_strategy(raw: &str) -> Option<EpochStrategy> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "epoch" => Some(EpochStrategy::Epoch),
        "compact" => Some(EpochStrategy::Compact),
        "off" => Some(EpochStrategy::Off),
        _ => None,
    }
}

/// Resolve the model context window for `task` via `CostModelCatalog`.
/// Returns `None` when unknown — never invents a denominator.
pub fn resolve_context_window(state: &RpcState, task: &Task) -> Option<u64> {
    let latest_sess: Option<(String, Option<String>)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select s.adapter_id, s.model
                   from runs r
                   join sessions s on s.id = r.session_id
                  where r.task_id = ?
                  order by r.started_at desc
                  limit 1",
            )?;
            let mut rows = stmt.query((&task.id,))?;
            match rows.next()? {
                Some(r) => Ok(Some((r.get(0)?, r.get(1)?))),
                None => Ok(None),
            }
        })
        .ok()
        .flatten();

    let (adapter_id, model) = if let Some((aid, Some(m))) = latest_sess {
        (aid, m)
    } else {
        let constraints: Value =
            serde_json::from_str(&task.constraints_json).unwrap_or_else(|_| json!({}));
        let worker_id = constraints
            .get("workerId")
            .and_then(Value::as_str)
            .or(task.assignee.as_deref());
        let worker = worker_id.and_then(|wid| state.db.get_worker(wid).ok().flatten());
        let aid = worker
            .as_ref()
            .map(|w| w.adapter_id.clone())
            .or_else(|| latest_sess.map(|(a, _)| a))?;
        let m = constraints
            .get("model")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| worker.and_then(|w| w.default_model))?;
        (aid, m)
    };

    let ad = state.adapters.get(&adapter_id).ok()?;
    let cm = state.cost_models.get(&ad.info().policy.cost_model_id)?;
    cm.model_spec(&model).and_then(|s| s.context_window)
}

pub fn effective_threshold_tokens(
    threshold_tokens: u64,
    threshold_pct: f64,
    context_window: Option<u64>,
) -> (u64, String) {
    let clamped_tok = clamp_threshold_tokens(threshold_tokens);
    let clamped_pct = clamp_threshold_pct(threshold_pct);
    match context_window {
        Some(window) if window > 0 => {
            let pct_cap = ((window as f64) * clamped_pct).floor() as u64;
            let eff = clamped_tok.min(pct_cap).max(10_000);
            let pct_int = (clamped_pct * 100.0).round() as u64;
            (
                eff,
                format!(
                    "min({}, {}% of {}) = {}",
                    fmt_tokens_short(clamped_tok),
                    pct_int,
                    fmt_tokens_short(window),
                    fmt_tokens_short(eff)
                ),
            )
        }
        _ => (
            clamped_tok,
            format!(
                "{} (model context window unknown)",
                fmt_tokens_short(clamped_tok)
            ),
        ),
    }
}

fn resolve_policy_inner(
    state: &RpcState,
    task: &Task,
    include_task_tier: bool,
) -> ResolvedEpochPolicy {
    let fleet = crate::rpc::system::load_all_settings(state).unwrap_or_else(|_| json!({}));
    let project_cfg: Value = task
        .project_id
        .as_deref()
        .and_then(|pid| state.db.get_project(pid).ok().flatten())
        .and_then(|p| serde_json::from_str(&p.config_json).ok())
        .unwrap_or_else(|| json!({}));
    let proj_epoch = project_cfg
        .get("session")
        .and_then(|s| s.get("epoch"))
        .and_then(Value::as_object);
    let task_patch: Option<TaskEpochPolicyPatch> = if include_task_tier {
        task.epoch_policy_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
    } else {
        None
    };

    let fleet_auto_compact = fleet
        .get("autoCompact")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let fleet_mode = fleet
        .get("epochRolloutMode")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_EPOCH_ROLLOUT_MODE);
    let fleet_tokens = fleet
        .get("epochThresholdTokens")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_EPOCH_THRESHOLD_TOKENS);
    let fleet_pct = fleet
        .get("epochThresholdPct")
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_EPOCH_THRESHOLD_PCT);
    let fleet_on_compact = fleet
        .get("epochRolloutOnVendorCompact")
        .and_then(Value::as_bool)
        .unwrap_or(DEFAULT_EPOCH_ROLLOUT_ON_VENDOR_COMPACT);
    let fleet_brief = fleet
        .get("epochBriefMode")
        .and_then(Value::as_str)
        .and_then(parse_brief_mode)
        .unwrap_or(DEFAULT_EPOCH_BRIEF_MODE);
    let fleet_instructions = fleet
        .get("epochInstructions")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");

    let is_conversation = task.kind == "conversation";
    let (strategy, strategy_source) = if let Some(s) = task_patch
        .as_ref()
        .and_then(|p| p.strategy.as_deref())
        .and_then(parse_strategy)
    {
        (s, "task".to_string())
    } else if include_task_tier && task.auto_compact == "on" {
        (EpochStrategy::Compact, "task".to_string())
    } else if include_task_tier && task.auto_compact == "off" {
        (EpochStrategy::Off, "task".to_string())
    } else if let Some(pm) = proj_epoch
        .and_then(|p| p.get("mode"))
        .and_then(Value::as_str)
    {
        match pm {
            "epoch" => (EpochStrategy::Epoch, "project".to_string()),
            "compact" => (EpochStrategy::Compact, "project".to_string()),
            "off" => (EpochStrategy::Off, "project".to_string()),
            "conversations" => {
                if is_conversation {
                    (EpochStrategy::Epoch, "project".to_string())
                } else if fleet_auto_compact {
                    (EpochStrategy::Compact, "fleet".to_string())
                } else {
                    (EpochStrategy::Off, "fleet".to_string())
                }
            }
            _ => {
                if fleet_mode == "all" || (fleet_mode == "conversations" && is_conversation) {
                    (EpochStrategy::Epoch, "fleet".to_string())
                } else if fleet_auto_compact {
                    (EpochStrategy::Compact, "fleet".to_string())
                } else {
                    (EpochStrategy::Off, "fleet".to_string())
                }
            }
        }
    } else if fleet_mode == "all" || (fleet_mode == "conversations" && is_conversation) {
        (EpochStrategy::Epoch, "fleet".to_string())
    } else if fleet_auto_compact {
        (EpochStrategy::Compact, "fleet".to_string())
    } else {
        (EpochStrategy::Off, "fleet".to_string())
    };

    let threshold_tokens = clamp_threshold_tokens(
        task_patch
            .as_ref()
            .and_then(|p| p.threshold_tokens)
            .or_else(|| {
                proj_epoch
                    .and_then(|p| p.get("thresholdTokens"))
                    .and_then(Value::as_u64)
            })
            .unwrap_or(fleet_tokens),
    );
    let threshold_pct = clamp_threshold_pct(
        task_patch
            .as_ref()
            .and_then(|p| p.threshold_pct)
            .or_else(|| {
                proj_epoch
                    .and_then(|p| p.get("thresholdPct"))
                    .and_then(Value::as_f64)
            })
            .unwrap_or(fleet_pct),
    );
    let rollout_on_vendor_compact = task_patch
        .as_ref()
        .and_then(|p| p.rollout_on_vendor_compact)
        .or_else(|| {
            proj_epoch
                .and_then(|p| p.get("rolloutOnVendorCompact"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(fleet_on_compact);
    let brief_mode = task_patch
        .as_ref()
        .and_then(|p| p.brief_mode)
        .or_else(|| {
            proj_epoch
                .and_then(|p| p.get("briefMode"))
                .and_then(Value::as_str)
                .and_then(parse_brief_mode)
        })
        .unwrap_or(fleet_brief);

    let (instructions, instructions_source) = if let Some(inst) = task_patch
        .as_ref()
        .and_then(|p| p.instructions.as_deref())
        .filter(|s| !s.trim().is_empty())
    {
        (inst.trim().to_string(), "task".to_string())
    } else if let Some(inst) = proj_epoch
        .and_then(|p| p.get("instructions"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        (inst.to_string(), "project".to_string())
    } else if !fleet_instructions.is_empty() {
        (fleet_instructions.to_string(), "fleet".to_string())
    } else {
        (String::new(), "none".to_string())
    };

    let context_window = resolve_context_window(state, task);
    let (effective_threshold_tokens, threshold_basis) =
        effective_threshold_tokens(threshold_tokens, threshold_pct, context_window);

    ResolvedEpochPolicy {
        strategy,
        strategy_source,
        threshold_tokens,
        threshold_pct,
        effective_threshold_tokens,
        context_window,
        threshold_basis,
        rollout_on_vendor_compact,
        brief_mode,
        instructions,
        instructions_source,
    }
}

pub fn resolve_epoch_policy(state: &RpcState, task: &Task) -> ResolvedEpochPolicy {
    resolve_policy_inner(state, task, true)
}

pub fn resolve_inherited_epoch_policy(state: &RpcState, task: &Task) -> ResolvedEpochPolicy {
    resolve_policy_inner(state, task, false)
}

/// Ensure the task has an active (or rolling_out) Epoch row. Lazily creates Epoch 1 and backfills
/// any existing `runs` rows whose `epoch_id` is null.
pub fn ensure_active_epoch(state: &RpcState, task_id: &str, now: i64) -> Result<TaskEpoch, String> {
    if let Some(existing) = state
        .db
        .active_task_epoch(task_id)
        .map_err(|e| e.to_string())?
    {
        return Ok(existing);
    }

    let task = state
        .db
        .get_task(task_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("task '{task_id}' not found"))?;
    let next_num = state
        .db
        .latest_task_epoch(task_id)
        .map_err(|e| e.to_string())?
        .map(|e| e.epoch_num + 1)
        .unwrap_or(1);
    let epoch_id = format!("ep-{}", Uuid::new_v4().simple());
    let started_at = if next_num == 1 { task.created_at } else { now };
    let created = state
        .db
        .insert_task_epoch(&NewTaskEpoch {
            id: epoch_id.clone(),
            task_id: task_id.to_string(),
            epoch_num: next_num,
            status: "active".to_string(),
            trigger: "initial".to_string(),
            started_at,
        })
        .map_err(|e| e.to_string())?;
    if next_num == 1 {
        let _ = state.db.write(|tx| {
            tx.execute(
                "update runs set epoch_id = ? where task_id = ? and epoch_id is null",
                (&epoch_id, task_id),
            )?;
            Ok(())
        });
    }
    Ok(created)
}

pub fn epoch_run_count(state: &RpcState, task_id: &str, epoch_id: &str) -> i64 {
    state
        .db
        .read(|conn| {
            conn.query_row(
                "select count(*) from runs where task_id = ? and epoch_id = ?",
                (task_id, epoch_id),
                |r| r.get::<_, i64>(0),
            )
            .map_err(Into::into)
        })
        .unwrap_or(0)
}

pub fn latest_epoch_session(state: &RpcState, task_id: &str, epoch_id: &str) -> Option<Session> {
    let sid: Option<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select session_id from runs
                  where task_id = ? and epoch_id = ? and session_id is not null
                  order by started_at desc
                  limit 1",
            )?;
            let mut rows = stmt.query((task_id, epoch_id))?;
            match rows.next()? {
                Some(r) => Ok(r.get(0)?),
                None => Ok(None),
            }
        })
        .ok()
        .flatten();
    sid.and_then(|id| state.db.get_session(&id).ok().flatten())
}

pub fn is_cache_warm(session: &Session, now: i64) -> bool {
    session
        .cache_expires_at
        .is_some_and(|exp| exp > now.saturating_add(MIN_CACHE_WARM_HEADROOM_MS))
}

fn has_unhandled_compact_in_epoch(state: &RpcState, task_id: &str, epoch: &TaskEpoch) -> bool {
    state
        .db
        .read(|conn| {
            let count: i64 = conn.query_row(
                "select count(*) from compactions c
                   join runs r on r.session_id = c.session_id
                  where r.task_id = ? and r.epoch_id = ? and c.ts >= ?",
                (task_id, &epoch.id, epoch.started_at),
                |r| r.get(0),
            )?;
            Ok(count > 0)
        })
        .unwrap_or(false)
}

pub fn should_auto_rollout(
    state: &RpcState,
    tracker: &RuntimeTracker,
    task: &Task,
    epoch: &TaskEpoch,
    session: Option<&Session>,
    vendor_compact_seen: bool,
    now: i64,
) -> Option<RolloutDecision> {
    let _ = now;
    let policy = resolve_epoch_policy(state, task);
    if policy.strategy != EpochStrategy::Epoch {
        return None;
    }
    // Anti-loop guard: never double-trigger while rolling out or wrap-up is in flight.
    if epoch.status == "rolling_out" || tracker.has_pending_epoch_wrapup_for_task(&task.id) {
        return None;
    }
    let ctx_tokens = session.and_then(|s| s.context_tokens);
    let runs_in_epoch = epoch_run_count(state, &task.id, &epoch.id);
    if runs_in_epoch == 0 && ctx_tokens.unwrap_or(0) == 0 {
        return None;
    }

    if policy.rollout_on_vendor_compact && vendor_compact_seen {
        return Some(RolloutDecision {
            trigger: "vendor_compact".to_string(),
            trigger_context_tokens: ctx_tokens,
            threshold_tokens: policy.effective_threshold_tokens,
        });
    }

    if let Some(ctx) = ctx_tokens {
        if ctx >= 0 && (ctx as u64) >= policy.effective_threshold_tokens {
            return Some(RolloutDecision {
                trigger: "threshold".to_string(),
                trigger_context_tokens: Some(ctx),
                threshold_tokens: policy.effective_threshold_tokens,
            });
        }
    }

    None
}

/// Zero-token deterministic snapshot of live orchestration state (children, delegations, commits,
/// brief alarms, open questions, and dependencies).
pub fn build_live_orchestration_snapshot(state: &RpcState, task: &Task) -> String {
    let mut sections = Vec::new();

    // 1. Children & delegated tasks.
    let mut child_ids: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from tasks where parent_task_id = ? and deleted_at is null order by seq asc",
            )?;
            let mut rows = stmt.query((&task.id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .unwrap_or_default();
    let delegated_blobs: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select child_ids_json from delegations where task_id = ?")?;
            let mut rows = stmt.query((&task.id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .unwrap_or_default();
    let mut seen: HashSet<String> = child_ids.iter().cloned().collect();
    for blob in delegated_blobs {
        if let Ok(arr) = serde_json::from_str::<Vec<String>>(&blob) {
            for cid in arr {
                if seen.insert(cid.clone()) {
                    child_ids.push(cid);
                }
            }
        }
    }
    if !child_ids.is_empty() {
        let mut child_tasks: Vec<Task> = child_ids
            .iter()
            .filter_map(|id| state.db.get_task(id).ok().flatten())
            .filter(|t| t.deleted_at.is_none())
            .collect();
        child_tasks.sort_by_key(|t| {
            let is_open = !matches!(t.status.as_str(), "completed" | "cancelled");
            (!is_open, t.seq)
        });
        let total = child_tasks.len();
        let mut lines = vec!["### Children & Delegations".to_string()];
        for c in child_tasks.iter().take(MAX_SNAPSHOT_CHILDREN) {
            let mut extra = Vec::new();
            if let Some(b) = c.branch.as_deref().filter(|s| !s.is_empty()) {
                extra.push(format!("branch `{b}`"));
            }
            if let Some(hr) = c.hold_reason.as_deref().filter(|s| !s.trim().is_empty()) {
                extra.push(truncate_chars(hr.trim(), 120));
            }
            let suffix = if extra.is_empty() {
                String::new()
            } else {
                format!(" — {}", extra.join("; "))
            };
            lines.push(format!(
                "- t{} [{}] {}{}",
                c.seq,
                c.status,
                truncate_chars(&c.title, 100),
                suffix
            ));
        }
        if total > MAX_SNAPSHOT_CHILDREN {
            lines.push(format!(
                "- … and {} more child task(s)",
                total - MAX_SNAPSHOT_CHILDREN
            ));
        }
        sections.push(lines.join("\n"));
    }

    // 2. Active delegation brief alarm.
    let alarm: Option<(i64, i64, i64)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select interval_minutes, early_on_settle, next_brief_at
                   from delegation_brief_alarms
                  where task_id = ? and enabled = 1
                  limit 1",
            )?;
            let mut rows = stmt.query((&task.id,))?;
            match rows.next()? {
                Some(r) => Ok(Some((r.get(0)?, r.get(1)?, r.get(2)?))),
                None => Ok(None),
            }
        })
        .ok()
        .flatten();
    if let Some((interval, early, _next)) = alarm {
        let timer = if interval == 0 {
            "periodic updates off".to_string()
        } else {
            format!("every {interval} min")
        };
        sections.push(format!(
            "### Delegation Brief Alarm\n- Active: {timer} (early on settle: {})",
            if early != 0 { "yes" } else { "no" }
        ));
    }

    // 3. Recent commits.
    let commits: Vec<(String, Option<String>, String)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select sha, subject, source from task_commits
                  where task_id = ?
                  order by recorded_at desc
                  limit ?",
            )?;
            let mut rows = stmt.query((&task.id, MAX_SNAPSHOT_COMMITS as i64))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((r.get(0)?, r.get(1)?, r.get(2)?));
            }
            Ok(out)
        })
        .unwrap_or_default();
    if !commits.is_empty() {
        let mut lines = vec!["### Recent Recorded Commits".to_string()];
        for (sha, subj, src) in commits {
            let short: String = sha.chars().take(8).collect();
            let s = subj.as_deref().unwrap_or("(no subject)");
            lines.push(format!("- `{short}` ({src}) {}", truncate_chars(s, 100)));
        }
        sections.push(lines.join("\n"));
    }

    // 4. Open questions.
    let open_qs: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select question from questions where task_id = ? and answered_at is null order by asked_at desc limit 5",
            )?;
            let mut rows = stmt.query((&task.id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .unwrap_or_default();
    if !open_qs.is_empty() {
        let mut lines = vec!["### Open Questions".to_string()];
        for q in open_qs {
            lines.push(format!("- {}", truncate_chars(q.trim(), 200)));
        }
        sections.push(lines.join("\n"));
    }

    if sections.is_empty() {
        String::new()
    } else {
        format!(
            "## Live Orchestration Snapshot (daemon-verified)\n\n{}",
            sections.join("\n\n")
        )
    }
}

fn orientation_docs_line(project: Option<&Project>, workspace_path: &Path) -> Option<String> {
    let cfg: Value = project
        .and_then(|p| serde_json::from_str(&p.config_json).ok())
        .unwrap_or_else(|| json!({}));
    if cfg
        .get("prompt")
        .and_then(|p| p.get("orientation"))
        .and_then(Value::as_str)
        == Some("off")
    {
        return None;
    }
    let found: Vec<&str> = ["AGENTS.md", "HANDOFF.md", "README.md"]
        .into_iter()
        .filter(|name| workspace_path.join(name).is_file())
        .collect();
    if found.is_empty() {
        None
    } else {
        Some(format!(
            "Read these orientation files first if relevant: {}.",
            found.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ")
        ))
    }
}

/// Build the zero-token deterministic Daemon Brief when cache has lapsed, daemon mode is chosen,
/// or a graceful wrap-up fails/times out.
#[allow(clippy::too_many_arguments)]
pub fn build_daemon_epoch_brief(
    state: &RpcState,
    task: &Task,
    project: Option<&Project>,
    workspace_path: &Path,
    instructions: &str,
    closing_epoch_num: i64,
    trigger: &str,
    trigger_context_tokens: Option<i64>,
) -> String {
    let ctx_note = trigger_context_tokens
        .filter(|&c| c > 0)
        .map(|c| format!(" at ~{}", fmt_tokens_short(c as u64)))
        .unwrap_or_default();
    let intro = format!(
        "Rolled over from Epoch {closing_epoch_num}{ctx_note} (trigger: `{trigger}`). \
         Context was rebuilt cleanly from task records and workspace state."
    );
    let docs_line = orientation_docs_line(project, workspace_path);
    let instr_section = (!instructions.trim().is_empty())
        .then(|| format!("## Rollout Instructions\n{}", instructions.trim()));

    // Read messages chronologically honoring `sort_order` (Migration 105 backfills opening prompts at sort_order = 0).
    let thread_msgs: Vec<(String, String, Option<i64>)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select role, text, delivered_at
                   from task_messages
                  where task_id = ? and role in ('human', 'agent')
                  order by coalesce(sort_order, id) asc, ts asc, id asc",
            )?;
            let mut rows = stmt.query((&task.id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                ));
            }
            Ok(out)
        })
        .unwrap_or_default();

    // Task Objective: first delivered human message, falling back to `task.title`.
    let objective_idx = thread_msgs
        .iter()
        .position(|(role, text, delivered)| {
            role == "human" && delivered.is_some() && !text.trim().is_empty()
        });
    let objective_text = objective_idx
        .map(|i| thread_msgs[i].1.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| task.title.trim());
    let mut objective_section = (!objective_text.is_empty()).then(|| {
        format!(
            "## Task Objective\n{}",
            truncate_markdown_safe(objective_text, MAX_TASK_OBJECTIVE_CHARS)
        )
    });

    let mut handoff_section = task
        .handoff_note
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|note| {
            format!(
                "## Handoff Note\n{}",
                truncate_markdown_safe(note, MAX_RECAP_ITEM_CHARS)
            )
        });

    let mut workspace_section = build_workspace_state_section(state, task, project, workspace_path);
    let snapshot = build_live_orchestration_snapshot(state, task);

    // Ensure protected sections fit inside `MAX_BRIEF_CHARS` while preserving the live snapshot verbatim.
    let fixed_overhead = |obj: &Option<String>,
                          ho: &Option<String>,
                          ws: &Option<String>|
     -> usize {
        let mut total = intro.chars().count();
        for s in [
            docs_line.as_deref(),
            instr_section.as_deref(),
            obj.as_deref(),
            ho.as_deref(),
            ws.as_deref(),
            (!snapshot.is_empty()).then_some(snapshot.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            total += 2 + s.chars().count();
        }
        total
    };

    if fixed_overhead(&objective_section, &handoff_section, &workspace_section) > MAX_BRIEF_CHARS {
        let overflow =
            fixed_overhead(&objective_section, &handoff_section, &workspace_section) - MAX_BRIEF_CHARS;
        if let Some(ref ho) = handoff_section {
            let cur = ho.chars().count();
            let header = "## Handoff Note\n".len();
            let target = cur.saturating_sub(overflow).max(header + 120);
            if target < cur {
                let raw = task.handoff_note.as_deref().unwrap_or("").trim();
                handoff_section = Some(format!(
                    "## Handoff Note\n{}",
                    truncate_markdown_safe(raw, target.saturating_sub(header))
                ));
            }
        }
    }
    if fixed_overhead(&objective_section, &handoff_section, &workspace_section) > MAX_BRIEF_CHARS {
        let overflow =
            fixed_overhead(&objective_section, &handoff_section, &workspace_section) - MAX_BRIEF_CHARS;
        if let Some(ref ws) = workspace_section {
            let cur = ws.chars().count();
            let header = "## Workspace & Run State\n".len();
            let target = cur.saturating_sub(overflow).max(header + 160);
            if target < cur {
                let body = ws.strip_prefix("## Workspace & Run State\n").unwrap_or(ws);
                workspace_section = Some(format!(
                    "## Workspace & Run State\n{}",
                    truncate_markdown_safe(body, target.saturating_sub(header))
                ));
            }
        }
    }
    if fixed_overhead(&objective_section, &handoff_section, &workspace_section) > MAX_BRIEF_CHARS {
        let overflow =
            fixed_overhead(&objective_section, &handoff_section, &workspace_section) - MAX_BRIEF_CHARS;
        if let Some(ref obj) = objective_section {
            let cur = obj.chars().count();
            let header = "## Task Objective\n".len();
            let target = cur.saturating_sub(overflow).max(header + 120);
            if target < cur {
                objective_section = Some(format!(
                    "## Task Objective\n{}",
                    truncate_markdown_safe(objective_text, target.saturating_sub(header))
                ));
            }
        }
    }

    // Collect only delivered prior turns (excluding undelivered triggering messages like `Resume`).
    let prior_delivered: Vec<(String, String)> = thread_msgs
        .into_iter()
        .enumerate()
        .filter(|(idx, (role, text, delivered))| {
            Some(*idx) != objective_idx
                && !text.trim().is_empty()
                && (role == "agent" || (role == "human" && delivered.is_some()))
        })
        .map(|(_, (role, text, _))| (role, text))
        .collect();

    let protected_len = fixed_overhead(&objective_section, &handoff_section, &workspace_section);
    let recap_budget = MAX_BRIEF_CHARS.saturating_sub(protected_len + 2);
    let recap_header = "## Prior Thread Context";
    let mut recap_section: Option<String> = None;

    if !prior_delivered.is_empty() && recap_budget > recap_header.len() + 40 {
        let total_prior = prior_delivered.len();
        let candidate_start = total_prior.saturating_sub(MAX_RECAP_MESSAGES);
        let candidates = &prior_delivered[candidate_start..];
        let mut chosen_rev: Vec<String> = Vec::new();
        let mut used = recap_header.chars().count() + 1;
        // Reserve room for an omission notice in case not all messages fit.
        let omission_reserve = 48usize;

        for (role, text) in candidates.iter().rev() {
            let formatted = format_recap_message(role, text, MAX_RECAP_ITEM_CHARS);
            let item_len = formatted.chars().count() + 1;
            let reserve = if total_prior > chosen_rev.len() + 1 {
                omission_reserve
            } else {
                0
            };
            if used + item_len + reserve > recap_budget {
                break;
            }
            used += item_len;
            chosen_rev.push(formatted);
        }

        if !chosen_rev.is_empty() {
            chosen_rev.reverse();
            let omitted = total_prior.saturating_sub(chosen_rev.len());
            let mut lines = vec![recap_header.to_string()];
            if omitted > 0 {
                lines.push(format!("_({omitted} earlier thread message(s) omitted)_"));
            }
            lines.extend(chosen_rev);
            recap_section = Some(lines.join("\n"));
        }
    }

    let mut parts = vec![intro];
    if let Some(docs) = docs_line {
        parts.push(docs);
    }
    if let Some(instr) = instr_section {
        parts.push(instr);
    }
    if let Some(obj) = objective_section {
        parts.push(obj);
    }
    if let Some(ho) = handoff_section {
        parts.push(ho);
    }
    if let Some(ws) = workspace_section {
        parts.push(ws);
    }
    if let Some(recap) = recap_section {
        parts.push(recap);
    }
    if !snapshot.is_empty() {
        parts.push(snapshot);
    }
    parts.join("\n\n")
}

fn combine_brief_with_snapshot(
    state: &RpcState,
    task: &Task,
    brief: &str,
    instructions: &str,
) -> String {
    let trimmed_brief = brief.trim();
    let mut reserved_tail = Vec::new();
    if !instructions.trim().is_empty() && !trimmed_brief.contains(instructions.trim()) {
        reserved_tail.push(format!("## Rollout Instructions\n{}", instructions.trim()));
    }
    let snapshot = build_live_orchestration_snapshot(state, task);
    if !snapshot.is_empty() && !trimmed_brief.contains("## Live Orchestration Snapshot") {
        reserved_tail.push(snapshot);
    }

    let tail_len: usize = reserved_tail.iter().map(|s| 2 + s.chars().count()).sum();
    let head = if trimmed_brief.chars().count() + tail_len <= MAX_BRIEF_CHARS {
        trimmed_brief.to_string()
    } else {
        let notice = "\n\n_(brief trimmed to fit budget; live snapshot preserved below)_";
        let avail = MAX_BRIEF_CHARS.saturating_sub(tail_len + notice.chars().count());
        format!("{}{notice}", truncate_markdown_safe(trimmed_brief, avail))
    };

    let mut parts = vec![head];
    parts.extend(reserved_tail);
    parts.join("\n\n")
}

/// Concise graceful wrap-up prompt sent only when Epoch N's cache is still warm.
pub fn build_wrapup_prompt(closing_epoch_num: i64, instructions: &str) -> String {
    let mut lines = vec![
        format!(
            "Epoch {closing_epoch_num} is rolling over to a fresh conversation to prevent context rot."
        ),
        "Do NOT edit files, run commands, or modify any state in this turn.".to_string(),
        "Write a concise Epoch Brief (under 400 words) for the next fresh conversation covering:\n\
         1. Current objective and phase\n\
         2. Key decisions and constraints settled so far\n\
         3. Important files/docs to read first\n\
         4. Completed work and exact next steps\n\
         (Warmstart automatically attaches the live list of child tasks, delegations, commits, and open questions — do not waste words repeating raw IDs unless needed.)"
            .to_string(),
    ];
    if !instructions.trim().is_empty() {
        lines.push(format!("Operator rollout instructions: {}", instructions.trim()));
    }
    lines.join("\n\n")
}

/// Assemble the cold-start prompt for Epoch N+1 (`epoch_num > 1`).
#[allow(clippy::too_many_arguments)]
pub fn build_epoch_cold_start_prompt(
    state: &RpcState,
    task: &Task,
    project: Option<&Project>,
    workspace_path: &Path,
    is_trunk: bool,
    epoch: &TaskEpoch,
    human_messages: &[String],
    file_attachments: &[(String, String, String)],
    granted_dirs: &[PathBuf],
) -> String {
    build_epoch_cold_start_prompt_for_caps(
        state,
        task,
        project,
        workspace_path,
        is_trunk,
        epoch,
        human_messages,
        file_attachments,
        granted_dirs,
        super::prompt_dispatch::PromptToolCaps::mcp_only(),
    )
}

/// Assemble the cold-start prompt for Epoch N+1 (`epoch_num > 1`), adapting completion/tool
/// guidance to the target adapter's declared capabilities.
#[allow(clippy::too_many_arguments)]
pub fn build_epoch_cold_start_prompt_for_caps(
    state: &RpcState,
    task: &Task,
    project: Option<&Project>,
    workspace_path: &Path,
    is_trunk: bool,
    epoch: &TaskEpoch,
    human_messages: &[String],
    file_attachments: &[(String, String, String)],
    granted_dirs: &[PathBuf],
    caps: super::prompt_dispatch::PromptToolCaps,
) -> String {
    let mut sections = Vec::new();
    sections.push(format!(
        "# Task t{}: {} (Epoch {})",
        task.seq, task.title, epoch.epoch_num
    ));

    // Shared workspace contract (branch rules, CLI/MCP/delegation guidance, Smart Route hint).
    sections.push(super::prompt_dispatch::build_workspace_contract_section(
        task,
        project,
        workspace_path,
        is_trunk,
        false,
        caps,
    ));

    if epoch
        .handoff_brief
        .as_deref()
        .is_none_or(|b| !b.contains("Read these orientation files first"))
    {
        if let Some(docs) = orientation_docs_line(project, workspace_path) {
            sections.push(docs);
        }
    }

    if let Some(brief) = epoch
        .handoff_brief
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sections.push(format!("## Epoch {} Brief\n{}", epoch.epoch_num, brief));
    }

    let snapshot = build_live_orchestration_snapshot(state, task);
    if !snapshot.is_empty()
        && epoch
            .handoff_brief
            .as_deref()
            .is_none_or(|b| !b.contains("## Live Orchestration Snapshot"))
    {
        sections.push(snapshot);
    }

    if !human_messages.is_empty() {
        sections.push(format!("## Current Request\n{}", human_messages.join("\n\n")));
    }

    if !file_attachments.is_empty() {
        let mut att_lines = vec!["## Attached files".to_string()];
        for (file, kind, media) in file_attachments {
            let resolved = resolve_attachment_path(state, &task.id, file);
            att_lines.push(format!("- {} ({kind}, {media})", resolved.display()));
        }
        sections.push(att_lines.join("\n"));
    }

    if !granted_dirs.is_empty() {
        let mut dir_lines = vec!["## Granted directories".to_string()];
        for dir in granted_dirs {
            dir_lines.push(format!("- {}", dir.display()));
        }
        sections.push(dir_lines.join("\n"));
    }

    sections.join("\n\n")
}

fn format_rollover_summary(
    new_epoch_num: i64,
    trigger: &str,
    trigger_context_tokens: Option<i64>,
    threshold_tokens: Option<u64>,
    handoff_source: &str,
) -> String {
    let source_label = match handoff_source {
        "agent" => "agent brief",
        "human" => "human brief",
        "daemon" => "daemon snapshot",
        _ => "fresh start",
    };
    match trigger {
        "manual" => {
            let ctx = trigger_context_tokens
                .filter(|&c| c > 0)
                .map(|c| format!(" at {} tokens", fmt_tokens_short(c as u64)))
                .unwrap_or_default();
            format!("Epoch {new_epoch_num} started — manual rollout{ctx} ({source_label})")
        }
        "vendor_compact" => {
            let ctx = trigger_context_tokens
                .filter(|&c| c > 0)
                .map(|c| format!(" (was {})", fmt_tokens_short(c as u64)))
                .unwrap_or_default();
            format!(
                "Epoch {new_epoch_num} started — rolled over after vendor auto-compact{ctx} ({source_label})"
            )
        }
        _ => {
            let ctx = trigger_context_tokens
                .filter(|&c| c > 0)
                .map(|c| format!(" at {} tokens", fmt_tokens_short(c as u64)))
                .unwrap_or_default();
            let thresh = threshold_tokens
                .map(|t| format!("threshold {}, ", fmt_tokens_short(t)))
                .unwrap_or_default();
            format!("Epoch {new_epoch_num} started — rolled over{ctx} ({thresh}{source_label})")
        }
    }
}

/// Atomically close `closing_epoch_id`, insert Epoch N+1, and append a durable
/// `epoch.rolled_over` divider message. Idempotent: returns `Ok(None)` if already closed.
#[allow(clippy::too_many_arguments)]
pub fn finalize_epoch_rollout(
    state: &RpcState,
    task_id: &str,
    closing_epoch_id: &str,
    closing_session_id: Option<&str>,
    trigger: &str,
    trigger_context_tokens: Option<i64>,
    threshold_tokens: Option<u64>,
    brief: &str,
    handoff_source: &str,
    requeue_after: bool,
    now: i64,
) -> Result<Option<TaskEpoch>, String> {
    let new_epoch_id = format!("ep-{}", Uuid::new_v4().simple());
    let result = state
        .db
        .write(|tx| {
            let status: Option<String> = {
                let mut stmt = tx.prepare("select status, epoch_num from task_epochs where id = ?")?;
                let mut rows = stmt.query((closing_epoch_id,))?;
                match rows.next()? {
                    Some(r) => Some(r.get::<_, String>(0)?),
                    None => None,
                }
            };
            if status.as_deref() == Some("closed") || status.is_none() {
                return Ok(None);
            }
            let closing_num: i64 = tx.query_row(
                "select epoch_num from task_epochs where id = ?",
                (closing_epoch_id,),
                |r| r.get(0),
            )?;
            let new_num = closing_num + 1;

            tx.execute(
                "update task_epochs
                    set status = 'closed',
                        ended_at = coalesce(ended_at, ?),
                        session_id = coalesce(?, session_id)
                  where id = ?",
                (now, closing_session_id, closing_epoch_id),
            )?;
            tx.execute(
                "insert into task_epochs
                    (id, task_id, epoch_num, status, session_id, trigger, trigger_context_tokens,
                     threshold_tokens, handoff_brief, handoff_source, rollout_requested_at,
                     started_at, ended_at)
                 values (?, ?, ?, 'active', null, ?, ?, ?, ?, ?, null, ?, null)",
                (
                    &new_epoch_id,
                    task_id,
                    new_num,
                    trigger,
                    trigger_context_tokens,
                    threshold_tokens.map(|t| t as i64),
                    brief,
                    handoff_source,
                    now,
                ),
            )?;
            let summary = format_rollover_summary(
                new_num,
                trigger,
                trigger_context_tokens,
                threshold_tokens,
                handoff_source,
            );
            let sort_order: i64 = tx.query_row(
                "select coalesce(max(coalesce(sort_order, id)), 0) + 1 from task_messages where task_id = ?",
                (task_id,),
                |r| r.get(0),
            )?;
            tx.execute(
                "insert into task_messages (task_id, role, text, run_id, ts, delivered_at, event, detail, queued, sort_order)
                 values (?, 'system', ?, null, ?, ?, 'epoch.rolled_over', ?, 0, ?)",
                (task_id, &summary, now, now, brief, sort_order),
            )?;
            let msg_id = tx.last_insert_rowid();
            let inserted = {
                let mut stmt = tx.prepare("select * from task_epochs where id = ?")?;
                stmt.query_row((&new_epoch_id,), TaskEpoch::from_row)?
            };
            Ok(Some((inserted, msg_id)))
        })
        .map_err(|e| e.to_string())?;

    let Some((new_epoch, msg_id)) = result else {
        return Ok(None);
    };

    crate::rpc::tasks::anchor_thread_message(state, task_id, msg_id);

    if requeue_after {
        if let Ok(Some(task)) = state.db.get_task(task_id) {
            if !matches!(task.status.as_str(), "completed" | "cancelled" | "failed") {
                if let Ok(updated) = set_status(
                    &state.db,
                    task_id,
                    TaskStatus::Ready,
                    StatusExtra {
                        assignee: Some(None),
                        hold_reason: Some(None),
                        hold_until: Some(None),
                        ..Default::default()
                    },
                    now,
                ) {
                    let _ = admit(&state.db, &updated.id, now);
                    state.nudge_scheduler();
                }
            }
        }
    }

    if let Ok(Some(fresh_task)) = state.db.get_task(task_id) {
        let task_json = task_to_json(state, &fresh_task);
        state.broadcast(&json!({ "type": "task.changed", "task": task_json }));
    }
    state.broadcast(&json!({
        "type": "epoch.changed",
        "taskId": task_id,
        "epoch": epoch_to_json(&new_epoch),
    }));

    Ok(Some(new_epoch))
}

fn spawn_wrapup_timeout(state: RpcState, tracker: RuntimeTracker, session_id: String) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(EPOCH_WRAPUP_TIMEOUT_MS as u64)).await;
        let Some(pending) = tracker.take_epoch_wrapup(&session_id) else {
            return;
        };
        tracing::warn!(
            task_id = %pending.task_id,
            session_id = %session_id,
            "epoch wrap-up timed out; falling back to daemon snapshot brief"
        );
        state.sessions.close_session(&session_id);
        let now = now_ms();
        let Some(task) = state.db.get_task(&pending.task_id).ok().flatten() else {
            return;
        };
        let project = task
            .project_id
            .as_deref()
            .and_then(|pid| state.db.get_project(pid).ok().flatten());
        let brief = build_daemon_epoch_brief(
            &state,
            &task,
            project.as_ref(),
            &pending.workspace_path,
            &pending.instructions,
            pending.closing_epoch_num,
            &pending.trigger,
            pending.trigger_context_tokens,
        );
        let _ = finalize_epoch_rollout(
            &state,
            &pending.task_id,
            &pending.closing_epoch_id,
            Some(&pending.original_session_id),
            &pending.trigger,
            pending.trigger_context_tokens,
            pending.threshold_tokens,
            &brief,
            "daemon",
            pending.requeue_after_rollout,
            now,
        );
    });
}

fn mark_epoch_rolling_out(state: &RpcState, epoch_id: &str, now: i64) {
    let _ = state.db.write(|tx| {
        tx.execute(
            "update task_epochs set status = 'rolling_out', rollout_requested_at = ? where id = ? and status = 'active'",
            (now, epoch_id),
        )?;
        Ok(())
    });
}

/// Complete an in-flight graceful Epoch wrap-up when its reply arrives (or session exits).
pub fn complete_epoch_wrapup(
    state: &RpcState,
    tracker: &RuntimeTracker,
    session_id: &str,
    pending: PendingEpochWrapup,
    agent_reply: &str,
    is_error: bool,
    now: i64,
) -> TurnOutcome {
    let _ = tracker;
    let Some(task) = state.db.get_task(&pending.task_id).ok().flatten() else {
        state.sessions.close_session(session_id);
        return TurnOutcome::Updated;
    };
    let project = task
        .project_id
        .as_deref()
        .and_then(|pid| state.db.get_project(pid).ok().flatten());

    let handoff_brief = if !is_error {
        task.handoff_note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && task.updated_at >= pending.requested_at)
            .or_else(|| {
                let t = agent_reply.trim();
                (!t.is_empty()).then_some(t)
            })
    } else {
        None
    };
    let (brief, source) = if let Some(text) = handoff_brief {
        (
            combine_brief_with_snapshot(state, &task, text, &pending.instructions),
            "agent",
        )
    } else {
        (
            build_daemon_epoch_brief(
                state,
                &task,
                project.as_ref(),
                &pending.workspace_path,
                &pending.instructions,
                pending.closing_epoch_num,
                &pending.trigger,
                pending.trigger_context_tokens,
            ),
            "daemon",
        )
    };

    let _ = finalize_epoch_rollout(
        state,
        &pending.task_id,
        &pending.closing_epoch_id,
        Some(&pending.original_session_id),
        &pending.trigger,
        pending.trigger_context_tokens,
        pending.threshold_tokens,
        &brief,
        source,
        pending.requeue_after_rollout,
        now,
    );
    state.sessions.close_session(session_id);

    if pending.requeue_after_rollout {
        TurnOutcome::Requeued {
            task_id: pending.task_id,
        }
    } else {
        TurnOutcome::Updated
    }
}

/// Spawn a short-lived resumed session solely to generate a graceful Epoch Brief when the
/// original session is already closed (Path B — e.g. `StreamPrompts::Once` or manual rollout).
#[allow(clippy::too_many_arguments)]
fn spawn_dedicated_wrapup_session(
    state: &RpcState,
    tracker: &RuntimeTracker,
    task: &Task,
    epoch: &TaskEpoch,
    prev_session: &Session,
    decision: &RolloutDecision,
    instructions: &str,
    requeue_after_rollout: bool,
    now: i64,
) -> Result<String, String> {
    let worker = state
        .db
        .get_worker(&prev_session.worker_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "previous worker not found".to_string())?;
    let adapter = state
        .adapters
        .get(&worker.adapter_id)
        .map_err(|e| e.to_string())?;
    let info = adapter.info();
    if !info.capabilities.resume_session.value {
        return Err("adapter does not support session resume".to_string());
    }
    let conv_id = prev_session
        .vendor_session_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| info.capabilities.mints_session_id.value.then(|| prev_session.id.clone()))
        .ok_or_else(|| "previous session has no resumable conversation id".to_string())?;

    let wrapup_sid = Uuid::new_v4().to_string();
    let cwd = PathBuf::from(&prev_session.cwd);
    let mut req = warmstart_adapters::SpawnRequest::new(
        wrapup_sid.clone(),
        &worker.isolation_root,
        &cwd,
        Transport::Stream,
    );
    req.resume_from = Some(conv_id.clone());
    req.model = prev_session.model.clone();
    req.effort = prev_session.effort.clone();
    req.permission_mode = info
        .capabilities
        .read_only_permission_mode
        .value
        .clone()
        .or_else(|| {
            permission_mode_for(
                info,
                "work",
                Transport::Stream,
                None,
                worker.unattended_authority.as_deref(),
            )
        });

    let ctx = state
        .adapters
        .get(&worker.adapter_id)
        .ok()
        .map(warmstart_adapters::PlanContext::host_for)
        .unwrap_or_else(warmstart_adapters::PlanContext::host);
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
            id: wrapup_sid.clone(),
            worker_id: worker.id.clone(),
            adapter_id: worker.adapter_id.clone(),
            transport: "stream".to_string(),
            cwd: prev_session.cwd.clone(),
            state: "live".to_string(),
            started_at: now,
            project_id: task.project_id.clone(),
            model: prev_session.model.clone(),
            effort: prev_session.effort.clone(),
        })
        .map_err(|e| e.to_string())?;
    let _ = state.db.write(|tx| {
        tx.execute(
            "update sessions set purpose = 'epoch_brief', vendor_session_id = ? where id = ?",
            (&conv_id, &wrapup_sid),
        )?;
        Ok(())
    });

    let framing = match info.capabilities.output_framing.value {
        warmstart_adapters::capabilities::OutputFraming::Message => OutputFraming::Message,
        warmstart_adapters::capabilities::OutputFraming::Delta => OutputFraming::Delta,
    };
    let decoder = adapter.stream_decoder(DecodeOptions::default());
    let prompt_text = build_wrapup_prompt(epoch.epoch_num, instructions);
    let mut encoded = adapter.encode_stream_prompt(&prompt_text, &[]);
    if !encoded.ends_with('\n') {
        encoded.push('\n');
    }

    let pending = PendingEpochWrapup {
        task_id: task.id.clone(),
        closing_epoch_id: epoch.id.clone(),
        closing_epoch_num: epoch.epoch_num,
        trigger: decision.trigger.clone(),
        trigger_context_tokens: decision.trigger_context_tokens,
        threshold_tokens: Some(decision.threshold_tokens),
        instructions: instructions.to_string(),
        workspace_path: cwd.clone(),
        requested_at: now,
        requeue_after_rollout,
        is_dedicated_wrapup_session: true,
        original_session_id: prev_session.id.clone(),
    };
    if !tracker.begin_epoch_wrapup(wrapup_sid.clone(), pending) {
        return Err("epoch wrap-up already in flight".to_string());
    }
    mark_epoch_rolling_out(state, &epoch.id, now);

    let spawned_sid = match state.sessions.spawn_stream(StreamSpawnSpec {
        session_id: Some(wrapup_sid.clone()),
        worker_id: worker.id,
        adapter_id: worker.adapter_id,
        command: plan.command,
        args: plan.args,
        cwd,
        env_overrides: plan.env,
        task_id: Some(task.id.clone()),
        run_id: None,
        output_framing: framing,
        decoder,
        agent_url: state.agent_url(),
    }) {
        Ok(sid) => sid,
        Err(err) => {
            let _ = tracker.take_epoch_wrapup(&wrapup_sid);
            return Err(err.to_string());
        }
    };

    if let Err(err) = state.sessions.write_input(&spawned_sid, encoded.as_bytes()) {
        let _ = tracker.take_epoch_wrapup(&wrapup_sid);
        state.sessions.close_session(&spawned_sid);
        return Err(err.to_string());
    }
    if info.capabilities.stream_prompts.value == StreamPrompts::Once {
        let _ = state.sessions.end_input(&spawned_sid);
    }

    spawn_wrapup_timeout(state.clone(), tracker.clone(), spawned_sid.clone());
    Ok(spawned_sid)
}

/// Called at turn end inside `turn_handler.rs` when another turn is already queued to dispatch
/// immediately (queued human follow-up or delegation wake), before closing `session_id`.
/// Parking turns defer rollover to [`check_pre_dispatch_rollout`] so a new epoch is never started
/// until the user sends something (or the task is resumed/woken).
///
/// Returns `true` when the caller must KEEP `session_id` open because a graceful Epoch Brief
/// wrap-up turn (Path A) was written directly into the live `Conversation` session.
#[allow(clippy::too_many_arguments)]
pub fn maybe_trigger_turn_end_rollout(
    state: &RpcState,
    tracker: &RuntimeTracker,
    task: &Task,
    session_id: &str,
    vendor_compact_seen: bool,
    requeue_after_rollout: bool,
    live_session_still_open: bool,
    now: i64,
) -> bool {
    if matches!(task.status.as_str(), "completed" | "cancelled" | "failed") {
        return false;
    }
    let Ok(epoch) = ensure_active_epoch(state, &task.id, now) else {
        return false;
    };
    let session = state.db.get_session(session_id).ok().flatten();
    let Some(decision) = should_auto_rollout(
        state,
        tracker,
        task,
        &epoch,
        session.as_ref(),
        vendor_compact_seen,
        now,
    ) else {
        return false;
    };

    let policy = resolve_epoch_policy(state, task);
    let project = task
        .project_id
        .as_deref()
        .and_then(|pid| state.db.get_project(pid).ok().flatten());
    let workspace_path = session
        .as_ref()
        .map(|s| PathBuf::from(&s.cwd))
        .or_else(|| project.as_ref().map(|p| PathBuf::from(&p.root)))
        .unwrap_or_else(|| state.data_dir.clone());

    let warm = session.as_ref().is_some_and(|s| is_cache_warm(s, now));
    if policy.brief_mode == EpochBriefMode::Hybrid && warm {
        if live_session_still_open {
            if let Some(ref s) = session {
                if let Ok(ad) = state.adapters.get(&s.adapter_id) {
                    if ad.info().capabilities.stream_prompts.value == StreamPrompts::Conversation {
                        let prompt = build_wrapup_prompt(epoch.epoch_num, &policy.instructions);
                        let mut encoded = ad.encode_stream_prompt(&prompt, &[]);
                        if !encoded.ends_with('\n') {
                            encoded.push('\n');
                        }
                        let pending = PendingEpochWrapup {
                            task_id: task.id.clone(),
                            closing_epoch_id: epoch.id.clone(),
                            closing_epoch_num: epoch.epoch_num,
                            trigger: decision.trigger.clone(),
                            trigger_context_tokens: decision.trigger_context_tokens,
                            threshold_tokens: Some(decision.threshold_tokens),
                            instructions: policy.instructions.clone(),
                            workspace_path: workspace_path.clone(),
                            requested_at: now,
                            requeue_after_rollout,
                            is_dedicated_wrapup_session: false,
                            original_session_id: session_id.to_string(),
                        };
                        if tracker.begin_epoch_wrapup(session_id.to_string(), pending) {
                            mark_epoch_rolling_out(state, &epoch.id, now);
                            if state.sessions.write_input(session_id, encoded.as_bytes()).is_ok() {
                                spawn_wrapup_timeout(
                                    state.clone(),
                                    tracker.clone(),
                                    session_id.to_string(),
                                );
                                return true;
                            }
                            let _ = tracker.take_epoch_wrapup(session_id);
                        }
                    }
                }
            }
        } else if let Some(ref s) = session {
            if spawn_dedicated_wrapup_session(
                state,
                tracker,
                task,
                &epoch,
                s,
                &decision,
                &policy.instructions,
                requeue_after_rollout,
                now,
            )
            .is_ok()
            {
                return false;
            }
        }
    }

    // Immediate zero-token Daemon Brief fallback.
    let brief = build_daemon_epoch_brief(
        state,
        task,
        project.as_ref(),
        &workspace_path,
        &policy.instructions,
        epoch.epoch_num,
        &decision.trigger,
        decision.trigger_context_tokens,
    );
    let _ = finalize_epoch_rollout(
        state,
        &task.id,
        &epoch.id,
        Some(session_id),
        &decision.trigger,
        decision.trigger_context_tokens,
        Some(decision.threshold_tokens),
        &brief,
        "daemon",
        requeue_after_rollout,
        now,
    );
    false
}

/// Pre-dispatch gate checked inside `prompt_dispatch::dispatch_planned_task`.
pub fn check_pre_dispatch_rollout(
    state: &RpcState,
    tracker: &RuntimeTracker,
    task: &Task,
    now: i64,
) -> PreDispatchRollout {
    let epoch = match ensure_active_epoch(state, &task.id, now) {
        Ok(ep) => ep,
        Err(err) => return PreDispatchRollout::Hold(err),
    };
    if tracker.has_pending_epoch_wrapup_for_task(&task.id) {
        return PreDispatchRollout::Hold(
            "wrapping up current epoch before starting next epoch".to_string(),
        );
    }
    let prev_session = latest_epoch_session(state, &task.id, &epoch.id);
    let vendor_compact = has_unhandled_compact_in_epoch(state, &task.id, &epoch);
    let Some(decision) = should_auto_rollout(
        state,
        tracker,
        task,
        &epoch,
        prev_session.as_ref(),
        vendor_compact,
        now,
    ) else {
        return PreDispatchRollout::Proceed(epoch);
    };

    let policy = resolve_epoch_policy(state, task);
    if policy.brief_mode == EpochBriefMode::Hybrid {
        if let Some(ref s) = prev_session {
            if is_cache_warm(s, now)
                && spawn_dedicated_wrapup_session(
                    state,
                    tracker,
                    task,
                    &epoch,
                    s,
                    &decision,
                    &policy.instructions,
                    true,
                    now,
                )
                .is_ok()
            {
                return PreDispatchRollout::Hold(
                    "generating epoch brief before next turn".to_string(),
                );
            }
        }
    }

    let project = task
        .project_id
        .as_deref()
        .and_then(|pid| state.db.get_project(pid).ok().flatten());
    let workspace_path = prev_session
        .as_ref()
        .map(|s| PathBuf::from(&s.cwd))
        .or_else(|| project.as_ref().map(|p| PathBuf::from(&p.root)))
        .unwrap_or_else(|| state.data_dir.clone());
    let brief = build_daemon_epoch_brief(
        state,
        task,
        project.as_ref(),
        &workspace_path,
        &policy.instructions,
        epoch.epoch_num,
        &decision.trigger,
        decision.trigger_context_tokens,
    );
    match finalize_epoch_rollout(
        state,
        &task.id,
        &epoch.id,
        prev_session.as_ref().map(|s| s.id.as_str()),
        &decision.trigger,
        decision.trigger_context_tokens,
        Some(decision.threshold_tokens),
        &brief,
        "daemon",
        false,
        now,
    ) {
        Ok(Some(new_ep)) => PreDispatchRollout::Proceed(new_ep),
        Ok(None) => PreDispatchRollout::Hold("epoch rollout already completing".to_string()),
        Err(err) => PreDispatchRollout::Hold(err),
    }
}

/// Manual rollover RPC implementation (`task.rolloutEpoch`).
pub fn manual_rollout_epoch(
    state: &RpcState,
    tracker: &RuntimeTracker,
    task: &Task,
    custom_brief: Option<&str>,
    extra_instructions: Option<&str>,
    brief_mode_override: Option<EpochBriefMode>,
    now: i64,
) -> Result<Value, String> {
    if matches!(task.status.as_str(), "completed" | "cancelled" | "failed") {
        return Err(format!("cannot roll out epoch on a {} task", task.status));
    }
    if task.status == "running" {
        return Err("Wait for the current turn to finish before starting a new epoch.".to_string());
    }
    let epoch = ensure_active_epoch(state, &task.id, now)?;
    if epoch.status == "rolling_out" || tracker.has_pending_epoch_wrapup_for_task(&task.id) {
        return Ok(json!({
            "task": task_to_json(state, task),
            "epoch": epoch_to_json(&epoch),
            "started": false,
            "pendingWrapUp": true,
            "reason": "an epoch rollout is already in progress",
        }));
    }

    let policy = resolve_epoch_policy(state, task);
    let effective_mode = brief_mode_override.unwrap_or(policy.brief_mode);
    let instructions = extra_instructions
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&policy.instructions);
    let prev_session = latest_epoch_session(state, &task.id, &epoch.id);
    let ctx_tokens = prev_session.as_ref().and_then(|s| s.context_tokens);
    let project = task
        .project_id
        .as_deref()
        .and_then(|pid| state.db.get_project(pid).ok().flatten());
    let workspace_path = prev_session
        .as_ref()
        .map(|s| PathBuf::from(&s.cwd))
        .or_else(|| project.as_ref().map(|p| PathBuf::from(&p.root)))
        .unwrap_or_else(|| state.data_dir.clone());

    let decision = RolloutDecision {
        trigger: "manual".to_string(),
        trigger_context_tokens: ctx_tokens,
        threshold_tokens: policy.effective_threshold_tokens,
    };

    // Case 1: human supplied an explicit brief → finalize immediately.
    if let Some(human_brief) = custom_brief.map(str::trim).filter(|s| !s.is_empty()) {
        let combined = combine_brief_with_snapshot(state, task, human_brief, instructions);
        let new_ep = finalize_epoch_rollout(
            state,
            &task.id,
            &epoch.id,
            prev_session.as_ref().map(|s| s.id.as_str()),
            "manual",
            ctx_tokens,
            Some(policy.effective_threshold_tokens),
            &combined,
            "human",
            false,
            now,
        )?
        .unwrap_or(epoch);
        let fresh_task = state.db.get_task(&task.id).ok().flatten().unwrap_or_else(|| task.clone());
        return Ok(json!({
            "task": task_to_json(state, &fresh_task),
            "epoch": epoch_to_json(&new_ep),
            "started": true,
            "pendingWrapUp": false,
            "reason": Value::Null,
        }));
    }

    // Case 2: hybrid + warm cache + closed resting session → spawn dedicated wrap-up turn.
    if effective_mode == EpochBriefMode::Hybrid {
        if let Some(ref s) = prev_session {
            if is_cache_warm(s, now)
                && task.status != "running"
                && spawn_dedicated_wrapup_session(
                    state,
                    tracker,
                    task,
                    &epoch,
                    s,
                    &decision,
                    instructions,
                    false,
                    now,
                )
                .is_ok()
            {
                let fresh_task =
                    state.db.get_task(&task.id).ok().flatten().unwrap_or_else(|| task.clone());
                let fresh_ep =
                    state.db.get_task_epoch(&epoch.id).ok().flatten().unwrap_or(epoch);
                return Ok(json!({
                    "task": task_to_json(state, &fresh_task),
                    "epoch": epoch_to_json(&fresh_ep),
                    "started": false,
                    "pendingWrapUp": true,
                    "reason": Value::Null,
                }));
            }
        }
    }

    // Case 3: immediate zero-token Daemon Brief.
    let brief = build_daemon_epoch_brief(
        state,
        task,
        project.as_ref(),
        &workspace_path,
        instructions,
        epoch.epoch_num,
        "manual",
        ctx_tokens,
    );
    let new_ep = finalize_epoch_rollout(
        state,
        &task.id,
        &epoch.id,
        prev_session.as_ref().map(|s| s.id.as_str()),
        "manual",
        ctx_tokens,
        Some(policy.effective_threshold_tokens),
        &brief,
        "daemon",
        false,
        now,
    )?
    .unwrap_or(epoch);
    let fresh_task = state.db.get_task(&task.id).ok().flatten().unwrap_or_else(|| task.clone());
    Ok(json!({
        "task": task_to_json(state, &fresh_task),
        "epoch": epoch_to_json(&new_ep),
        "started": true,
        "pendingWrapUp": false,
        "reason": Value::Null,
    }))
}
