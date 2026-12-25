//! Approval rules, deny-wins glob policy evaluation, and approval record lifecycle.
//!
//! Ported from `src/daemon/approvals.ts`.

use serde::{Deserialize, Serialize};
use warmstart_db::Db;

use crate::{new_id, Result, WorkflowError};

/// Token expanded to a task's workspace root when evaluating path rules.
pub const WORKSPACE_TOKEN: &str = "$WORKSPACE";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleEffect {
    Allow,
    Deny,
    Ask,
}

impl RuleEffect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Ask => "ask",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "allow" => Ok(Self::Allow),
            "deny" => Ok(Self::Deny),
            "ask" => Ok(Self::Ask),
            other => Err(WorkflowError::InvalidInput(format!(
                "unknown approval rule effect: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRule {
    pub id: String,
    pub project_id: Option<String>,
    pub tool: String,
    pub pattern: String,
    pub effect: RuleEffect,
    pub created_by: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalEvaluation {
    pub effect: RuleEffect,
    pub matched_rule_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRecord {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    pub project_id: Option<String>,
    pub origin: String,
    pub tool: String,
    pub target: Option<String>,
    pub summary: String,
    pub policy_result: String,
    pub matched_rule: Option<String>,
    pub asked_at: i64,
    pub deadline_at: Option<i64>,
    pub escalate_after_ms: i64,
    pub answered_at: Option<i64>,
    pub answer: Option<String>,
    pub answered_by: Option<String>,
    pub escalated_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct NewApprovalInput {
    pub id: Option<String>,
    pub session_id: String,
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    pub project_id: Option<String>,
    pub origin: String,
    pub tool: String,
    pub target: Option<String>,
    pub summary: String,
    pub policy_result: RuleEffect,
    pub matched_rule: Option<String>,
    pub deadline_at: Option<i64>,
    pub escalate_after_ms: i64,
}

/// Normalize path separators to `/` and trim whitespace.
pub fn normalize_target(input: &str) -> String {
    input.trim().replace('\\', "/")
}

/// Match `target` against a glob `pattern` supporting `*` (single segment / non-`/`)
/// and `**` (any characters including `/`).
///
/// On Windows comparisons are ASCII case-insensitive.
pub fn matches_pattern(pattern: &str, target: &str) -> bool {
    let p_norm = normalize_target(pattern);
    let t_norm = normalize_target(target);

    let (p_str, t_str) = if cfg!(windows) {
        (p_norm.to_ascii_lowercase(), t_norm.to_ascii_lowercase())
    } else {
        (p_norm, t_norm)
    };

    glob_match(p_str.as_bytes(), t_str.as_bytes())
}

fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<(usize, bool)> = None; // (pattern index after star(s), is_double_star)
    let mut star_match_ti = 0usize;

    while ti < text.len() {
        if pi < pattern.len() && pattern[pi] == b'*' {
            let mut is_double = false;
            while pi < pattern.len() && pattern[pi] == b'*' {
                if pi + 1 < pattern.len() && pattern[pi + 1] == b'*' {
                    is_double = true;
                    pi += 2;
                } else {
                    pi += 1;
                }
            }
            // If `**/` is followed by empty text segment, let backtracking handle it naturally.
            star_idx = Some((pi, is_double));
            star_match_ti = ti;
        } else if pi < pattern.len() && (pattern[pi] == b'?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some((next_pi, is_double)) = star_idx {
            if !is_double && text[star_match_ti] == b'/' {
                return false;
            }
            star_match_ti += 1;
            ti = star_match_ti;
            pi = next_pi;
        } else {
            return false;
        }
    }

    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }

    pi == pattern.len()
}

fn expand_workspace_token(pattern: &str, workspace_root: Option<&str>) -> String {
    if let Some(root) = workspace_root {
        let norm_root = normalize_target(root).trim_end_matches('/').to_string();
        pattern.replace(WORKSPACE_TOKEN, &norm_root)
    } else {
        pattern.to_string()
    }
}

/// Insert a new approval rule into `approval_rules`.
pub fn add_rule(
    db: &Db,
    project_id: Option<&str>,
    tool: &str,
    pattern: &str,
    effect: RuleEffect,
    created_by: &str,
    now_ms: i64,
) -> Result<ApprovalRule> {
    if tool.trim().is_empty() {
        return Err(WorkflowError::InvalidInput("rule tool must not be empty".into()));
    }
    if pattern.trim().is_empty() {
        return Err(WorkflowError::InvalidInput(
            "rule pattern must not be empty".into(),
        ));
    }
    let id = new_id("rule");
    let tool = tool.trim().to_string();
    let pattern = pattern.trim().to_string();
    let created_by = created_by.to_string();
    let project_id_owned = project_id.map(ToOwned::to_owned);

    db.write(|tx| {
        tx.execute(
            "insert into approval_rules
                (id, project_id, tool, pattern, effect, created_by, created_at)
             values (?, ?, ?, ?, ?, ?, ?)",
            (
                &id,
                &project_id_owned,
                &tool,
                &pattern,
                effect.as_str(),
                &created_by,
                now_ms,
            ),
        )?;
        Ok(())
    })?;

    Ok(ApprovalRule {
        id,
        project_id: project_id_owned,
        tool,
        pattern,
        effect,
        created_by,
        created_at: now_ms,
    })
}

/// List approval rules. When `project_id` is `Some`, includes both global rules
/// (`project_id IS NULL`) and rules scoped to that project.
pub fn list_rules(db: &Db, project_id: Option<&str>) -> Result<Vec<ApprovalRule>> {
    let rows_out = db.read(|conn| {
        let mut out = Vec::new();
        if let Some(pid) = project_id {
            let mut stmt = conn.prepare(
                "select id, project_id, tool, pattern, effect, created_by, created_at
                   from approval_rules
                  where project_id is null or project_id = ?
                  order by created_at asc, id asc",
            )?;
            let mut rows = stmt.query((pid,))?;
            while let Some(row) = rows.next()? {
                let effect_str: String = row.get(4)?;
                out.push((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    effect_str,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                ));
            }
        } else {
            let mut stmt = conn.prepare(
                "select id, project_id, tool, pattern, effect, created_by, created_at
                   from approval_rules
                  where project_id is null
                  order by created_at asc, id asc",
            )?;
            let mut rows = stmt.query(())?;
            while let Some(row) = rows.next()? {
                let effect_str: String = row.get(4)?;
                out.push((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    effect_str,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                ));
            }
        }
        Ok(out)
    })?;

    let mut rules = Vec::with_capacity(rows_out.len());
    for (id, pid, tool, pattern, effect_str, created_by, created_at) in rows_out {
        rules.push(ApprovalRule {
            id,
            project_id: pid,
            tool,
            pattern,
            effect: RuleEffect::parse(&effect_str)?,
            created_by,
            created_at,
        });
    }
    Ok(rules)
}

/// Remove an approval rule by ID. Returns `true` if a row was deleted.
pub fn remove_rule(db: &Db, rule_id: &str) -> Result<bool> {
    let deleted = db.write(|tx| Ok(tx.execute("delete from approval_rules where id = ?", (rule_id,))?))?;
    Ok(deleted > 0)
}

/// Evaluate whether `(tool, target)` is allowed, denied, or requires asking.
///
/// Precedence: **deny-wins** — any matching `deny` rule overrides every `allow` or `ask` rule;
/// next any matching `ask` rule; next any matching `allow` rule; default is `ask`.
pub fn evaluate(
    db: &Db,
    project_id: Option<&str>,
    tool: &str,
    target: Option<&str>,
    workspace_root: Option<&str>,
) -> Result<ApprovalEvaluation> {
    let rules = list_rules(db, project_id)?;
    let normalized_target = target.map(normalize_target).unwrap_or_default();

    let mut first_ask: Option<String> = None;
    let mut first_allow: Option<String> = None;

    for rule in rules {
        if rule.tool != "*" && !rule.tool.eq_ignore_ascii_case(tool) {
            continue;
        }
        let expanded = expand_workspace_token(&rule.pattern, workspace_root);
        let matched = if expanded.contains(WORKSPACE_TOKEN) {
            false
        } else {
            matches_pattern(&expanded, &normalized_target)
        };
        if !matched {
            continue;
        }
        match rule.effect {
            RuleEffect::Deny => {
                return Ok(ApprovalEvaluation {
                    effect: RuleEffect::Deny,
                    matched_rule_id: Some(rule.id),
                });
            }
            RuleEffect::Ask => {
                if first_ask.is_none() {
                    first_ask = Some(rule.id);
                }
            }
            RuleEffect::Allow => {
                if first_allow.is_none() {
                    first_allow = Some(rule.id);
                }
            }
        }
    }

    if let Some(id) = first_ask {
        return Ok(ApprovalEvaluation {
            effect: RuleEffect::Ask,
            matched_rule_id: Some(id),
        });
    }
    if let Some(id) = first_allow {
        return Ok(ApprovalEvaluation {
            effect: RuleEffect::Allow,
            matched_rule_id: Some(id),
        });
    }
    Ok(ApprovalEvaluation {
        effect: RuleEffect::Ask,
        matched_rule_id: None,
    })
}

/// Record a new approval decision or pending prompt in `approvals`.
pub fn record_approval(db: &Db, input: NewApprovalInput, now_ms: i64) -> Result<ApprovalRecord> {
    let id = input.id.unwrap_or_else(|| new_id("appr"));
    let policy_str = input.policy_result.as_str().to_string();

    db.write(|tx| {
        tx.execute(
            "insert into approvals
                (id, session_id, run_id, task_id, project_id, origin, tool, target,
                 summary, policy_result, matched_rule, asked_at, deadline_at, escalate_after_ms)
             values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            (
                &id,
                &input.session_id,
                &input.run_id,
                &input.task_id,
                &input.project_id,
                &input.origin,
                &input.tool,
                &input.target,
                &input.summary,
                &policy_str,
                &input.matched_rule,
                now_ms,
                input.deadline_at,
                input.escalate_after_ms,
            ),
        )?;
        Ok(())
    })?;

    Ok(ApprovalRecord {
        id,
        session_id: input.session_id,
        run_id: input.run_id,
        task_id: input.task_id,
        project_id: input.project_id,
        origin: input.origin,
        tool: input.tool,
        target: input.target,
        summary: input.summary,
        policy_result: policy_str,
        matched_rule: input.matched_rule,
        asked_at: now_ms,
        deadline_at: input.deadline_at,
        escalate_after_ms: input.escalate_after_ms,
        answered_at: None,
        answer: None,
        answered_by: None,
        escalated_at: None,
    })
}

/// Answer an open approval prompt. Returns `false` if already answered or missing.
pub fn answer_approval(
    db: &Db,
    id: &str,
    answer: &str,
    answered_by: &str,
    now_ms: i64,
) -> Result<bool> {
    let changed = db.write(|tx| {
        Ok(tx.execute(
            "update approvals
                set answer = ?, answered_by = ?, answered_at = ?
              where id = ? and answered_at is null",
            (answer, answered_by, now_ms, id),
        )?)
    })?;
    Ok(changed > 0)
}

/// List unanswered approvals, optionally scoped to a single task.
pub fn open_approvals(db: &Db, task_id: Option<&str>) -> Result<Vec<ApprovalRecord>> {
    let records = db.read(|conn| {
        let mut out = Vec::new();
        if let Some(tid) = task_id {
            let mut stmt = conn.prepare(
                "select id, session_id, run_id, task_id, project_id, origin, tool, target,
                        summary, policy_result, matched_rule, asked_at, deadline_at,
                        escalate_after_ms, answered_at, answer, answered_by, escalated_at
                   from approvals
                  where task_id = ? and answered_at is null
                  order by asked_at asc, id asc",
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
                "select id, session_id, run_id, task_id, project_id, origin, tool, target,
                        summary, policy_result, matched_rule, asked_at, deadline_at,
                        escalate_after_ms, answered_at, answer, answered_by, escalated_at
                   from approvals
                  where answered_at is null
                  order by asked_at asc, id asc",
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
    })?;
    Ok(records)
}

/// Void every open approval belonging to `task_id` (used when a task is deleted).
pub fn void_for_task(db: &Db, task_id: &str, now_ms: i64) -> Result<usize> {
    let changed = db.write(|tx| {
        Ok(tx.execute(
            "update approvals
                set answered_at = ?, answered_by = 'system:deleted', answer = 'deny'
              where task_id = ? and answered_at is null",
            (now_ms, task_id),
        )?)
    })?;
    Ok(changed)
}
