//! Human questions and approval rule/record RPC handlers (`question.*`, `approval.*`).

use std::time::Duration;

use serde_json::{json, Value};
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::oneshot;
use uuid::Uuid;
use warmstart_db::Task;
use warmstart_os::same_path;
use warmstart_protocol::TaskStatus;
use warmstart_workflow::approvals::{
    add_rule, answer_approval, list_rules, ApprovalRecord, RuleEffect,
};
use warmstart_workflow::lifecycle::{
    admit, append_task_message, set_status, StatusExtra,
};
use warmstart_workflow::questions::{
    answer_question_with_park, clamp_wait_ms, create_question_with_timing, get_question,
    open_questions, park_question, void_question, NewQuestionInput, QuestionRecord,
};

use super::tasks::task_to_json;
use super::{err_str, opt_bool, opt_i64, opt_str, opt_u64, req_str, RpcState};
use crate::performance::now_ms;

/// Prefix for pending interactive approval waiters inside `RpcState::question_waiters`.
pub(crate) const APPROVAL_WAITER_PREFIX: &str = "approval:";

/// Minimum wait window for a held interactive question (5 minutes, matching `MIN_WAIT_MS` in `questions.ts`).
const MIN_LIVE_WAIT_MS: i64 = 5 * 60 * 1_000;
/// Maximum wait window for a held interactive question (1 hour, matching `MAX_WAIT_MS` in `questions.ts`).
const MAX_LIVE_WAIT_MS: i64 = 60 * 60 * 1_000;
/// Option id representing operator consent on `request_directory` cards.
const GRANT_ID: &str = "grant";

/// Outcome of waiting on a human approval or question oneshot channel.
pub(crate) enum WaitOutcome {
    Answered(Value),
    TimedOut,
    Shutdown,
}

/// Evaluation result returned by [`evaluate_approval`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApprovalEvalResult {
    pub(crate) effect: RuleEffect,
    pub(crate) matched_rule: Option<String>,
}

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        "question.ask" => rpc_question_ask(state, params),
        "question.list" => rpc_question_list(state, params),
        "question.answer" => rpc_question_answer(state, params),
        "approval.list" => rpc_approval_list(state, params),
        "approval.listRules" => rpc_approval_list_rules(state, params),
        "approval.addRule" => rpc_approval_add_rule(state, params),
        "approval.answer" => rpc_approval_answer(state, params),
        "approval.evaluate" => rpc_approval_evaluate(state, params),
        other => Err(format!("unknown workflow method '{other}'")),
    }
}

// =========================================================================== shared helpers

/// Parse rule shorthand such as `Bash(npm test)`, `Bash(git push *)`, `AskUserQuestion(*)`,
/// `Bash()`, or bare `Edit`. Mirrors `parseRule` in `src/daemon/approvals.ts`.
pub(crate) fn parse_rule_text(text: &str) -> Option<(String, String)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (tool_raw, pattern_raw) = if let Some(open_idx) = trimmed.find('(') {
        let rest = &trimmed[open_idx + 1..];
        let inner = rest.strip_suffix(')')?;
        (&trimmed[..open_idx], Some(inner))
    } else {
        if trimmed.contains(')') {
            return None;
        }
        (trimmed, None)
    };

    let tool = tool_raw.trim();
    if !is_valid_tool_ident(tool) {
        return None;
    }

    let pattern = pattern_raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("*");

    Some((tool.to_string(), pattern.to_string()))
}

fn is_valid_tool_ident(tool: &str) -> bool {
    if tool == "*" {
        return true;
    }
    let mut chars = tool.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Glob match mirroring `matchesPattern` in `src/daemon/approvals.ts`, except written without
/// regex compilation (safe against ReDoS). `*` matches zero or more of **any** character
/// including `/` so rules like `Bash(git push *)` and `AskUserQuestion(*)` match targets with `/`.
/// `?` matches any single character. Backslashes normalize to `/` and Windows is ASCII case-folded.
pub(crate) fn matches_approval_pattern(pattern: &str, target: &str) -> bool {
    let p_trimmed = pattern.trim();
    if p_trimmed == "*" {
        return true;
    }

    let p_norm = p_trimmed.replace('\\', "/");
    let t_norm = target.replace('\\', "/");

    let (p_chars, t_chars): (Vec<char>, Vec<char>) = if cfg!(windows) {
        (
            p_norm.to_ascii_lowercase().chars().collect(),
            t_norm.to_ascii_lowercase().chars().collect(),
        )
    } else {
        (p_norm.chars().collect(), t_norm.chars().collect())
    };

    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t_chars.len() {
        if pi < p_chars.len() && p_chars[pi] == '*' {
            while pi < p_chars.len() && p_chars[pi] == '*' {
                pi += 1;
            }
            star_pi = Some(pi);
            star_ti = ti;
        } else if pi < p_chars.len() && (p_chars[pi] == '?' || p_chars[pi] == t_chars[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some(next_pi) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = next_pi;
        } else {
            return false;
        }
    }

    while pi < p_chars.len() && p_chars[pi] == '*' {
        pi += 1;
    }

    pi == p_chars.len()
}

/// Replace `<workspaceRoot>/<slot>` with `<workspace>` so remembered rules survive pooled worktree
/// rotation. Mirrors `normalizeTarget` in `src/daemon/approvals.ts`.
pub(crate) fn normalize_workspace_target(
    state: &RpcState,
    project_id: Option<&str>,
    target: &str,
) -> String {
    let Some(pid) = project_id else {
        return target.to_string();
    };
    if target.is_empty() {
        return target.to_string();
    }
    let Ok(Some(project)) = state.db.get_project(pid) else {
        return target.to_string();
    };
    let config: Value = serde_json::from_str(&project.config_json).unwrap_or_else(|_| json!({}));
    let Some(ws_root) = config
        .get("policy")
        .and_then(|p| p.get("workspaceRoot"))
        .and_then(Value::as_str)
        .or_else(|| config.get("workspaceRoot").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return target.to_string();
    };

    let root_norm = ws_root.replace('\\', "/").trim_end_matches('/').to_string();
    if root_norm.is_empty() {
        return target.to_string();
    }

    let root_segs: Vec<&str> = root_norm.split('/').collect();
    replace_root_plus_slot(target, &root_segs)
}

fn replace_root_plus_slot(target: &str, root_segs: &[&str]) -> String {
    let bytes = target.as_bytes();
    let mut out = String::with_capacity(target.len());
    let mut i = 0usize;

    while i < target.len() {
        if let Some(end) = match_root_plus_slot(target, i, root_segs) {
            out.push_str("<workspace>");
            i = end;
        } else {
            let ch = target[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    let _ = bytes;
    out
}

fn match_root_plus_slot(target: &str, start: usize, root_segs: &[&str]) -> Option<usize> {
    let mut pos = start;
    for (idx, seg) in root_segs.iter().enumerate() {
        if idx > 0 {
            let ch = target[pos..].chars().next()?;
            if ch != '/' && ch != '\\' {
                return None;
            }
            pos += ch.len_utf8();
        }
        let seg_len = seg.len();
        let slice = target.get(pos..pos + seg_len)?;
        let eq = if cfg!(windows) {
            slice.eq_ignore_ascii_case(seg)
        } else {
            slice == *seg
        };
        if !eq {
            return None;
        }
        pos += seg_len;
    }

    // Must be followed by a separator and a non-empty slot segment.
    let sep = target[pos..].chars().next()?;
    if sep != '/' && sep != '\\' {
        return None;
    }
    pos += sep.len_utf8();

    let slot_start = pos;
    while pos < target.len() {
        let ch = target[pos..].chars().next()?;
        if ch == '/' || ch == '\\' || ch == '"' || ch == '\'' || ch.is_whitespace() {
            break;
        }
        pos += ch.len_utf8();
    }
    if pos == slot_start {
        return None;
    }
    Some(pos)
}

fn project_rule_lists(state: &RpcState, project_id: Option<&str>) -> (Vec<String>, Vec<String>) {
    let Some(pid) = project_id else {
        return (Vec::new(), Vec::new());
    };
    let Ok(Some(project)) = state.db.get_project(pid) else {
        return (Vec::new(), Vec::new());
    };
    let config: Value = serde_json::from_str(&project.config_json).unwrap_or_else(|_| json!({}));

    let read_list = |key: &str| -> Vec<String> {
        config
            .get("policy")
            .and_then(|p| p.get(key))
            .or_else(|| config.get(key))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };

    (read_list("denyRules"), read_list("allowRules"))
}

fn rule_tool_matches(rule_tool: &str, tool: &str) -> bool {
    rule_tool == "*" || rule_tool.eq_ignore_ascii_case(tool)
}

fn expand_workspace_token(pattern: &str, workspace_root: Option<&str>) -> Option<String> {
    if !pattern.contains("$WORKSPACE") {
        return Some(pattern.to_string());
    }
    let root = workspace_root?;
    let norm_root = root.trim().replace('\\', "/").trim_end_matches('/').to_string();
    Some(pattern.replace("$WORKSPACE", &norm_root))
}

/// Evaluate `(tool, target)` against project config rules and DB rules with strict deny-wins
/// precedence: project deny -> DB deny -> DB ask -> project allow -> DB allow -> ask.
pub(crate) fn evaluate_approval(
    state: &RpcState,
    project_id: Option<&str>,
    tool: &str,
    target: Option<&str>,
    workspace_root: Option<&str>,
) -> Result<ApprovalEvalResult, String> {
    let target_raw = target.unwrap_or("");
    let target_norm = normalize_workspace_target(state, project_id, target_raw);
    let (proj_deny, proj_allow) = project_rule_lists(state, project_id);
    let db_rules = list_rules(&state.db, project_id).map_err(err_str)?;

    let rule_matches = |rule_tool: &str, pattern: &str| -> bool {
        if !rule_tool_matches(rule_tool, tool) {
            return false;
        }
        let Some(expanded) = expand_workspace_token(pattern, workspace_root) else {
            return false;
        };
        matches_approval_pattern(&expanded, target_raw)
            || matches_approval_pattern(&expanded, &target_norm)
    };

    // 1. Project deny rules
    for text in &proj_deny {
        if let Some((rt, pat)) = parse_rule_text(text) {
            if rule_matches(&rt, &pat) {
                return Ok(ApprovalEvalResult {
                    effect: RuleEffect::Deny,
                    matched_rule: Some(format!("deny {rt}({pat}) [project.json]")),
                });
            }
        }
    }

    // 2. DB deny rules
    for rule in &db_rules {
        if rule.effect == RuleEffect::Deny && rule_matches(&rule.tool, &rule.pattern) {
            return Ok(ApprovalEvalResult {
                effect: RuleEffect::Deny,
                matched_rule: Some(rule.id.clone()),
            });
        }
    }

    // 3. DB ask rules
    for rule in &db_rules {
        if rule.effect == RuleEffect::Ask && rule_matches(&rule.tool, &rule.pattern) {
            return Ok(ApprovalEvalResult {
                effect: RuleEffect::Ask,
                matched_rule: Some(rule.id.clone()),
            });
        }
    }

    // 4. Project allow rules
    for text in &proj_allow {
        if let Some((rt, pat)) = parse_rule_text(text) {
            if rule_matches(&rt, &pat) {
                return Ok(ApprovalEvalResult {
                    effect: RuleEffect::Allow,
                    matched_rule: Some(format!("allow {rt}({pat}) [project.json]")),
                });
            }
        }
    }

    // 5. DB allow rules
    for rule in &db_rules {
        if rule.effect == RuleEffect::Allow && rule_matches(&rule.tool, &rule.pattern) {
            return Ok(ApprovalEvalResult {
                effect: RuleEffect::Allow,
                matched_rule: Some(rule.id.clone()),
            });
        }
    }

    // 6. Default: ask
    Ok(ApprovalEvalResult {
        effect: RuleEffect::Ask,
        matched_rule: None,
    })
}

/// Returns `true` when blocking via `block_in_place` (or outside Tokio) is safe without
/// deadlocking a single-threaded Tokio runtime.
pub(crate) fn can_block_wait() -> bool {
    match Handle::try_current() {
        Ok(h) => h.runtime_flavor() == RuntimeFlavor::MultiThread,
        Err(_) => true,
    }
}

/// Wait on `rx` registered under `waiter_key` in `state.question_waiters` with bounded `timeout`
/// and graceful daemon shutdown wake-up. Always removes `waiter_key` on timeout or shutdown.
pub(crate) fn wait_on_oneshot(
    state: &RpcState,
    waiter_key: &str,
    rx: oneshot::Receiver<Value>,
    timeout: Duration,
) -> WaitOutcome {
    let mut shutdown_rx = state.shutdown_tx.subscribe();
    let outcome = match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| {
                handle.block_on(async {
                    if *shutdown_rx.borrow() {
                        return WaitOutcome::Shutdown;
                    }
                    tokio::select! {
                        res = rx => match res {
                            Ok(val) => WaitOutcome::Answered(val),
                            Err(_) => WaitOutcome::TimedOut,
                        },
                        _ = tokio::time::sleep(timeout) => WaitOutcome::TimedOut,
                        _ = shutdown_rx.changed() => WaitOutcome::Shutdown,
                    }
                })
            })
        }
        Ok(_) => WaitOutcome::TimedOut,
        Err(_) => match rx.blocking_recv() {
            Ok(val) => WaitOutcome::Answered(val),
            Err(_) => WaitOutcome::TimedOut,
        },
    };

    if !matches!(outcome, WaitOutcome::Answered(_)) {
        if let Ok(mut waiters) = state.question_waiters.lock() {
            waiters.remove(waiter_key);
        }
    }
    outcome
}

/// Fetch a single approval row by ID.
pub(crate) fn get_approval_record(
    state: &RpcState,
    id: &str,
) -> Result<Option<ApprovalRecord>, String> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, session_id, run_id, task_id, project_id, origin, tool, target,
                        summary, policy_result, matched_rule, asked_at, deadline_at,
                        escalate_after_ms, answered_at, answer, answered_by, escalated_at
                   from approvals
                  where id = ?",
            )?;
            let mut rows = stmt.query((id,))?;
            match rows.next()? {
                Some(row) => Ok(Some(ApprovalRecord {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    run_id: row.get(2)?,
                    task_id: row.get(3)?,
                    project_id: row.get(4)?,
                    origin: row.get(5)?,
                    tool: row.get(6)?,
                    target: row.get(7)?,
                    summary: row.get(8)?,
                    policy_result: row.get(9)?,
                    matched_rule: row.get(10)?,
                    asked_at: row.get(11)?,
                    deadline_at: row.get(12)?,
                    escalate_after_ms: row.get(13)?,
                    answered_at: row.get(14)?,
                    answer: row.get(15)?,
                    answered_by: row.get(16)?,
                    escalated_at: row.get(17)?,
                })),
                None => Ok(None),
            }
        })
        .map_err(err_str)
}

fn load_open_approvals(
    state: &RpcState,
    task_id: Option<&str>,
) -> Result<Vec<ApprovalRecord>, String> {
    state
        .db
        .read(|conn| {
            let mut out = Vec::new();
            if let Some(tid) = task_id {
                let mut stmt = conn.prepare(
                    "select a.id, a.session_id, a.run_id, a.task_id, a.project_id, a.origin,
                            a.tool, a.target, a.summary, a.policy_result, a.matched_rule,
                            a.asked_at, a.deadline_at, a.escalate_after_ms, a.answered_at,
                            a.answer, a.answered_by, a.escalated_at
                       from approvals a
                       left join tasks t on a.task_id = t.id
                      where a.task_id = ?
                        and a.answered_at is null
                        and (a.task_id is null or t.deleted_at is null)
                      order by a.asked_at asc, a.id asc",
                )?;
                let mut rows = stmt.query((tid,))?;
                while let Some(row) = rows.next()? {
                    out.push(ApprovalRecord {
                        id: row.get(0)?,
                        session_id: row.get(1)?,
                        run_id: row.get(2)?,
                        task_id: row.get(3)?,
                        project_id: row.get(4)?,
                        origin: row.get(5)?,
                        tool: row.get(6)?,
                        target: row.get(7)?,
                        summary: row.get(8)?,
                        policy_result: row.get(9)?,
                        matched_rule: row.get(10)?,
                        asked_at: row.get(11)?,
                        deadline_at: row.get(12)?,
                        escalate_after_ms: row.get(13)?,
                        answered_at: row.get(14)?,
                        answer: row.get(15)?,
                        answered_by: row.get(16)?,
                        escalated_at: row.get(17)?,
                    });
                }
            } else {
                let mut stmt = conn.prepare(
                    "select a.id, a.session_id, a.run_id, a.task_id, a.project_id, a.origin,
                            a.tool, a.target, a.summary, a.policy_result, a.matched_rule,
                            a.asked_at, a.deadline_at, a.escalate_after_ms, a.answered_at,
                            a.answer, a.answered_by, a.escalated_at
                       from approvals a
                       left join tasks t on a.task_id = t.id
                      where a.answered_at is null
                        and (a.task_id is null or t.deleted_at is null)
                      order by a.asked_at asc, a.id asc",
                )?;
                let mut rows = stmt.query(())?;
                while let Some(row) = rows.next()? {
                    out.push(ApprovalRecord {
                        id: row.get(0)?,
                        session_id: row.get(1)?,
                        run_id: row.get(2)?,
                        task_id: row.get(3)?,
                        project_id: row.get(4)?,
                        origin: row.get(5)?,
                        tool: row.get(6)?,
                        target: row.get(7)?,
                        summary: row.get(8)?,
                        policy_result: row.get(9)?,
                        matched_rule: row.get(10)?,
                        asked_at: row.get(11)?,
                        deadline_at: row.get(12)?,
                        escalate_after_ms: row.get(13)?,
                        answered_at: row.get(14)?,
                        answer: row.get(15)?,
                        answered_by: row.get(16)?,
                        escalated_at: row.get(17)?,
                    });
                }
            }
            Ok(out)
        })
        .map_err(err_str)
}

/// Convert a [`QuestionRecord`] to JSON with parsed `options`, `answer`, and `directory` fields
/// (while retaining raw `optionsJson` / `answerJson` / `actionJson` for backwards compatibility).
pub(crate) fn question_record_to_json(rec: &QuestionRecord) -> Value {
    let mut out = serde_json::to_value(rec).unwrap_or_else(|_| json!({}));
    if let Some(obj) = out.as_object_mut() {
        let options = rec
            .options_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .filter(Value::is_array)
            .unwrap_or_else(|| json!([]));
        obj.insert("options".to_string(), options);

        let answer = rec
            .answer_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .unwrap_or(Value::Null);
        obj.insert("answer".to_string(), answer);

        if let Some(raw_action) = rec.action_json.as_deref() {
            if let Ok(action) = serde_json::from_str::<Value>(raw_action) {
                if action.get("kind").and_then(Value::as_str) == Some("directory") {
                    if let Some(path) = action.get("path").and_then(Value::as_str) {
                        let mut dir = json!({
                            "path": path,
                            "reason": action.get("why").and_then(Value::as_str).unwrap_or(""),
                        });
                        if action.get("create").and_then(Value::as_bool) == Some(true) {
                            dir["create"] = Value::Bool(true);
                        }
                        obj.insert("directory".to_string(), dir);
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn truncate_chars(s: &str, max: usize) -> String {
    let mut chars = s.chars();
    let collected: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        collected
    } else {
        s.to_string()
    }
}

/// Normalize caller-supplied `options` and mint stable `opt{index+1}` ids when missing.
fn normalize_options_value(kind: &str, raw: Option<&Value>) -> (Option<String>, Vec<Value>) {
    if kind == "text" {
        return (None, Vec::new());
    }
    let Some(arr) = raw.and_then(Value::as_array) else {
        return (None, Vec::new());
    };
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let minted_id = format!("opt{}", idx + 1);
        match item {
            Value::String(label) => {
                out.push(json!({ "id": minted_id, "label": label }));
            }
            Value::Object(map) => {
                let Some(label) = map.get("label").and_then(Value::as_str) else {
                    continue;
                };
                let id = map
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or(minted_id);
                let mut obj = json!({ "id": id, "label": label });
                if let Some(detail) = map
                    .get("detail")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    obj["detail"] = Value::String(detail.to_string());
                }
                out.push(obj);
            }
            _ => {}
        }
    }
    if out.is_empty() {
        (None, out)
    } else {
        (Some(Value::Array(out.clone()).to_string()), out)
    }
}

/// Render a question message for `task_messages`, mirroring `renderAsk` in `src/daemon/questions.ts`.
pub(crate) fn render_question_ask(
    header: Option<&str>,
    question: &str,
    options: &[Value],
) -> String {
    let mut lines = vec![match header.map(str::trim).filter(|s| !s.is_empty()) {
        Some(h) => format!("{h}: {question}"),
        None => question.to_string(),
    }];
    for opt in options {
        let label = opt.get("label").and_then(Value::as_str).unwrap_or("");
        let detail = opt.get("detail").and_then(Value::as_str).unwrap_or("");
        if detail.is_empty() {
            lines.push(format!("  - {label}"));
        } else {
            lines.push(format!("  - {label} - {detail}"));
        }
    }
    lines.join("\n")
}

struct SessionTaskContext {
    open_run_id: Option<String>,
    run_id: Option<String>,
    task_id: Option<String>,
    project_id: Option<String>,
    task: Option<Task>,
    cache_expires_at: Option<i64>,
}

/// Resolve `run_id`, `task_id`, `project_id`, `task`, and `cache_expires_at` from `session_id`
/// and optional explicit caller parameters (matching `insertQuestion` in `src/daemon/questions.ts`).
fn resolve_session_task_context(
    state: &RpcState,
    session_id: &str,
    explicit_run_id: Option<&str>,
    explicit_task_id: Option<&str>,
    explicit_project_id: Option<&str>,
) -> SessionTaskContext {
    let open_run: Option<(String, Option<String>, Option<String>)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, task_id, project_id
                   from runs
                  where session_id = ? and ended_at is null
                  order by started_at desc
                  limit 1",
            )?;
            let mut rows = stmt.query((session_id,))?;
            match rows.next()? {
                Some(r) => Ok(Some((r.get(0)?, r.get(1)?, r.get(2)?))),
                None => Ok(None),
            }
        })
        .ok()
        .flatten();

    let open_run_id = open_run.as_ref().map(|(id, _, _)| id.clone());
    let mut resolved_task_id = open_run.as_ref().and_then(|(_, tid, _)| tid.clone());
    let mut resolved_project_id = open_run.as_ref().and_then(|(_, _, pid)| pid.clone());

    if resolved_task_id.is_none() {
        let latest_run: Option<(Option<String>, Option<String>)> = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select task_id, project_id
                       from runs
                      where session_id = ? and task_id is not null
                      order by started_at desc
                      limit 1",
                )?;
                let mut rows = stmt.query((session_id,))?;
                match rows.next()? {
                    Some(r) => Ok(Some((r.get(0)?, r.get(1)?))),
                    None => Ok(None),
                }
            })
            .ok()
            .flatten();
        if let Some((tid, pid)) = latest_run {
            resolved_task_id = tid;
            if resolved_project_id.is_none() {
                resolved_project_id = pid;
            }
        }
    }

    let mut fallback_run_id: Option<String> = None;
    if resolved_task_id.is_none() {
        if let Some(live) = state.sessions.get(session_id) {
            resolved_task_id = live.task_id;
            fallback_run_id = live.run_id;
        }
    }

    let run_id = explicit_run_id
        .map(ToOwned::to_owned)
        .or_else(|| open_run_id.clone())
        .or(fallback_run_id);
    let task_id = explicit_task_id
        .map(ToOwned::to_owned)
        .or(resolved_task_id);
    let task = task_id
        .as_deref()
        .and_then(|tid| state.db.get_task(tid).ok().flatten());
    let project_id = explicit_project_id
        .map(ToOwned::to_owned)
        .or_else(|| task.as_ref().and_then(|t| t.project_id.clone()))
        .or(resolved_project_id);

    let cache_expires_at: Option<i64> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select cache_expires_at from sessions where id = ?")?;
            let mut rows = stmt.query((session_id,))?;
            match rows.next()? {
                Some(r) => Ok(r.get::<_, Option<i64>>(0)?),
                None => Ok(None),
            }
        })
        .ok()
        .flatten();

    SessionTaskContext {
        open_run_id,
        run_id,
        task_id,
        project_id,
        task,
        cache_expires_at,
    }
}

/// Check whether the run that asked `q` is still open on `q.session_id`.
/// Mirrors `askerStillOpen` in `src/daemon/questions.ts`.
fn asker_still_open(state: &RpcState, q: &QuestionRecord) -> bool {
    let Some(ref run_id) = q.run_id else {
        return true;
    };
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select 1 from runs where id = ? and session_id = ? and ended_at is null limit 1",
            )?;
            let mut rows = stmt.query((run_id, &q.session_id))?;
            Ok(rows.next()?.is_some())
        })
        .unwrap_or(false)
}

/// Render a human answer matching `renderAnswer` in `src/daemon/questions.ts`.
fn render_question_answer(state: &RpcState, rec: &QuestionRecord, answer: &Value) -> String {
    let options = rec
        .options_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();

    let mut chosen = Vec::new();
    if let Some(ids) = answer.get("optionIds").and_then(Value::as_array) {
        for id_val in ids {
            let Some(id_str) = id_val.as_str() else {
                continue;
            };
            let label = options
                .iter()
                .find(|opt| opt.get("id").and_then(Value::as_str) == Some(id_str))
                .and_then(|opt| opt.get("label").and_then(Value::as_str))
                .unwrap_or(id_str);
            if !label.is_empty() {
                chosen.push(label.to_string());
            }
        }
    }

    let mut parts = Vec::new();
    if !chosen.is_empty() {
        parts.push(format!("The operator chose: {}.", chosen.join(", ")));
    }
    if let Some(text) = answer.get("text").and_then(Value::as_str) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed.to_string());
        }
    }
    if let Some(att_ids) = answer.get("attachmentIds").and_then(Value::as_array) {
        let mut folders = Vec::new();
        for id_val in att_ids {
            let Some(aid) = id_val.as_str() else {
                continue;
            };
            let found: Option<(String, String)> = state
                .db
                .read(|conn| {
                    let mut stmt =
                        conn.prepare("select kind, file from attachments where id = ?")?;
                    let mut rows = stmt.query((aid,))?;
                    match rows.next()? {
                        Some(r) => Ok(Some((r.get(0)?, r.get(1)?))),
                        None => Ok(None),
                    }
                })
                .ok()
                .flatten();
            if let Some((kind, file)) = found {
                if kind == "folder" {
                    folders.push(file);
                }
            }
        }
        if !folders.is_empty() {
            let noun = if folders.len() == 1 {
                "this folder"
            } else {
                "these folders"
            };
            let verb = if folders.len() == 1 { "is" } else { "are" };
            parts.push(format!(
                "The operator also attached {noun}, which {verb} granted to this task: {}.",
                folders.join("; ")
            ));
        }
    }
    if parts.is_empty() {
        "The operator gave no answer.".to_string()
    } else {
        parts.join(" ")
    }
}

/// Void every open question belonging to `task_id`, cancelling any waiting channels and
/// broadcasting `question.answered`. Mirrors `voidQuestionsForTask` in `src/daemon/questions.ts`.
pub(crate) fn void_open_questions_for_task(
    state: &RpcState,
    task_id: &str,
    reason: &str,
    now: i64,
) {
    let open = open_questions(&state.db, Some(task_id)).unwrap_or_default();
    for q in open {
        let stale_tx = state
            .question_waiters
            .lock()
            .ok()
            .and_then(|mut w| w.remove(&q.id));
        if let Some(tx) = stale_tx {
            let _ = tx.send(json!({ "_void": true }));
        }
        if void_question(&state.db, &q.id, reason, now).unwrap_or(false) {
            if let Ok(Some(updated)) = get_question(&state.db, &q.id) {
                state.broadcast(&json!({
                    "type": "question.answered",
                    "question": question_record_to_json(&updated),
                    "id": q.id,
                    "answer": { "optionIds": [], "text": reason },
                }));
            }
        }
    }
}

/// Entry point used by `/agent` (`warmstart-agent` CLI helper): always defers instead of blocking.
pub(crate) fn rpc_question_ask_for_helper(
    state: &RpcState,
    params: Option<&Value>,
) -> Result<Value, String> {
    ask_question_inner(state, params, true)
}

// =========================================================================== handlers

fn rpc_question_ask(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    ask_question_inner(state, params, false)
}

fn ask_question_inner(
    state: &RpcState,
    params: Option<&Value>,
    is_helper: bool,
) -> Result<Value, String> {
    let question = req_str(params, "question")?.to_string();
    let explicit_session_id = opt_str(params, "sessionId");
    let explicit_origin = opt_str(params, "origin");
    let explicit_kind = opt_str(params, "kind");
    let session_id = explicit_session_id.unwrap_or("system").to_string();
    let origin = explicit_origin.unwrap_or("ask_human").to_string();
    let kind = explicit_kind.unwrap_or("choice").to_string();
    let header = opt_str(params, "header").map(ToOwned::to_owned);
    let (options_json, normalized_options) =
        normalize_options_value(&kind, params.and_then(|p| p.get("options")));
    let action_json = params
        .and_then(|p| p.get("action"))
        .map(|v| v.to_string());
    let wait_ms = opt_i64(params, "waitMs");

    let should_wait = !is_helper
        && opt_bool(params, "wait").unwrap_or(
            explicit_session_id.is_some() && explicit_origin.is_some() && explicit_kind.is_some(),
        );

    let ctx = resolve_session_task_context(
        state,
        &session_id,
        opt_str(params, "runId"),
        opt_str(params, "taskId"),
        opt_str(params, "projectId"),
    );

    let now = now_ms();

    // Branch A — helper (`warmstart-agent`) call: file already parked, end the open run blocked,
    // park the task awaiting_human, and return STOP HERE immediately without blocking a shell tool.
    if is_helper {
        if let (Some(run_id), Some(task)) = (ctx.open_run_id.as_ref(), ctx.task.as_ref()) {
        let record = create_question_with_timing(
            &state.db,
            NewQuestionInput {
                id: None,
                session_id,
                run_id: Some(run_id.clone()),
                task_id: Some(task.id.clone()),
                project_id: ctx.project_id,
                origin,
                kind,
                question,
                header,
                options_json,
                wait_ms: None,
                action_json,
            },
            None,
            Some(now),
            now,
        )
        .map_err(err_str)?;

        let rendered = render_question_ask(
            record.header.as_deref(),
            &record.question,
            &normalized_options,
        );
        let _ = append_task_message(
            &state.db,
            &task.id,
            "agent",
            &rendered,
            Some(run_id),
            None,
            None,
            now,
        );

        let out = question_record_to_json(&record);
        state.broadcast(&json!({ "type": "question.opened", "question": out.clone() }));
        state.broadcast(&json!({ "type": "question.parked", "question": out }));

        let short_q = truncate_chars(&record.question, 300);
        let run_note = format!("the agent asked: {short_q}");
        let hold_reason = format!("the agent asked and is waiting on you: {short_q}");
        let _ = state.db.write(|tx| {
            tx.execute(
                "update runs
                    set ended_at = coalesce(ended_at, ?),
                        outcome = coalesce(outcome, 'blocked'),
                        note = coalesce(note, ?)
                  where id = ?",
                (now, &run_note, run_id),
            )?;
            Ok(())
        });

        state.runtime_tracker.release_all_trunks_for_task(&task.id);

        if let Ok(updated) = set_status(
            &state.db,
            &task.id,
            TaskStatus::AwaitingHuman,
            StatusExtra {
                assignee: Some(Some("human".to_string())),
                hold_reason: Some(Some(hold_reason)),
                ..Default::default()
            },
            now,
        ) {
            let task_out = task_to_json(state, &updated);
            state.broadcast(&json!({ "type": "task.changed", "task": task_out }));
        }

        let card8: String = record.id.chars().take(8).collect();
        return Ok(json!({
            "status": "parked",
            "answer": Value::Null,
            "id": record.id,
            "deferred": { "questionId": record.id },
            "reply": format!(
                "Filed for the operator as card {card8}. This run has ended so they can answer in their own time. STOP HERE: end your turn now and do no more work. When they answer you are started again with their answer in front of you."
            ),
        }));
        }
    }

    // Branch B — live MCP call whose session's run has already ended: file parked onto the task.
    if !is_helper && explicit_session_id.is_some() && should_wait && ctx.open_run_id.is_none() {
        if let Some(task) = ctx.task.as_ref() {
        let record = create_question_with_timing(
            &state.db,
            NewQuestionInput {
                id: None,
                session_id,
                run_id: ctx.run_id,
                task_id: Some(task.id.clone()),
                project_id: ctx.project_id,
                origin,
                kind,
                question,
                header,
                options_json,
                wait_ms: None,
                action_json,
            },
            None,
            Some(now),
            now,
        )
        .map_err(err_str)?;

        let rendered = render_question_ask(
            record.header.as_deref(),
            &record.question,
            &normalized_options,
        );
        let _ = append_task_message(
            &state.db,
            &task.id,
            "agent",
            &rendered,
            record.run_id.as_deref(),
            None,
            None,
            now,
        );

        let out = question_record_to_json(&record);
        state.broadcast(&json!({ "type": "question.opened", "question": out.clone() }));
        state.broadcast(&json!({ "type": "question.parked", "question": out }));

        if task.status == "running" {
            let short_q = truncate_chars(&record.question, 300);
            if let Ok(updated) = set_status(
                &state.db,
                &task.id,
                TaskStatus::AwaitingHuman,
                StatusExtra {
                    assignee: Some(Some("human".to_string())),
                    hold_reason: Some(Some(format!(
                        "the agent asked and is waiting on you: {short_q}"
                    ))),
                    ..Default::default()
                },
                now,
            ) {
                let task_out = task_to_json(state, &updated);
                state.broadcast(&json!({ "type": "task.changed", "task": task_out }));
            }
        }

        return Ok(json!({
            "status": "parked",
            "answer": Value::Null,
            "id": record.id,
            "reply": "No answer arrived in time, so this task has been handed to a person with the question attached. Do not guess: stop here, and say what you were about to do next.",
        }));
        }
    }

    // Branch C — live MCP wait or direct non-blocking RPC.
    let (deadline_at, timeout_ms) = if let Some(w) = wait_ms {
        let clamped = clamp_wait_ms(w);
        let t = opt_u64(params, "waitTimeoutMs").unwrap_or(clamped as u64);
        (Some(now + clamped), t)
    } else if should_wait {
        let t = opt_u64(params, "waitTimeoutMs").unwrap_or_else(|| {
            ctx.cache_expires_at
                .map(|exp| (exp - now).clamp(MIN_LIVE_WAIT_MS, MAX_LIVE_WAIT_MS) as u64)
                .unwrap_or(MIN_LIVE_WAIT_MS as u64)
        });
        (Some(now + t as i64), t)
    } else {
        (None, MIN_LIVE_WAIT_MS as u64)
    };

    let record = create_question_with_timing(
        &state.db,
        NewQuestionInput {
            id: None,
            session_id,
            run_id: ctx.run_id,
            task_id: ctx.task_id,
            project_id: ctx.project_id,
            origin,
            kind,
            question,
            header,
            options_json,
            wait_ms,
            action_json,
        },
        deadline_at,
        None,
        now,
    )
    .map_err(err_str)?;

    if let Some(ref task) = ctx.task {
        let rendered = render_question_ask(
            record.header.as_deref(),
            &record.question,
            &normalized_options,
        );
        let _ = append_task_message(
            &state.db,
            &task.id,
            "agent",
            &rendered,
            record.run_id.as_deref(),
            None,
            None,
            now,
        );
        if task.status == "running" {
            let short_q = truncate_chars(&record.question, 300);
            if let Ok(updated) = set_status(
                &state.db,
                &task.id,
                TaskStatus::AwaitingHuman,
                StatusExtra {
                    assignee: Some(Some("human".to_string())),
                    hold_reason: Some(Some(format!(
                        "the agent asked and is waiting on you: {short_q}"
                    ))),
                    ..Default::default()
                },
                now,
            ) {
                let task_out = task_to_json(state, &updated);
                state.broadcast(&json!({ "type": "task.changed", "task": task_out }));
            }
        }
    }

    let out = question_record_to_json(&record);

    if should_wait && can_block_wait() {
        let (tx, rx) = oneshot::channel::<Value>();
        if let Ok(mut waiters) = state.question_waiters.lock() {
            waiters.insert(record.id.clone(), tx);
        }
        state.broadcast(&json!({ "type": "question.opened", "question": out }));

        let outcome = wait_on_oneshot(state, &record.id, rx, Duration::from_millis(timeout_ms));

        return match outcome {
            WaitOutcome::Answered(answer_val)
                if answer_val.get("_void").and_then(Value::as_bool) == Some(true) =>
            {
                Ok(json!({
                    "status": "parked",
                    "answer": Value::Null,
                    "id": record.id,
                    "reply": "No answer arrived in time, so this task has been handed to a person with the question attached. Do not guess: stop here, and say what you were about to do next.",
                }))
            }
            WaitOutcome::Answered(answer_val) => {
                let reply = render_question_answer(state, &record, &answer_val);
                Ok(json!({
                    "status": "answered",
                    "reply": reply,
                    "answer": answer_val,
                    "id": record.id,
                }))
            }
            WaitOutcome::TimedOut | WaitOutcome::Shutdown => {
                let now_park = now_ms();
                let _ = park_question(&state.db, &record.id, now_park);
                let parked_val = get_question(&state.db, &record.id)
                    .ok()
                    .flatten()
                    .map(|q| question_record_to_json(&q))
                    .unwrap_or(out);
                state.broadcast(&json!({ "type": "question.parked", "question": parked_val }));
                if let Some(ref tid) = record.task_id {
                    let _ = append_task_message(
                        &state.db,
                        tid,
                        "system",
                        "Still waiting on that decision",
                        None,
                        None,
                        Some("nobody answered before this session stopped paying for itself."),
                        now_park,
                    );
                    if let Ok(Some(t)) = state.db.get_task(tid) {
                        if t.status == "running" {
                            let short_q = truncate_chars(&record.question, 300);
                            if let Ok(updated) = set_status(
                                &state.db,
                                tid,
                                TaskStatus::AwaitingHuman,
                                StatusExtra {
                                    assignee: Some(Some("human".to_string())),
                                    hold_reason: Some(Some(format!(
                                        "the agent asked and is waiting on you: {short_q}"
                                    ))),
                                    ..Default::default()
                                },
                                now_park,
                            ) {
                                let task_out = task_to_json(state, &updated);
                                state.broadcast(&json!({ "type": "task.changed", "task": task_out }));
                            }
                        }
                    }
                } else if void_question(
                    &state.db,
                    &record.id,
                    "no task to carry the answer",
                    now_park,
                )
                .unwrap_or(false)
                {
                    if let Ok(Some(voided)) = get_question(&state.db, &record.id) {
                        state.broadcast(&json!({
                            "type": "question.answered",
                            "question": question_record_to_json(&voided),
                            "id": record.id,
                            "answer": { "optionIds": [], "text": "no task to carry the answer" },
                        }));
                    }
                }
                Ok(json!({
                    "status": "parked",
                    "answer": Value::Null,
                    "id": record.id,
                    "reply": "No answer arrived in time, so this task has been handed to a person with the question attached. Do not guess: stop here, and say what you were about to do next.",
                }))
            }
        };
    }

    state.broadcast(&json!({ "type": "question.opened", "question": out }));
    Ok(out)
}

fn rpc_question_list(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let task_id = opt_str(params, "taskId");
    let rows = open_questions(&state.db, task_id).map_err(err_str)?;
    let out: Vec<Value> = rows.iter().map(question_record_to_json).collect();
    Ok(Value::Array(out))
}

fn apply_directory_grant_from_answer(
    state: &RpcState,
    answered: &QuestionRecord,
    task_id: &str,
    now: i64,
) -> bool {
    let Some(raw_action) = answered.action_json.as_deref() else {
        return false;
    };
    let Ok(action) = serde_json::from_str::<Value>(raw_action) else {
        return false;
    };
    if action.get("kind").and_then(Value::as_str) != Some("directory") {
        return false;
    }
    let Some(path) = action.get("path").and_then(Value::as_str) else {
        return false;
    };
    if action.get("create").and_then(Value::as_bool) == Some(true)
        && !std::path::Path::new(path).exists()
    {
        if let Err(err) = std::fs::create_dir_all(path) {
            tracing::warn!("could not create granted directory {path}: {err}");
            return false;
        }
    }
    let existing: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select file from attachments where task_id = ? and kind = 'folder'",
            )?;
            let mut out = Vec::new();
            let mut iter = stmt.query_map((task_id,), |r| r.get::<_, String>(0))?;
            for item in &mut iter {
                out.push(item?);
            }
            Ok(out)
        })
        .unwrap_or_default();
    if !existing.iter().any(|p| same_path(p, path)) {
        let att_id = format!("att-{}", Uuid::new_v4().simple());
        let _ = state.db.write(|tx| {
            tx.execute(
                "insert into attachments (id, task_id, kind, media_type, file, bytes, created_at)
                 values (?, ?, 'folder', 'inode/directory', ?, 0, ?)",
                (&att_id, task_id, path, now),
            )?;
            Ok(())
        });
    }
    true
}

fn rpc_question_answer(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let answered_by = opt_str(params, "answeredBy").unwrap_or("human");
    let existing = get_question(&state.db, id)
        .map_err(err_str)?
        .ok_or_else(|| format!("question '{id}' not found or already answered"))?;
    if existing.answered_at.is_some() {
        return Err(format!("question '{id}' not found or already answered"));
    }

    let answer_val = if let Some(a) = params.and_then(|p| p.get("answer")) {
        a.clone()
    } else {
        let mut obj = json!({
            "optionIds": params.and_then(|p| p.get("optionIds")).cloned().unwrap_or_else(|| json!([])),
            "text": params.and_then(|p| p.get("text")).cloned().unwrap_or(Value::Null),
        });
        if let Some(att_ids) = params.and_then(|p| p.get("attachmentIds")) {
            obj["attachmentIds"] = att_ids.clone();
        }
        obj
    };
    let answer_json = serde_json::to_string(&answer_val).map_err(err_str)?;

    let waiter = state
        .question_waiters
        .lock()
        .ok()
        .and_then(|mut waiters| waiters.remove(id));
    let consumed_live = waiter.is_some() && asker_still_open(state, &existing);
    if !consumed_live {
        if let Some(stale_tx) = waiter {
            let _ = stale_tx.send(json!({ "_void": true }));
        }
        let now = now_ms();
        let saved =
            answer_question_with_park(&state.db, id, &answer_json, answered_by, true, now)
                .map_err(err_str)?;
        if !saved {
            return Err(format!("question '{id}' not found or already answered"));
        }
        return finish_question_answer(state, id, &answer_val, false, now);
    }

    let now = now_ms();
    let saved = answer_question_with_park(&state.db, id, &answer_json, answered_by, false, now)
        .map_err(err_str)?;
    if !saved {
        if let Some(tx) = waiter {
            let _ = tx.send(json!({ "_void": true }));
        }
        return Err(format!("question '{id}' not found or already answered"));
    }
    if let Some(tx) = waiter {
        let _ = tx.send(answer_val.clone());
    }
    finish_question_answer(state, id, &answer_val, true, now)
}

fn finish_question_answer(
    state: &RpcState,
    id: &str,
    answer_val: &Value,
    consumed_live: bool,
    now: i64,
) -> Result<Value, String> {
    let updated = get_question(&state.db, id).map_err(err_str)?;
    let mut out = updated
        .as_ref()
        .map(question_record_to_json)
        .unwrap_or_else(|| json!({ "id": id, "answer": answer_val }));

    state.broadcast(&json!({
        "type": "question.answered",
        "question": out.clone(),
        "id": id,
        "answer": answer_val,
    }));

    if let Some(ref answered) = updated {
        if let Some(ref task_id) = answered.task_id {
            let reply = render_question_answer(state, answered, answer_val);
            let option_ids: Vec<&str> = answer_val
                .get("optionIds")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let card8: String = answered.id.chars().take(8).collect();
            let is_split_approved = !consumed_live
                && answered.origin == "task_split"
                && option_ids.contains(&"approve");
            let event = if is_split_approved {
                Some("split.approved")
            } else {
                None
            };
            let detail = if is_split_approved {
                Some(card8.as_str())
            } else {
                None
            };

            let msg_id = append_task_message(
                &state.db,
                task_id,
                "human",
                &reply,
                answered.run_id.as_deref(),
                event,
                detail,
                now,
            )
            .map_err(err_str)?;

            let mut granted_dir = false;
            if let Some(att_ids) = answer_val.get("attachmentIds").and_then(Value::as_array) {
                for aid_val in att_ids {
                    let Some(aid) = aid_val.as_str() else {
                        continue;
                    };
                    let _ = state.db.write(|tx| {
                        tx.execute(
                            "update attachments set task_id = ?, message_id = ? where id = ?",
                            (task_id, msg_id, aid),
                        )?;
                        Ok(())
                    });
                    let is_folder = state
                        .db
                        .read(|conn| {
                            let mut stmt = conn.prepare("select kind from attachments where id = ?")?;
                            let mut rows = stmt.query((aid,))?;
                            match rows.next()? {
                                Some(r) => Ok(r.get::<_, String>(0)? == "folder"),
                                None => Ok(false),
                            }
                        })
                        .unwrap_or(false);
                    if is_folder {
                        granted_dir = true;
                    }
                }
            }

            if consumed_live {
                let _ = state.db.write(|tx| {
                    tx.execute(
                        "update task_messages set delivered_at = ? where id = ?",
                        (now, msg_id),
                    )?;
                    Ok(())
                });
                if let Ok(Some(task)) = state.db.get_task(task_id) {
                    if task.status == "awaiting_human" {
                        if let Ok(t_updated) = set_status(
                            &state.db,
                            task_id,
                            TaskStatus::Running,
                            StatusExtra {
                                assignee: Some(Some("agent".to_string())),
                                hold_reason: Some(None),
                                ..Default::default()
                            },
                            now,
                        ) {
                            let task_out = task_to_json(state, &t_updated);
                            state.broadcast(&json!({ "type": "task.changed", "task": task_out }));
                        }
                    }
                }
            } else {
                let mut debate_handled = false;
                if answered.origin == "request_directory" && option_ids.contains(&GRANT_ID) {
                    if apply_directory_grant_from_answer(state, answered, task_id, now) {
                        granted_dir = true;
                    }
                } else if answered.origin == "debate" {
                    let chosen = option_ids.first().copied();
                    let persist_verdict = |verdict: &str| {
                        if let Ok(Some(mut task)) = state.db.get_task(task_id) {
                            let mut debate: Value = task
                                .debate_json
                                .as_deref()
                                .and_then(|raw| serde_json::from_str(raw).ok())
                                .unwrap_or_else(|| json!({}));
                            if let Some(obj) = debate.as_object_mut() {
                                obj.insert("verdict".to_string(), json!(verdict));
                                if let Ok(serialized) = serde_json::to_string(&debate) {
                                    task.debate_json = Some(serialized);
                                    task.updated_at = now;
                                    let _ = state.db.update_task(&task);
                                }
                            }
                        }
                    };
                    match chosen {
                        Some("implement") | Some("execute") | Some("delegate") | Some("split") => {
                            let verdict = match chosen {
                                Some("delegate") | Some("split") => "split",
                                _ => "execute",
                            };
                            persist_verdict(verdict);
                            if let Ok(Some(task)) = state.db.get_task(task_id) {
                                if task.status == "awaiting_human" || task.status == "blocked" {
                                    let _ = set_status(
                                        &state.db,
                                        task_id,
                                        TaskStatus::Ready,
                                        StatusExtra {
                                            assignee: Some(None),
                                            hold_reason: Some(None),
                                            ..Default::default()
                                        },
                                        now,
                                    );
                                    let _ = admit(&state.db, task_id, now);
                                    if let Ok(Some(fresh)) = state.db.get_task(task_id) {
                                        let task_out = task_to_json(state, &fresh);
                                        state.broadcast(&json!({ "type": "task.changed", "task": task_out }));
                                    }
                                    state.nudge_scheduler();
                                } else {
                                    let task_out = task_to_json(state, &task);
                                    state.broadcast(&json!({ "type": "task.changed", "task": task_out }));
                                }
                            }
                            debate_handled = true;
                        }
                        Some("complete") => {
                            persist_verdict("complete");
                            if let Ok(t_updated) = set_status(
                                &state.db,
                                task_id,
                                TaskStatus::Completed,
                                StatusExtra {
                                    hold_reason: Some(Some(
                                        "debate converged and completed as report-only".to_string(),
                                    )),
                                    ..Default::default()
                                },
                                now,
                            ) {
                                let task_out = task_to_json(state, &t_updated);
                                state.broadcast(&json!({ "type": "task.changed", "task": task_out }));
                                crate::runtime::delegation::on_task_settled(state, task_id, now);
                            }
                            debate_handled = true;
                        }
                        Some("stop") => {
                            persist_verdict("stop");
                            if let Ok(t_updated) = set_status(
                                &state.db,
                                task_id,
                                TaskStatus::PausedUser,
                                StatusExtra {
                                    hold_reason: Some(Some(
                                        "the operator stopped the work after reading the debate's agreement"
                                            .to_string(),
                                    )),
                                    ..Default::default()
                                },
                                now,
                            ) {
                                let task_out = task_to_json(state, &t_updated);
                                state.broadcast(&json!({ "type": "task.changed", "task": task_out }));
                            }
                            debate_handled = true;
                        }
                        Some("discuss") => {
                            persist_verdict("discuss");
                            let has_followup = answer_val
                                .get("text")
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.trim().is_empty());
                            let _ = state.db.write(|tx| {
                                tx.execute(
                                    "update tasks set kind = 'conversation', updated_at = ? where id = ?",
                                    (now, task_id),
                                )?;
                                Ok(())
                            });
                            if has_followup {
                                let _ = set_status(
                                    &state.db,
                                    task_id,
                                    TaskStatus::Ready,
                                    StatusExtra {
                                        assignee: Some(None),
                                        hold_reason: Some(None),
                                        ..Default::default()
                                    },
                                    now,
                                );
                                let _ = admit(&state.db, task_id, now);
                                if let Ok(Some(fresh)) = state.db.get_task(task_id) {
                                    let task_out = task_to_json(state, &fresh);
                                    state.broadcast(&json!({ "type": "task.changed", "task": task_out }));
                                }
                                state.nudge_scheduler();
                            } else {
                                let _ = set_status(
                                    &state.db,
                                    task_id,
                                    TaskStatus::PausedUser,
                                    StatusExtra {
                                        hold_reason: Some(None),
                                        ..Default::default()
                                    },
                                    now,
                                );
                                if let Ok(Some(fresh)) = state.db.get_task(task_id) {
                                    let task_out = task_to_json(state, &fresh);
                                    state.broadcast(&json!({ "type": "task.changed", "task": task_out }));
                                }
                            }
                            debate_handled = true;
                        }
                        _ => {}
                    }
                }

                if !debate_handled && answered.parked_at.is_some() {
                    if let Ok(Some(task)) = state.db.get_task(task_id) {
                        if task.status == "awaiting_human" {
                            let _ = state.db.write(|tx| {
                                tx.execute(
                                    "update runs
                                        set ended_at = coalesce(ended_at, ?),
                                            outcome = coalesce(outcome, 'terminated'),
                                            note = coalesce(note, 'task requeued for continuation')
                                      where task_id = ? and ended_at is null",
                                    (now, task_id),
                                )?;
                                Ok(())
                            });
                            crate::runtime::turn_handler::close_ended_sessions_for_task(state, task_id, now);
                            if granted_dir {
                                for sess in state.sessions.list_live() {
                                    if sess.task_id.as_deref() == Some(task_id.as_str()) {
                                        state.sessions.close_session(&sess.session_id);
                                    }
                                }
                            }
                            let _ = set_status(
                                &state.db,
                                task_id,
                                TaskStatus::Ready,
                                StatusExtra {
                                    hold_reason: Some(None),
                                    hold_until: Some(None),
                                    ..Default::default()
                                },
                                now,
                            );
                            let _ = admit(&state.db, task_id, now);
                            if let Ok(Some(fresh)) = state.db.get_task(task_id) {
                                let task_out = task_to_json(state, &fresh);
                                state.broadcast(&json!({ "type": "task.changed", "task": task_out }));
                            }
                            state.nudge_scheduler();
                        }
                    }
                }
            }
        }
    }

    if let Some(obj) = out.as_object_mut() {
        obj.insert("ok".to_string(), Value::Bool(true));
        obj.insert("answered".to_string(), Value::Bool(true));
    }
    Ok(out)
}

fn rpc_approval_list(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let task_id = opt_str(params, "taskId");
    let rows = load_open_approvals(state, task_id)?;
    serde_json::to_value(rows).map_err(err_str)
}

fn rpc_approval_list_rules(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = opt_str(params, "projectId").filter(|s| !s.trim().is_empty());
    let rows = list_rules(&state.db, project_id).map_err(err_str)?;
    serde_json::to_value(rows).map_err(err_str)
}

fn rpc_approval_add_rule(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let (tool, raw_pattern) = if let Some(text) = opt_str(params, "text") {
        parse_rule_text(text)
            .ok_or_else(|| format!("'{text}' is not a rule — expected e.g. Bash(npm test)"))?
    } else {
        let tool = req_str(params, "tool")?.to_string();
        let pattern = req_str(params, "pattern")?.to_string();
        (tool, pattern)
    };

    let effect_raw = req_str(params, "effect")?;
    let effect = RuleEffect::parse(effect_raw).map_err(err_str)?;

    let scope_is_global = opt_str(params, "scope")
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("global"));
    let project_id = if scope_is_global {
        None
    } else {
        opt_str(params, "projectId")
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let created_by = opt_str(params, "createdBy").unwrap_or("human");
    let pattern = normalize_workspace_target(state, project_id, &raw_pattern);

    let rule = add_rule(
        &state.db,
        project_id,
        &tool,
        &pattern,
        effect,
        created_by,
        now_ms(),
    )
    .map_err(err_str)?;
    let out = serde_json::to_value(&rule).map_err(err_str)?;
    state.broadcast(&json!({ "type": "approval.ruleChanged", "rule": out }));
    Ok(out)
}

fn rpc_approval_answer(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let raw_decision = opt_str(params, "decision")
        .or_else(|| opt_str(params, "answer"))
        .ok_or_else(|| "missing string 'decision' param".to_string())?;
    let decision = match raw_decision.trim().to_ascii_lowercase().as_str() {
        "allow" => "allow",
        "allow_always" | "always" => "allow_always",
        "deny" => "deny",
        other => {
            return Err(format!(
                "invalid approval decision '{other}'; expected allow, allow_always, or deny"
            ));
        }
    };
    let answered_by = opt_str(params, "answeredBy").unwrap_or("human");

    let existing = get_approval_record(state, id)?
        .ok_or_else(|| format!("approval '{id}' not found"))?;
    if existing.answered_at.is_some() {
        return serde_json::to_value(&existing).map_err(err_str);
    }

    let now = now_ms();
    if decision == "allow_always" {
        let raw_pattern = existing
            .target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("*");
        let pattern =
            normalize_workspace_target(state, existing.project_id.as_deref(), raw_pattern);
        let rule = add_rule(
            &state.db,
            existing.project_id.as_deref(),
            &existing.tool,
            &pattern,
            RuleEffect::Allow,
            answered_by,
            now,
        )
        .map_err(err_str)?;
        let rule_val = serde_json::to_value(&rule).map_err(err_str)?;
        state.broadcast(&json!({ "type": "approval.ruleChanged", "rule": rule_val }));
    }

    let ok = answer_approval(&state.db, id, decision, answered_by, now).map_err(err_str)?;
    if !ok {
        let latest = get_approval_record(state, id)?
            .ok_or_else(|| format!("approval '{id}' not found"))?;
        return serde_json::to_value(&latest).map_err(err_str);
    }

    let waiter_key = format!("{APPROVAL_WAITER_PREFIX}{id}");
    if let Ok(mut waiters) = state.question_waiters.lock() {
        if let Some(tx) = waiters.remove(&waiter_key) {
            let reply_decision = if decision == "deny" { "deny" } else { "allow" };
            let _ = tx.send(json!({ "decision": reply_decision }));
        }
    }

    let updated = get_approval_record(state, id)?
        .ok_or_else(|| format!("approval '{id}' vanished after answer"))?;
    let out = serde_json::to_value(&updated).map_err(err_str)?;
    state.broadcast(&json!({
        "type": "approval.answered",
        "approval": out,
        "id": id,
        "answer": decision,
        "decision": decision,
    }));
    Ok(out)
}

fn rpc_approval_evaluate(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let tool = req_str(params, "tool")?;
    let target = opt_str(params, "target");
    let project_id = opt_str(params, "projectId").filter(|s| !s.trim().is_empty());
    let workspace_root = opt_str(params, "workspaceRoot").filter(|s| !s.trim().is_empty());
    let eval = evaluate_approval(state, project_id, tool, target, workspace_root)?;
    let result_label = match eval.effect {
        RuleEffect::Allow => "auto_allow",
        RuleEffect::Deny => "auto_deny",
        RuleEffect::Ask => "escalate",
    };
    Ok(json!({
        "result": result_label,
        "effect": eval.effect.as_str(),
        "matchedRule": eval.matched_rule,
    }))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use tokio::sync::{broadcast, watch};
    use uuid::Uuid;
    use warmstart_adapters::AdapterRegistry;
    use warmstart_cost::CostModelCatalog;
    use warmstart_db::{Db, NewProject};
    use warmstart_runner::{AgentTokenStore, SessionRegistry};

    use super::*;
    use crate::performance::TimingMetrics;
    use crate::rpc::ops_ext;

    struct TestEnv {
        dir: PathBuf,
        state: RpcState,
    }

    impl TestEnv {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "warmstart-workflow-test-{tag}-{}-{}",
                std::process::id(),
                Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            let db = Arc::new(Db::open(dir.join("warmstart.db")).expect("open db"));
            let cost_models = Arc::new(CostModelCatalog::default());
            let adapters = Arc::new(AdapterRegistry::builtin());
            let agent_tokens = Arc::new(AgentTokenStore::new());
            let sessions = Arc::new(SessionRegistry::new(agent_tokens, Some(Arc::clone(&db))));
            let timings = Arc::new(TimingMetrics::default());
            let (events_tx, _) = broadcast::channel(64);
            let (shutdown_tx, _) = watch::channel(false);
            let state = RpcState::new(
                db,
                cost_models,
                adapters,
                sessions,
                timings,
                events_tx,
                "0.3.18-test".to_string(),
                now_ms(),
                shutdown_tx,
                dir.clone(),
            );
            Self { dir, state }
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn parse_rule_text_covers_shorthand_and_invalid_inputs() {
        assert_eq!(
            parse_rule_text("Bash(npm test)"),
            Some(("Bash".to_string(), "npm test".to_string()))
        );
        assert_eq!(
            parse_rule_text("Bash(git push *)"),
            Some(("Bash".to_string(), "git push *".to_string()))
        );
        assert_eq!(
            parse_rule_text("AskUserQuestion(*)"),
            Some(("AskUserQuestion".to_string(), "*".to_string()))
        );
        assert_eq!(
            parse_rule_text("Edit"),
            Some(("Edit".to_string(), "*".to_string()))
        );
        assert_eq!(
            parse_rule_text("Bash()"),
            Some(("Bash".to_string(), "*".to_string()))
        );
        assert_eq!(
            parse_rule_text("  Bash(  echo (hi)  )  "),
            Some(("Bash".to_string(), "echo (hi)".to_string()))
        );
        assert_eq!(
            parse_rule_text("*(foo)"),
            Some(("*".to_string(), "foo".to_string()))
        );
        assert_eq!(parse_rule_text("*"), Some(("*".to_string(), "*".to_string())));

        assert_eq!(parse_rule_text(""), None);
        assert_eq!(parse_rule_text("   "), None);
        assert_eq!(parse_rule_text("123(foo)"), None);
        assert_eq!(parse_rule_text("Bash(foo"), None);
        assert_eq!(parse_rule_text("Bash(foo) extra"), None);
        assert_eq!(parse_rule_text("Bash)"), None);
        assert_eq!(parse_rule_text("Bash(a)b"), None);
    }

    #[test]
    fn matches_approval_pattern_allows_star_across_slashes() {
        assert!(matches_approval_pattern("*", ""));
        assert!(matches_approval_pattern("*", "a/b/c"));
        assert!(matches_approval_pattern("npm test", "npm test"));
        assert!(!matches_approval_pattern("npm test", "npm test --watch"));
        assert!(matches_approval_pattern("git push *", "git push origin main"));
        assert!(matches_approval_pattern(
            "git push *",
            "git push origin feat/my-branch"
        ));
        assert!(matches_approval_pattern("scripts/**", "scripts/a/b/build.sh"));
        assert!(matches_approval_pattern("file?.txt", "file1.txt"));
        assert!(!matches_approval_pattern("file?.txt", "file12.txt"));
        assert!(matches_approval_pattern(
            "src/daemon/*.ts",
            r"src\daemon\approvals.ts"
        ));
    }

    #[test]
    fn add_rule_accepts_text_shorthand_explicit_fields_and_global_scope() {
        let env = TestEnv::new("add-rule");
        let mut p = env
            .state
            .db
            .insert_project(&NewProject {
                id: "proj-1".to_string(),
                name: "Demo".to_string(),
                root: env.dir.to_string_lossy().into_owned(),
                vcs: "git".to_string(),
                created_at: now_ms(),
            })
            .expect("create project");
        p.config_json = json!({
            "policy": {
                "workspaceRoot": env.dir.join("worktrees").to_string_lossy().into_owned()
            }
        })
        .to_string();
        env.state.db.update_project(&p).expect("update project");

        let r1 = dispatch(
            &env.state,
            "approval.addRule",
            Some(&json!({ "text": "Bash(npm test)", "effect": "allow" })),
        )
        .expect("addRule shorthand");
        assert_eq!(r1["tool"], "Bash");
        assert_eq!(r1["pattern"], "npm test");
        assert_eq!(r1["effect"], "allow");
        assert!(r1["projectId"].is_null());

        let r2 = dispatch(
            &env.state,
            "approval.addRule",
            Some(&json!({
                "tool": "bash",
                "pattern": "git status",
                "effect": "allow",
                "projectId": p.id,
            })),
        )
        .expect("addRule explicit");
        assert_eq!(r2["tool"], "bash");
        assert_eq!(r2["pattern"], "git status");
        assert_eq!(r2["projectId"], p.id);

        // `scope: "global"` overrides `projectId`.
        let r3 = dispatch(
            &env.state,
            "approval.addRule",
            Some(&json!({
                "text": "Bash(git push *)",
                "effect": "deny",
                "scope": "global",
                "projectId": p.id,
            })),
        )
        .expect("addRule global scope");
        assert!(r3["projectId"].is_null());
        assert_eq!(r3["effect"], "deny");

        // Workspace slot normalization applies on project-scoped rules.
        let ws_cmd = format!(
            "cd \"{}/ws1\" && npm test",
            env.dir.join("worktrees").to_string_lossy()
        );
        let r4 = dispatch(
            &env.state,
            "approval.addRule",
            Some(&json!({
                "text": format!("Bash({ws_cmd})"),
                "effect": "allow",
                "projectId": p.id,
            })),
        )
        .expect("addRule workspace normalize");
        assert_eq!(r4["pattern"], "cd \"<workspace>\" && npm test");

        // Invalid shorthand text is rejected cleanly.
        assert!(dispatch(
            &env.state,
            "approval.addRule",
            Some(&json!({ "text": "not a rule(", "effect": "allow" })),
        )
        .is_err());
    }

    #[test]
    fn evaluate_and_request_enforce_deny_wins_and_keep_auto_resolved_out_of_queue() {
        let env = TestEnv::new("deny-wins");
        let mut p = env
            .state
            .db
            .insert_project(&NewProject {
                id: "proj-eval".to_string(),
                name: "Eval".to_string(),
                root: env.dir.to_string_lossy().into_owned(),
                vcs: "git".to_string(),
                created_at: now_ms(),
            })
            .expect("create project");
        p.config_json = json!({
            "policy": {
                "denyRules": ["Bash(rm -rf *)"],
                "allowRules": ["Bash(cargo test *)"],
            }
        })
        .to_string();
        env.state.db.update_project(&p).expect("update project");

        // Project allow rule -> immediate allow, nothing queued.
        let allow_eval = dispatch(
            &env.state,
            "approval.evaluate",
            Some(&json!({
                "projectId": p.id,
                "tool": "Bash",
                "target": "cargo test --workspace",
            })),
        )
        .expect("eval allow");
        assert_eq!(allow_eval["result"], "auto_allow");

        dispatch(
            &env.state,
            "approval.addRule",
            Some(&json!({ "text": "Bash(git push *)", "effect": "allow" })),
        )
        .expect("allow git push");
        dispatch(
            &env.state,
            "approval.addRule",
            Some(&json!({ "text": "Bash(git push *)", "effect": "deny" })),
        )
        .expect("deny git push");

        let denied = ops_ext::dispatch(
            &env.state,
            "approval.request",
            Some(&json!({
                "sessionId": "s1",
                "origin": "permission_prompt",
                "tool": "Bash",
                "target": "git push origin feat/x",
                "summary": "Bash: git push origin feat/x",
            })),
        )
        .expect("request denied");
        assert_eq!(denied["decision"], "deny");

        let open = dispatch(&env.state, "approval.list", None).expect("list approvals");
        assert_eq!(open.as_array().unwrap().len(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interactive_approval_blocks_until_answer_and_always_persists_rule() {
        let env = TestEnv::new("interactive-appr");

        // 1. Unmatched request blocks until answered `deny`.
        let st1 = env.state.clone();
        let req1 = tokio::spawn(async move {
            ops_ext::dispatch(
                &st1,
                "approval.request",
                Some(&json!({
                    "sessionId": "s-int",
                    "origin": "permission_prompt",
                    "tool": "Bash",
                    "target": "git push --force origin main",
                    "summary": "Bash: git push --force origin main",
                    "waitTimeoutMs": 5_000,
                })),
            )
            .expect("req1")
        });

        let mut pending1_id = None;
        for _ in 0..50 {
            let open = dispatch(&env.state, "approval.list", None).unwrap();
            if let Some(item) = open
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["summary"].as_str().unwrap_or("").contains("git push"))
            {
                pending1_id = item["id"].as_str().map(ToOwned::to_owned);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let pending1_id = pending1_id.expect("pending approval visible");
        let ans1 = dispatch(
            &env.state,
            "approval.answer",
            Some(&json!({ "id": pending1_id, "decision": "deny" })),
        )
        .expect("answer deny");
        assert_eq!(ans1["answer"], "deny");
        let res1 = req1.await.expect("join req1");
        assert_eq!(res1["decision"], "deny");

        // 2. `allow_always` answers caller and persists a rule for repeat calls.
        let st2 = env.state.clone();
        let req2 = tokio::spawn(async move {
            ops_ext::dispatch(
                &st2,
                "approval.request",
                Some(&json!({
                    "sessionId": "s-int",
                    "origin": "permission_prompt",
                    "tool": "Bash",
                    "target": "npx tsc --noEmit",
                    "summary": "Bash: npx tsc --noEmit",
                    "waitTimeoutMs": 5_000,
                })),
            )
            .expect("req2")
        });

        let mut tsc_id = None;
        for _ in 0..50 {
            let open = dispatch(&env.state, "approval.list", None).unwrap();
            if let Some(item) = open
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["summary"].as_str().unwrap_or("").contains("tsc"))
            {
                tsc_id = item["id"].as_str().map(ToOwned::to_owned);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let tsc_id = tsc_id.expect("tsc approval visible");
        dispatch(
            &env.state,
            "approval.answer",
            Some(&json!({ "id": tsc_id, "decision": "allow_always" })),
        )
        .expect("answer allow_always");
        assert_eq!(req2.await.expect("join req2")["decision"], "allow");

        // Repeat request resolves immediately without queueing.
        let repeat = ops_ext::dispatch(
            &env.state,
            "approval.request",
            Some(&json!({
                "sessionId": "s-int",
                "origin": "permission_prompt",
                "tool": "Bash",
                "target": "npx tsc --noEmit",
                "summary": "Bash: npx tsc --noEmit",
                "waitTimeoutMs": 5_000,
            })),
        )
        .expect("repeat");
        assert_eq!(repeat["decision"], "allow");
        assert_eq!(
            dispatch(&env.state, "approval.list", None)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            0
        );

        // 3. `AskUserQuestion` with unexpected empty target works as permission prompt.
        dispatch(
            &env.state,
            "approval.addRule",
            Some(&json!({ "text": "AskUserQuestion(*)", "effect": "allow" })),
        )
        .expect("addRule AskUserQuestion");
        let ask_q = ops_ext::dispatch(
            &env.state,
            "approval.request",
            Some(&json!({
                "sessionId": "s-int",
                "origin": "permission_prompt",
                "tool": "AskUserQuestion",
                "target": "",
                "summary": "AskUserQuestion",
            })),
        )
        .expect("AskUserQuestion fallback");
        assert_eq!(ask_q["decision"], "allow");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn question_ask_list_and_answer_roundtrip_parses_options_and_unblocks() {
        let env = TestEnv::new("questions-rt");
        let st = env.state.clone();
        let ask_handle = tokio::spawn(async move {
            dispatch(
                &st,
                "question.ask",
                Some(&json!({
                    "sessionId": "s-q",
                    "origin": "ask_human",
                    "kind": "choice",
                    "header": "Auth approach",
                    "question": "Which auth?",
                    "options": [
                        { "id": "opt1", "label": "OAuth", "detail": "No password storage." },
                        { "id": "opt2", "label": "Session cookies" }
                    ],
                    "waitTimeoutMs": 5_000,
                })),
            )
            .expect("question.ask")
        });

        let mut q_id = None;
        for _ in 0..50 {
            let qs = dispatch(&env.state, "question.list", None).unwrap();
            if let Some(q) = qs.as_array().unwrap().first() {
                assert_eq!(q["options"][0]["detail"], "No password storage.");
                q_id = q["id"].as_str().map(ToOwned::to_owned);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let q_id = q_id.expect("question visible");

        dispatch(
            &env.state,
            "question.answer",
            Some(&json!({
                "id": q_id,
                "optionIds": ["opt2"],
                "text": "keep table small",
            })),
        )
        .expect("question.answer");

        let resolution = ask_handle.await.expect("join ask");
        assert_eq!(resolution["status"], "answered");
        let reply = resolution["reply"].as_str().unwrap();
        assert!(reply.contains("Session cookies"), "reply={reply}");
        assert!(reply.contains("keep table small"), "reply={reply}");
        assert_eq!(
            dispatch(&env.state, "question.list", None)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }
}
