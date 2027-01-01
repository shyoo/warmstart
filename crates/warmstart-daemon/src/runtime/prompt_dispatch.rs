//! Live prompt assembly, workspace claiming, and session dispatch for planned tasks.
//!
//! Mirrors `src/daemon/prompt.ts` and the dispatch path of `src/daemon/scheduler.ts`:
//! - A contended resource (trunk lease or workspace pool) is a hold, never a failure.
//! - Spawned CLIs always receive `warmstart_os::spawn_env()` (scrubbed `CLAUDE*`/`ANTHROPIC_*`)
//!   plus a per-session `/agent` bearer token minted by `warmstart-runner`.
//! - Spawn/write failures release any acquired trunk lease and close out the run row cleanly.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_adapters::{
    Attachment as AdapterAttachment, AttachmentKind, DecodeOptions, PlanContext, SpawnRequest,
    Transport,
};
use warmstart_db::{NewRun, NewSession, Project, Task};
use warmstart_os::same_path;
use warmstart_protocol::TaskStatus;
use warmstart_runner::{OutputFraming, StreamSpawnSpec};
use warmstart_vcs::{
    resolve_workspace_mode, GitBackend, JjBackend, VcsBackend, WorkspaceMode, WorktreePool,
};
use warmstart_workflow::lifecycle::{admit, set_status, StatusExtra};
use warmstart_workflow::{parse_status, status_to_str};

use super::{RuntimeTracker, WorkspaceLeaseGuard};
use crate::performance::now_ms;
use crate::rpc::tasks::task_to_json;
use crate::rpc::RpcState;

const MAX_SLUG_CHARS: usize = 40;
const MAX_PRIOR_MESSAGES: usize = 5;
const MAX_RECAP_CHARS: usize = 1_200;

/// Options overriding binary resolution or workspace mode (primarily for tests).
#[derive(Debug, Clone, Default)]
pub struct DispatchOptions {
    pub binary_override: Option<PathBuf>,
    pub extra_args: Vec<String>,
    pub is_trunk_override: Option<bool>,
}

/// Workspace checkout claimed for one task dispatch.
#[derive(Debug, Clone)]
pub struct ClaimedWorkspace {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub is_trunk: bool,
    pub pool_slots: Vec<PathBuf>,
}

/// A contended workspace resource hold (never a task failure).
#[derive(Debug, Clone)]
pub struct WorkspaceHold {
    pub reason: String,
}

impl fmt::Display for WorkspaceHold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

/// Result of a live task dispatch.
#[derive(Debug, Clone)]
pub struct DispatchOutcome {
    pub task_id: String,
    pub run_id: String,
    pub session_id: String,
    pub worker_id: String,
    pub workspace_path: PathBuf,
    pub branch: Option<String>,
    pub is_trunk: bool,
    pub warm_resume: bool,
}

struct MessageRow {
    id: i64,
    role: String,
    text: String,
    event: Option<String>,
    detail: Option<String>,
    delivered_at: Option<i64>,
}

struct AttachmentRow {
    kind: String,
    media_type: String,
    file: String,
    message_id: Option<i64>,
}

struct PriorRunRow {
    id: String,
    outcome: Option<String>,
    note: Option<String>,
    ended_at: Option<i64>,
}

fn load_task_messages(state: &RpcState, task_id: &str) -> Vec<MessageRow> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, role, text, event, detail, delivered_at
                   from task_messages
                  where task_id = ?
                  order by coalesce(sort_order, id) asc, id asc",
            )?;
            let mut out = Vec::new();
            let mut rows = stmt.query((task_id,))?;
            while let Some(r) = rows.next()? {
                out.push(MessageRow {
                    id: r.get(0)?,
                    role: r.get(1)?,
                    text: r.get(2)?,
                    event: r.get(3)?,
                    detail: r.get(4)?,
                    delivered_at: r.get(5)?,
                });
            }
            Ok(out)
        })
        .unwrap_or_default()
}

fn load_task_attachments(state: &RpcState, task_id: &str) -> Vec<AttachmentRow> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select kind, media_type, file, message_id
                   from attachments
                  where task_id = ?
                  order by created_at asc",
            )?;
            let mut out = Vec::new();
            let mut rows = stmt.query((task_id,))?;
            while let Some(r) = rows.next()? {
                out.push(AttachmentRow {
                    kind: r.get(0)?,
                    media_type: r.get(1)?,
                    file: r.get(2)?,
                    message_id: r.get(3)?,
                });
            }
            Ok(out)
        })
        .unwrap_or_default()
}

pub(crate) fn resolve_attachment_path(state: &RpcState, task_id: &str, file: &str) -> PathBuf {
    let p = Path::new(file);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        state
            .data_dir
            .join("attachments")
            .join(task_id)
            .join(file)
    }
}

fn push_unique_dir(out: &mut Vec<PathBuf>, dir: PathBuf) {
    if !out.iter().any(|existing| same_path(existing, &dir)) {
        out.push(dir);
    }
}

fn load_granted_dirs(
    state: &RpcState,
    task_id: &str,
    attachments: &[AttachmentRow],
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for att in attachments {
        if att.kind == "folder" && !att.file.trim().is_empty() {
            push_unique_dir(&mut dirs, PathBuf::from(&att.file));
        }
    }

    // `task_dir_grants` may not exist in older baselines; fail gracefully if absent or empty.
    let db_grants: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select path from task_dir_grants where task_id = ?")?;
            let mut out = Vec::new();
            let mut rows = stmt.query((task_id,))?;
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .unwrap_or_default();

    for path in db_grants {
        if !path.trim().is_empty() {
            push_unique_dir(&mut dirs, PathBuf::from(path));
        }
    }

    dirs
}

fn load_prior_runs(state: &RpcState, task_id: &str) -> Vec<PriorRunRow> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, outcome, note, ended_at
                   from runs
                  where task_id = ?
                  order by started_at asc",
            )?;
            let mut out = Vec::new();
            let mut rows = stmt.query((task_id,))?;
            while let Some(r) = rows.next()? {
                out.push(PriorRunRow {
                    id: r.get(0)?,
                    outcome: r.get(1)?,
                    note: r.get(2)?,
                    ended_at: r.get(3)?,
                });
            }
            Ok(out)
        })
        .unwrap_or_default()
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

fn branch_slug(title: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= MAX_SLUG_CHARS {
            break;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "task".to_string()
    } else {
        trimmed.to_string()
    }
}

fn default_task_branch(task: &Task) -> String {
    format!("warmstart/t{}-{}", task.seq, branch_slug(&task.title))
}

/// Assemble the prompt delivered to an agent session for `task`.
///
/// Handles cold start, cold successor (when prior runs exist and `!warm_resume`), and warm resume
/// Soft delegation guidance appended to cold prompts when Smart Route selected delegation tiers
/// and the task's mandate permits `spawn_tasks`.
fn smart_route_delegation_hint(task: &Task) -> Option<String> {
    let mandate: Value = serde_json::from_str(&task.mandate_json).ok()?;
    let can_spawn = mandate
        .get("allowed")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("spawn_tasks")));
    if !can_spawn {
        return None;
    }
    let constraints: Value = serde_json::from_str(&task.constraints_json).ok()?;
    let tiers: Vec<String> = constraints
        .get("smartRoute")
        .and_then(|sr| sr.get("delegationTiers"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(warmstart_core::modeltags::tier_slug)
                .map(|slug| format!("[{slug}]"))
                .collect()
        })
        .unwrap_or_default();
    if tiers.is_empty() {
        return None;
    }
    Some(format!(
        "Delegation guidance (Smart Route): prefer delegating routine implementation/dev subtasks to {} (you may still choose a higher tier if a specific piece genuinely needs it).",
        tiers.join(" or ")
    ))
}

/// Adapter tool channels exposed in task prompts (capability-driven, never adapter-ID branching).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptToolCaps {
    pub mcp: bool,
    pub agent_cli: bool,
}

impl PromptToolCaps {
    pub fn from_adapter(info: &warmstart_adapters::AdapterInfo) -> Self {
        Self {
            mcp: info.capabilities.mcp.value,
            agent_cli: info.capabilities.agent_cli.value,
        }
    }

    pub const fn mcp_only() -> Self {
        Self {
            mcp: true,
            agent_cli: false,
        }
    }
}

fn agent_cli_clause(has_project: bool) -> String {
    let settings_part = if has_project {
        "settings (project_settings, project_settings_update)"
    } else {
        "settings (project_settings_update)"
    };
    format!(
        "Warmstart shell CLI `warmstart-agent` mirrors worker tools (`warmstart-agent help`, `warmstart-agent help <tool>`): \
         tasks (task_read, task_list, task_create, task_resume, task_modify, task_split, delegation_status, subtask_brief, subtask_brief_alarm, wait_workers, turn_complete, handoff, land_work, debate_round), \
         projects (project_list, project_add), {settings_part}, and folders (request_directory, directory_add). \
         For multi-line or large JSON payloads, pass `--args-file <path>` (or `--args-file -` to pipe JSON on stdin). \
         Stop immediately when a reply says STOP, and fall back to the text contracts if `warmstart-agent` is unreachable."
    )
}

fn is_delegation_event(event: Option<&str>) -> bool {
    matches!(
        event,
        Some("delegation.settled" | "delegation.toggled" | "delegation.brief")
    )
}

fn format_message_for_prompt(msg: &MessageRow, caps: PromptToolCaps) -> String {
    if msg.role == "human" && msg.event.as_deref() == Some("command.delegate") {
        delegate_command_prompt(&msg.text, caps)
    } else if msg.role == "system" && is_delegation_event(msg.event.as_deref()) {
        match msg.detail.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(detail) => format!("{}\n{detail}", msg.text),
            None => msg.text.clone(),
        }
    } else {
        msg.text.clone()
    }
}

/// Wrap a person's `/delegate` message with capability-driven delegation instructions.
pub fn delegate_command_prompt(text: &str, caps: PromptToolCaps) -> String {
    let asked = if text.trim().is_empty() {
        "(what you and the person have just been discussing)"
    } else {
        text.trim()
    };
    let lead = format!(
        "The person used /delegate: they want the following handed to other agents rather than done by you in this session.\n\n{asked}\n\n"
    );
    if caps.mcp {
        format!(
            "{lead}Prepare the delegation: commit any shared context or contracts the pieces will need from your branch, call `delegation_status` to inspect configured capability tiers and allowed tiers/models, then call `task_split` once with 1+ self-contained pieces (`instruction`, optional `summary`, `tags`, `depends_on`, and `token` if returned), because the agent running each piece has not read this conversation. Because the person asked, the pieces are filed without a further approval card. Prefer `task_split` over `task_create` with `aggregate`. Do not do the delegated work yourself; when `task_split` returns, do what its reply says."
        )
    } else if caps.agent_cli {
        format!(
            "{lead}Prepare the delegation: commit any shared context or contracts the pieces will need from your branch, run `warmstart-agent delegation_status` to inspect configured capability tiers, allowed tiers/models, and your session token, then run `warmstart-agent task_split --token <token> --args-file -` (piping JSON `{{\"pieces\": [...]}}` on stdin) once with 1+ self-contained pieces (`instruction`, optional `summary`, `tags`, `depends_on`), because the agent running each piece has not read this conversation. Because the person asked, the pieces are filed without a further approval card. Prefer `task_split` over `task_create --aggregate`. Do not do the delegated work yourself; when the command returns, do what its output says."
        )
    } else {
        format!(
            "{lead}This CLI has no Warmstart tools for filing work, so write a self-contained instruction for each piece in your reply — one piece if it is one job — so the person can file them. Do not do the delegated work yourself."
        )
    }
}

/// Capability-driven delegation clause appended to cold prompts when delegation is allowed.
fn delegation_clause(task: &Task, project: Option<&Project>, caps: PromptToolCaps) -> Option<String> {
    if !caps.mcp && !caps.agent_cli {
        return None;
    }
    let project = project?;
    if !matches!(project.vcs.as_str(), "git" | "jj") {
        return None;
    }
    if !matches!(task.kind.as_str(), "work" | "conversation")
        || task.finish_policy == "report-only"
    {
        return None;
    }
    let mandate: Value = serde_json::from_str(&task.mandate_json).ok()?;
    let can_spawn = mandate
        .get("allowed")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("spawn_tasks")));
    if !can_spawn {
        return None;
    }
    let (status_cmd, split_cmd, create_cmd) = if caps.mcp {
        (
            "`delegation_status`",
            "`task_split` (with `token` and `pieces`)",
            "`task_create` with `aggregate: true`",
        )
    } else {
        (
            "`warmstart-agent delegation_status`",
            "`warmstart-agent task_split --token <token> --args-file -`",
            "`warmstart-agent task_create --aggregate`",
        )
    };
    let wait_note = if task.kind == "conversation" {
        "The conversation carries on while they run."
    } else {
        "This task waits while they run and you are started again when they settle."
    };
    Some(format!(
        "You may delegate: if part of this work is better done by another agent — in parallel, or on a cheaper tier — commit what the pieces need on your branch first, run {status_cmd} to inspect configured tiers (`[tier:low]`, `[tier:med]`, `[tier:high]`), allowed tiers/models, and your session token, then call {split_cmd} with 1+ self-contained pieces (each with `instruction`, optional `summary`, `tags`, and `depends_on`). \
         Delegated pieces run as `commit-and-verify` on their own branches cut from yours — they commit and run checks without pushing or opening PRs, and nothing is merged automatically until you receive `delegation.settled` and review/merge what you want. \
         Prefer `task_split` over {create_cmd} for delegated subtasks ({create_cmd} merges locally back into your branch without a delegation wave or `delegation.settled` wakeup). \
         {wait_note} Do not delegate what you would finish sooner yourself."
    ))
}

fn build_debate_verdict_section(verdict: &str, caps: PromptToolCaps) -> String {
    let (complete_call, split_call) = if caps.mcp {
        ("call `task_complete`", "Call `task_split` once")
    } else if caps.agent_cli {
        (
            "run `warmstart-agent task_complete --summary \"<summary>\"` (or emit `TASK COMPLETE: <summary>`)",
            "Run `warmstart-agent task_split` once",
        )
    } else {
        (
            "end with `TASK COMPLETE: <summary>`",
            "Emit `NEEDS DECISION:` proposing concrete pieces for the operator to split",
        )
    };
    let guidance = match verdict {
        "execute" | "implement" => format!(
            "The operator chose EXECUTE AS AGREED. Implement the reported agreement on this branch, verify your work, commit cleanly, and {complete_call} with a one-line summary."
        ),
        "split" | "delegate" => format!(
            "The operator chose SPLIT THE WORK. {split_call} with concrete, self-contained pieces that can each be executed independently, then stop and wait for them to settle."
        ),
        "discuss" => "The operator chose ASK FOLLOW-UP QUESTIONS. Continue as a conversation, answering one turn at a time; do not mark the task complete on your own judgement.".to_string(),
        "complete" => format!(
            "The operator chose MARK COMPLETED. The agreement is the deliverable; nothing more is to be built. {complete_call} with the agreement summary."
        ),
        "stop" => "The operator chose STOP THE WORK. Stop here; do not edit files or commit anything.".to_string(),
        _ => "Proceed according to the operator's debate verdict.".to_string(),
    };
    format!("## Debate Verdict\n{guidance}")
}

fn build_debate_arbitration_section(
    state: &RpcState,
    workspace_root: Option<&Path>,
    debate_val: &Value,
    debate_seats: &[(String, i64, String)],
    caps: PromptToolCaps,
) -> String {
    let round = debate_val.get("round").and_then(Value::as_i64).unwrap_or(1);
    let rounds = debate_val
        .get("rounds")
        .or_else(|| debate_val.get("maxRounds"))
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let can_continue = round < rounds;
    let mut arb_lines = vec![
        "## Debate Arbitration".to_string(),
        format!(
            "You are the ORGANIZER of a debate. Round {round} of at most {rounds} has finished across {} seat(s). Their latest positions, verbatim:",
            debate_seats.len()
        ),
    ];
    for (idx, (seat_id, seat_seq, seat_status)) in debate_seats.iter().enumerate() {
        let positions = crate::runtime::debate::seat_positions_by_round(state, seat_id);
        let body = positions
            .last()
            .cloned()
            .unwrap_or_else(|| format!("(no position — ended {seat_status})"));
        let mut header = format!("--- Seat {} · t{seat_seq} · {seat_status}", idx + 1);
        if let Some(last_pos) = positions.last() {
            let cites = crate::runtime::debate::citation_report(last_pos, workspace_root);
            if let Some(cite_line) = crate::runtime::debate::citation_line(&cites) {
                header.push_str(&format!("\n  [citations] {cite_line}"));
            }
        }
        let flip = crate::runtime::debate::flip_report(&positions, workspace_root);
        if let Some(flip_note) = crate::runtime::debate::flip_line(flip.as_ref()) {
            header.push_str(&format!("\n  [round-over-round] {flip_note}"));
        }
        arb_lines.push(format!("{header}\n{body}"));
    }

    let terminal_fallback_block = || -> String {
        let mut lines = Vec::new();
        if can_continue {
            let mut seat_lines = Vec::with_capacity(debate_seats.len());
            for i in 0..debate_seats.len() {
                seat_lines.push(format!("Seat {}: <specific brief for seat {}>", i + 1, i + 1));
            }
            lines.push(format!(
                "DEBATE ROUND CONTINUE:\n{}\n\nName the SPECIFIC disagreement each seat has to address next.",
                seat_lines.join("\n")
            ));
        } else {
            lines.push(format!(
                "Continuing is not available: this debate was authorised for {rounds} round(s) and this was the last one. Converge."
            ));
        }
        lines.push(
            "DEBATE ROUND CONVERGED:\nAgreed: <what to do, concretely enough to execute>\nDissent: <who disagreed, with what, on what grounds — never empty>\nConfidence: <your confidence and why>\nUnresolved: <what the debate did not settle and what would settle it>"
                .to_string(),
        );
        lines.join("\n\n")
    };

    if caps.mcp {
        arb_lines.push("Call `debate_round` ONCE with one of:".to_string());
        if can_continue {
            arb_lines.push(
                "- `{ continue: true, briefs: [{ seat: 1, text: \"...\" }, ...] }` — one brief per seat naming the specific disagreement to address next."
                    .to_string(),
            );
        } else {
            arb_lines.push(format!(
                "- Continuing is not available: this debate was authorised for {rounds} round(s) and this was the last one. Converge."
            ));
        }
        arb_lines.push(
            "- `{ converged: true, agreement, dissent, confidence, unresolved }` — weigh arguments on evidence (not vote counting) and record dissent explicitly (dissent must never be empty)."
                .to_string(),
        );
    } else if caps.agent_cli {
        arb_lines.push(
            "Run `warmstart-agent debate_round --args-file -` ONCE (piping JSON on stdin, or use `--continue --briefs ...` / `--converged --agreement ... --dissent ... --confidence ... --unresolved ...`) with one of:"
                .to_string(),
        );
        if can_continue {
            arb_lines.push(
                "- `{\"continue\": true, \"briefs\": [{\"seat\": 1, \"text\": \"...\"}, ...]}` — one brief per seat naming the specific disagreement to address next."
                    .to_string(),
            );
        } else {
            arb_lines.push(format!(
                "- Continuing is not available: this debate was authorised for {rounds} round(s) and this was the last one. Converge."
            ));
        }
        arb_lines.push(
            "- `{\"converged\": true, \"agreement\": \"...\", \"dissent\": \"...\", \"confidence\": \"...\", \"unresolved\": \"...\"}` — weigh arguments on evidence (not vote counting) and record dissent explicitly (dissent must never be empty). Stop immediately when the command returns STOP."
                .to_string(),
        );
        arb_lines.push(format!(
            "If `warmstart-agent` is unreachable, emit your decision as a terminal contract block at the END of your response in ONE of these shapes:\n\n{}",
            terminal_fallback_block()
        ));
    } else {
        arb_lines.push(format!(
            "You do not have an MCP tool or `warmstart-agent`. Emit your decision as a terminal contract block at the END of your response in ONE of the two shapes:\n\n{}",
            terminal_fallback_block()
        ));
    }

    arb_lines.join("\n\n")
}

/// (incremental undelivered human messages since last delivery).
pub fn build_task_prompt(
    state: &RpcState,
    task: &Task,
    project: Option<&Project>,
    workspace_path: &Path,
    is_trunk: bool,
    warm_resume: bool,
) -> String {
    build_task_prompt_for_caps(
        state,
        task,
        project,
        workspace_path,
        is_trunk,
        warm_resume,
        PromptToolCaps::mcp_only(),
    )
}

/// Build the shared `## Workspace` contract section (workspace/branch safety rules, completion &
/// tool guidance adapted to `caps`, delegation guidance, and Smart Route hint).
pub(crate) fn build_workspace_contract_section(
    task: &Task,
    project: Option<&Project>,
    workspace_path: &Path,
    is_trunk: bool,
    is_debate_arbitrating: bool,
    caps: PromptToolCaps,
) -> String {
    let reports_only = task.finish_policy == "report-only";
    let mut ws_lines = Vec::new();
    ws_lines.push("## Workspace".to_string());
    if is_trunk {
        let target = task
            .landing_target
            .as_deref()
            .map(ToOwned::to_owned)
            .or_else(|| project.and_then(project_landing_target_owned))
            .unwrap_or_else(|| "main".to_string());
        ws_lines.push(format!(
            "You are working directly in the trunk checkout at `{}` under a one-holder trunk lease (target `{target}`).",
            workspace_path.display()
        ));
        if reports_only || is_debate_arbitrating {
            ws_lines.push(
                "This is a read-only report/arbitration turn — do not edit, commit, or push files."
                    .to_string(),
            );
            if reports_only && !is_debate_arbitrating {
                ws_lines.push(
                    "Write your complete answer on the thread before signaling completion (or end your final reply with a standalone `TASK COMPLETE: <one-line summary>` line)."
                        .to_string(),
                );
            }
        } else {
            ws_lines.push(
                "Commit your changes cleanly and leave no merge, rebase, or cherry-pick in progress."
                    .to_string(),
            );
        }
    } else {
        let branch_name = task
            .branch
            .clone()
            .unwrap_or_else(|| default_task_branch(task));
        if let Some(proj) = project {
            ws_lines.push(format!(
                "You are working in a pooled worktree at `{}` (separate from the main checkout at `{}`). Your branch is `{branch_name}`.",
                workspace_path.display(),
                proj.root
            ));
        } else {
            ws_lines.push(format!(
                "You are working in workspace `{}` on branch `{branch_name}`.",
                workspace_path.display()
            ));
        }
        if reports_only {
            ws_lines.push(
                "This is a report-only task whose deliverable is your answer on the thread. Do not edit, commit, or push files. Write your complete answer on the thread before signaling completion (or end your final reply with a standalone `TASK COMPLETE: <one-line summary>` line)."
                    .to_string(),
            );
        } else if is_debate_arbitrating {
            ws_lines.push(
                "You are arbitrating this debate — do not edit, commit, or push files during arbitration."
                    .to_string(),
            );
        } else {
            ws_lines.push(
                "Commit your work on this branch and do not push or modify the main checkout directly."
                    .to_string(),
            );
        }
    }
    if caps.mcp || caps.agent_cli {
        let prefix = if caps.mcp { "" } else { "warmstart-agent " };
        ws_lines.push(format!(
            "`{prefix}task_split` starts a worker watch automatically. Set watch_mode to batch (default, wake after all subtasks settle) or progressive (wake on each settlement). Set interval_minutes (for example 20 or 30) for periodic updates in either mode. `{prefix}wait_workers` sets or updates the watch on existing subtasks. Warmstart alerts on 60 minutes without activity. Use `{prefix}subtask_brief` for a snapshot or `{prefix}task_read` for individual details."
        ));
    }
    if caps.mcp {
        if is_debate_arbitrating {
            ws_lines.push(
                "When ready, call `debate_round` once with either `continue` or `converged` (see Debate Arbitration below)."
                    .to_string(),
            );
        } else {
            ws_lines.push(
                "When finished, call `task_complete` (or, if the tool is unavailable, end your reply with a standalone `TASK COMPLETE: <summary>` line). Use `ask_human` (or `NEEDS DECISION:`) for a decision. Reserve `await_human` for a step only a person can take. For an ordinary reply that leaves the task open, end your reply normally or call `turn_complete`. Put full findings, designs, or questions in your response text, and keep `--summary`/`--reason` concise."
                    .to_string(),
            );
        }
        ws_lines.push(
            "Worker tools `task_read`, `task_list`, `task_create`, `task_resume`, and `task_modify` work within this project and across accessible projects."
                .to_string(),
        );
    } else if caps.agent_cli {
        if is_debate_arbitrating {
            ws_lines.push(
                "When ready, run `warmstart-agent debate_round` once with either `continue` or `converged` (see Debate Arbitration below), or emit the terminal fallback block if `warmstart-agent` is unreachable."
                    .to_string(),
            );
        } else {
            ws_lines.push(
                "When finished, run `warmstart-agent task_complete --summary \"<summary>\"` (or emit `TASK COMPLETE: <summary>`). Use `warmstart-agent ask_human` (or `NEEDS DECISION:`) for a decision. Reserve `warmstart-agent await_human` for a step only a person can take. For an ordinary reply that leaves the task open, end your reply normally or run `warmstart-agent turn_complete`. Put full findings, designs, or questions in your response text, and keep `--summary`/`--reason` concise."
                    .to_string(),
            );
        }
        ws_lines.push(agent_cli_clause(project.is_some()));
    } else if is_debate_arbitrating {
        ws_lines.push(
            "You do not have MCP or `warmstart-agent` tools in this session. Emit your arbitration decision as a terminal contract block at the end of your response (see Debate Arbitration below)."
                .to_string(),
        );
    } else {
        ws_lines.push(
            "When finished, end your reply with a line beginning `TASK COMPLETE: ` followed by a one-line summary. If you need a decision from a person, end your reply with `NEEDS DECISION: <question>` (with `- <option> — <detail>` lines directly beneath it for choices) and stop."
                .to_string(),
        );
    }
    if !is_debate_arbitrating {
        if let Some(clause) = delegation_clause(task, project, caps) {
            ws_lines.push(clause);
        }
    }
    if let Some(hint) = smart_route_delegation_hint(task) {
        ws_lines.push(hint);
    }
    ws_lines.join("\n")
}

/// Assemble the prompt delivered to an agent session for `task`, tailoring tool instructions to
/// the target adapter's declared capabilities (`mcp` / `agent_cli`).
pub fn build_task_prompt_for_caps(
    state: &RpcState,
    task: &Task,
    project: Option<&Project>,
    workspace_path: &Path,
    is_trunk: bool,
    warm_resume: bool,
    caps: PromptToolCaps,
) -> String {
    let messages = load_task_messages(state, &task.id);
    let attachments = load_task_attachments(state, &task.id);
    let mut inherited_parent_attachments: Vec<(String, AttachmentRow)> = Vec::new();
    if let Some(ref pid) = task.parent_task_id {
        if let Ok(Some(parent_task)) = state.db.get_task(pid) {
            if parent_task.debate_json.is_some() {
                for patt in load_task_attachments(state, pid) {
                    if patt.kind != "folder" {
                        let resolved = resolve_attachment_path(state, pid, &patt.file);
                        let key = resolved.to_string_lossy().into_owned();
                        if !inherited_parent_attachments.iter().any(|(k, _)| k == &key) {
                            inherited_parent_attachments.push((key, patt));
                        }
                    }
                }
            }
        }
    }
    let file_attachments: Vec<&AttachmentRow> =
        attachments.iter().filter(|a| a.kind != "folder").collect();
    let project_root_path = project.map(|p| Path::new(p.root.as_str()));

    let debate_val: Option<Value> = task
        .debate_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let debate_verdict = debate_val
        .as_ref()
        .and_then(|d| d.get("verdict"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let debate_seats: Vec<(String, i64, String)> = if let Some(ref d) = debate_val {
        crate::runtime::debate::debate_seat_tasks(state, &task.id, d)
    } else {
        Vec::new()
    };
    let is_debate_arbitrating = task.kind == "debate"
        && debate_val.is_some()
        && debate_verdict.is_none()
        && !debate_seats.is_empty();

    if warm_resume {
        let undelivered: Vec<&MessageRow> = messages
            .iter()
            .filter(|m| {
                m.delivered_at.is_none()
                    && (m.role == "human"
                        || (m.role == "system" && is_delegation_event(m.event.as_deref())))
            })
            .collect();
        let undelivered_ids: Vec<i64> = undelivered
            .iter()
            .filter(|m| m.role == "human")
            .map(|m| m.id)
            .collect();
        let mut parts = Vec::new();
        let latest_ended = load_prior_runs(state, &task.id)
            .into_iter()
            .rev()
            .find(|r| r.ended_at.is_some());
        if latest_ended.as_ref().is_some_and(|r| {
            r.outcome.as_deref() == Some("terminated")
                && r.note.as_deref() == Some(crate::runtime::turn_handler::PAUSED_FOR_REPLY_NOTE)
        }) {
            parts.push(
                "Your previous turn was paused mid-flight to deliver this follow-up from the operator. \
                 Continue your in-progress work on this task while incorporating this message — \
                 do not discard completed work unless asked."
                    .to_string(),
            );
        }
        if is_debate_arbitrating {
            for msg in undelivered {
                parts.push(format_message_for_prompt(msg, caps));
            }
            parts.push(build_debate_arbitration_section(
                state,
                project_root_path,
                debate_val.as_ref().expect("checked above"),
                &debate_seats,
                caps,
            ));
        } else if let Some(ref verdict) = debate_verdict {
            if !undelivered.is_empty() {
                for msg in undelivered {
                    parts.push(format_message_for_prompt(msg, caps));
                }
            } else if let Some(last_human) = messages.iter().rev().find(|m| m.role == "human") {
                parts.push(format_message_for_prompt(last_human, caps));
            } else {
                parts.push(task.title.clone());
            }
            parts.push(build_debate_verdict_section(verdict, caps));
        } else if !undelivered.is_empty() {
            for msg in undelivered {
                parts.push(format_message_for_prompt(msg, caps));
            }
        } else if let Some(last_human) = messages.iter().rev().find(|m| m.role == "human") {
            parts.push(format_message_for_prompt(last_human, caps));
        } else {
            parts.push(task.title.clone());
        }

        let bound_atts: Vec<&&AttachmentRow> = file_attachments
            .iter()
            .filter(|a| a.message_id.is_some_and(|mid| undelivered_ids.contains(&mid)))
            .collect();
        if !bound_atts.is_empty() {
            let mut lines = vec!["## Attached files".to_string()];
            for att in bound_atts {
                let resolved = resolve_attachment_path(state, &task.id, &att.file);
                lines.push(format!(
                    "- {} ({}, {})",
                    resolved.display(),
                    att.kind,
                    att.media_type
                ));
            }
            parts.push(lines.join("\n"));
        }
        return parts.join("\n\n");
    }

    let granted_dirs = load_granted_dirs(state, &task.id, &attachments);
    let prior_runs = load_prior_runs(state, &task.id);

    let mut sections: Vec<String> = Vec::new();
    sections.push(format!("# Task t{}: {}", task.seq, task.title));

    // Workspace contract.
    sections.push(build_workspace_contract_section(
        task,
        project,
        workspace_path,
        is_trunk,
        is_debate_arbitrating,
        caps,
    ));

    if let Some(ref verdict) = debate_verdict {
        sections.push(build_debate_verdict_section(verdict, caps));
    } else if is_debate_arbitrating {
        sections.push(build_debate_arbitration_section(
            state,
            project_root_path,
            debate_val.as_ref().expect("checked above"),
            &debate_seats,
            caps,
        ));
    }

    // Cold successor recap.
    if !prior_runs.is_empty() {
        let mut recap = vec!["## Prior run summary".to_string()];
        for run in &prior_runs {
            let short_id: String = run.id.chars().take(8).collect();
            let outcome = run.outcome.as_deref().unwrap_or("open");
            match run.note.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(note) => recap.push(format!(
                    "- Run `{short_id}` ({outcome}): {}",
                    truncate_chars(note, MAX_RECAP_CHARS)
                )),
                None => recap.push(format!("- Run `{short_id}` ({outcome})")),
            }
        }
        if let Some(note) = task
            .handoff_note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            recap.push(format!(
                "\nHandoff note: {}",
                truncate_chars(note, MAX_RECAP_CHARS)
            ));
        }
        let prior_replies: Vec<&MessageRow> = messages
            .iter()
            .filter(|m| m.role == "assistant" || m.role == "agent")
            .collect();
        let start = prior_replies.len().saturating_sub(MAX_PRIOR_MESSAGES);
        for msg in &prior_replies[start..] {
            recap.push(format!(
                "- [{}] {}",
                msg.role,
                truncate_chars(&msg.text, MAX_RECAP_CHARS)
            ));
        }
        sections.push(recap.join("\n"));
    }

    // Request body (human messages and delegation lifecycle events, or title fallback).
    let request_messages: Vec<String> = messages
        .iter()
        .filter(|m| {
            m.role == "human"
                || (m.role == "system" && is_delegation_event(m.event.as_deref()))
        })
        .map(|m| format_message_for_prompt(m, caps))
        .collect();
    if !request_messages.is_empty() {
        sections.push(format!("## Request\n{}", request_messages.join("\n\n")));
    } else {
        sections.push(format!("## Request\n{}", task.title));
    }

    // Attached files (including attachments inherited by debate seats from their parent debate).
    if !file_attachments.is_empty() || !inherited_parent_attachments.is_empty() {
        let mut att_lines = vec!["## Attached files".to_string()];
        let mut seen_paths: Vec<String> = Vec::new();
        for att in file_attachments {
            let resolved = resolve_attachment_path(state, &task.id, &att.file);
            let key = resolved.to_string_lossy().into_owned();
            if !seen_paths.contains(&key) {
                seen_paths.push(key.clone());
                att_lines.push(format!("- {key} ({}, {})", att.kind, att.media_type));
            }
        }
        for (key, att) in inherited_parent_attachments {
            if !seen_paths.contains(&key) {
                seen_paths.push(key.clone());
                att_lines.push(format!("- {key} ({}, {})", att.kind, att.media_type));
            }
        }
        sections.push(att_lines.join("\n"));
    }

    // Granted directories.
    if !granted_dirs.is_empty() {
        let mut dir_lines = vec!["## Granted directories".to_string()];
        for dir in granted_dirs {
            dir_lines.push(format!("- {}", dir.display()));
        }
        sections.push(dir_lines.join("\n"));
    }

    sections.join("\n\n")
}

fn parse_workspace_mode(raw: &str) -> Option<WorkspaceMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "trunk" => Some(WorkspaceMode::Trunk),
        "worktree" => Some(WorkspaceMode::Worktree),
        _ => None,
    }
}

fn project_workspace_mode(project: &Project) -> Option<WorkspaceMode> {
    let val: Value = serde_json::from_str(&project.config_json).ok()?;
    val.get("workspaceMode")
        .or_else(|| val.get("workspace_mode"))
        .and_then(Value::as_str)
        .and_then(parse_workspace_mode)
}

fn project_landing_target_owned(project: &Project) -> Option<String> {
    let val: Value = serde_json::from_str(&project.config_json).ok()?;
    val.get("landing")
        .and_then(|l| l.get("target"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn resolve_pool_size(state: &RpcState, project: &Project) -> usize {
    let resource_id = format!("workspace:{}", project.id);
    if let Ok(Some(cap)) = state.db.read(|conn| {
        let mut stmt = conn.prepare("select capacity from resources where id = ? limit 1")?;
        let mut rows = stmt.query((&resource_id,))?;
        match rows.next()? {
            Some(r) => Ok(Some(r.get::<_, i64>(0)?)),
            None => Ok(None),
        }
    }) {
        if cap > 0 {
            return cap as usize;
        }
    }
    if let Ok(val) = serde_json::from_str::<Value>(&project.config_json) {
        if let Some(n) = val
            .get("poolSize")
            .or_else(|| val.get("pool_size"))
            .and_then(Value::as_u64)
        {
            if n > 0 {
                return n as usize;
            }
        }
    }
    1
}

fn resolve_base_ref(backend: &dyn VcsBackend, root: &Path, task: &Task, project: &Project) -> String {
    let configured = task
        .landing_target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| project_landing_target_owned(project));
    if let Some(target) = configured {
        if backend.branch_exists(root, &target).unwrap_or(false) {
            return target;
        }
    }
    "HEAD".to_string()
}

fn claim_trunk_workspace(
    tracker: &RuntimeTracker,
    task: &Task,
    project: &Project,
) -> Result<ClaimedWorkspace, WorkspaceHold> {
    if let Err(holder) = tracker.try_acquire_trunk(&project.id, &task.id) {
        return Err(WorkspaceHold {
            reason: format!(
                "trunk of '{}' is currently held by task '{holder}'",
                project.name
            ),
        });
    }
    let root = PathBuf::from(&project.root);
    let branch = match project.vcs.as_str() {
        "jj" => JjBackend.current_branch(&root).ok().flatten(),
        "git" => GitBackend.current_branch(&root).ok().flatten(),
        _ => None,
    };
    Ok(ClaimedWorkspace {
        path: root,
        branch,
        is_trunk: true,
        pool_slots: Vec::new(),
    })
}

fn claim_worktree_workspace_with_guard(
    state: &RpcState,
    tracker: &RuntimeTracker,
    task: &Task,
    project: &Project,
    preferred_slot: Option<&Path>,
) -> Result<(ClaimedWorkspace, WorkspaceLeaseGuard), WorkspaceHold> {
    let root = PathBuf::from(&project.root);
    let pool_dir = crate::rpc::projects::project_pool_dir(project);
    let pool_size = resolve_pool_size(state, project);
    let branch = task
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| default_task_branch(task));

    let jj = JjBackend;
    let git = GitBackend;
    let backend: &dyn VcsBackend = if project.vcs == "jj" { &jj } else { &git };
    let base = resolve_base_ref(backend, &root, task, project);

    let slot_subdir = if crate::rpc::projects::project_loomfs_config(project)
        .is_some_and(|c| c.enabled)
    {
        let pool_lock = tracker.project_pool_lock(&project.id);
        let _pool_guard = pool_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::rpc::projects::prepare_loomfs_pool(project, &pool_dir, pool_size, &base).map_err(
            |e| WorkspaceHold {
                reason: format!(
                    "could not prepare LoomFS workspace pool for '{}': {e}",
                    project.name
                ),
            },
        )?
    } else {
        None
    };

    let mut pool = WorktreePool::new(backend, &root, &pool_dir)
        .map_err(|e| WorkspaceHold {
            reason: format!("could not open workspace pool for '{}': {e}", project.name),
        })?
        .with_slot_subdir(slot_subdir);
    let slots = {
        let pool_lock = tracker.project_pool_lock(&project.id);
        let _pool_guard = pool_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pool.ensure(pool_size, &base).map_err(|e| {
            let detail = e.to_string();
            if project.vcs == "git" && base == "HEAD" && detail.contains("does not resolve to a commit")
            {
                WorkspaceHold {
                    reason: format!(
                        "could not ensure workspace pool for '{}': repository has no commits yet (HEAD is unborn) — create an initial commit, or switch the task or project workspace mode to 'trunk'",
                        project.name
                    ),
                }
            } else {
                WorkspaceHold {
                    reason: format!("could not ensure workspace pool for '{}': {detail}", project.name),
                }
            }
        })?
    };

    let live_sessions = state.sessions.list_live();
    let ws_entries = backend.list_workspaces(&root).unwrap_or_default();

    let mut free_slots: Vec<(usize, PathBuf, Option<String>)> = Vec::new();
    for slot_path in &slots {
        let Some(slot_idx) = WorktreePool::slot_index_in(slot_path, slot_subdir) else {
            continue;
        };
        let busy = live_sessions.iter().any(|s| same_path(&s.cwd, slot_path))
            || tracker.is_workspace_leased(slot_path);
        if busy {
            continue;
        }
        let slot_branch = ws_entries
            .iter()
            .find(|entry| same_path(&entry.path, slot_path))
            .and_then(|entry| entry.branch.clone());
        free_slots.push((slot_idx, slot_path.clone(), slot_branch));
    }

    // Check whether the task's branch is already checked out in a workspace that is not in
    // `free_slots` (stale ghost worktree, lingering ended session, active session/lease, or a
    // free out-of-pool slot left behind after `poolSize` shrank).
    let branch_holder = ws_entries
        .iter()
        .find(|entry| entry.branch.as_deref() == Some(branch.as_str()))
        .map(|entry| entry.path.clone());
    if let Some(holder_path) = branch_holder {
        let in_free = free_slots.iter().any(|(_, p, _)| same_path(p, &holder_path));
        if !in_free {
            if !backend.is_valid_workspace(&holder_path) {
                let _ = backend.prune_stale_workspace(&root, &holder_path);
            } else {
                let matching: Vec<_> = live_sessions
                    .iter()
                    .filter(|s| same_path(&s.cwd, &holder_path))
                    .collect();
                if !matching.is_empty() {
                    let all_ended_own = matching.iter().all(|s| {
                        if s.task_id.as_deref() != Some(task.id.as_str()) {
                            return false;
                        }
                        if tracker.has_pending_epoch_wrapup(&s.session_id) {
                            return false;
                        }
                        !state
                            .db
                            .read(|conn| {
                                let mut stmt = conn.prepare(
                                    "select 1 from runs where session_id = ? and ended_at is null limit 1",
                                )?;
                                let mut rows = stmt.query((&s.session_id,))?;
                                Ok(rows.next()?.is_some())
                            })
                            .unwrap_or(true)
                    });
                    if all_ended_own {
                        crate::runtime::turn_handler::close_ended_sessions_for_task(
                            state,
                            &task.id,
                            now_ms(),
                        );
                        return Err(WorkspaceHold {
                            reason: format!(
                                "waiting for previous session in {} to finish closing",
                                holder_path.display()
                            ),
                        });
                    }
                    let all_closing = matching
                        .iter()
                        .all(|s| s.state == warmstart_runner::SessionState::Closing);
                    return Err(WorkspaceHold {
                        reason: if all_closing {
                            format!(
                                "workspace {} holding {branch} is finishing shutdown",
                                holder_path.display()
                            )
                        } else {
                            format!(
                                "workspace {} holding {branch} is currently in use",
                                holder_path.display()
                            )
                        },
                    });
                }
                if tracker.is_workspace_leased(&holder_path) {
                    return Err(WorkspaceHold {
                        reason: format!(
                            "workspace {} holding {branch} is currently leased",
                            holder_path.display()
                        ),
                    });
                }
                if let Some(holder_idx) = WorktreePool::slot_index_in(&holder_path, slot_subdir) {
                    let holder_container = match slot_subdir {
                        Some(_) => holder_path.parent(),
                        None => Some(holder_path.as_path()),
                    };
                    let in_pool_dir = holder_container
                        .and_then(|p| p.parent())
                        .is_some_and(|p| same_path(p, &pool_dir));
                    if in_pool_dir && !same_path(&holder_path, &root) {
                        if let Ok(park_guard) = tracker.try_acquire_workspace_guard(
                            holder_path.clone(),
                            format!("park:{}", task.id),
                        ) {
                            if let Err(err) = pool.park(holder_idx, &base) {
                                tracing::warn!(
                                    holder = %holder_path.display(),
                                    branch = %branch,
                                    error = %err,
                                    "failed to park free out-of-pool workspace holding branch"
                                );
                            }
                            drop(park_guard);
                        }
                    }
                }
            }
        }
    }

    // Prefer a free slot already checked out on this task's branch (avoiding "branch is already
    // held by ..." when preferred_slot is on another branch), then the previous session's slot so
    // cwd-bound resumes stay on the same path.
    free_slots.sort_by_key(|(_, slot_path, b)| {
        let wrong_branch = b.as_deref() != Some(branch.as_str());
        let wrong_pref = preferred_slot.is_some_and(|p| !same_path(slot_path, p));
        (wrong_branch, wrong_pref)
    });

    let holder = format!("dispatch:{}", task.id);
    let mut chosen: Option<(usize, PathBuf, WorkspaceLeaseGuard)> = None;
    let mut last_prepare_err: Option<(usize, String)> = None;
    for (slot_idx, slot_path, _) in free_slots {
        let Ok(guard) = tracker.try_acquire_workspace_guard(slot_path.clone(), holder.clone())
        else {
            continue;
        };
        match pool.prepare(slot_idx, &branch, &base) {
            Ok(_) => {
                chosen = Some((slot_idx, slot_path, guard));
                break;
            }
            Err(e) => {
                drop(guard);
                let msg = e.to_string();
                let branch_held_elsewhere = msg.contains("is already held by");
                last_prepare_err = Some((slot_idx, msg));
                if branch_held_elsewhere {
                    break;
                }
            }
        }
    }

    let Some((_slot_idx, slot_path, ws_guard)) = chosen else {
        if let Some((slot_idx, err)) = last_prepare_err {
            return Err(WorkspaceHold {
                reason: format!("could not prepare workspace slot ws{slot_idx}: {err}"),
            });
        }
        return Err(WorkspaceHold {
            reason: format!(
                "all {pool_size} workspace slot(s) for '{}' are currently in use",
                project.name
            ),
        });
    };

    if task.branch.is_none() {
        if let Ok(Some(mut stored)) = state.db.get_task(&task.id) {
            stored.branch = Some(branch.clone());
            stored.updated_at = now_ms();
            let _ = state.db.update_task(&stored);
        }
    }

    Ok((
        ClaimedWorkspace {
            path: slot_path,
            branch: Some(branch),
            is_trunk: false,
            pool_slots: slots,
        },
        ws_guard,
    ))
}

/// Claim a workspace for `task` in `project`.
///
/// A contended trunk lease or full worktree pool returns `Err(WorkspaceHold)` — never a task failure.
pub fn claim_task_workspace(
    state: &RpcState,
    tracker: &RuntimeTracker,
    task: &Task,
    project: &Project,
) -> Result<ClaimedWorkspace, WorkspaceHold> {
    let uses_branches = project.vcs == "git" || project.vcs == "jj";
    if !uses_branches {
        return Ok(ClaimedWorkspace {
            path: PathBuf::from(&project.root),
            branch: None,
            is_trunk: true,
            pool_slots: Vec::new(),
        });
    }
    let task_mode = parse_workspace_mode(&task.workspace_mode);
    let project_mode = project_workspace_mode(project);
    let (mode, _) = resolve_workspace_mode(uses_branches, task_mode, project_mode);

    match mode {
        WorkspaceMode::Trunk => claim_trunk_workspace(tracker, task, project),
        WorkspaceMode::Worktree => {
            let (ws, _guard) = claim_worktree_workspace_with_guard(state, tracker, task, project, None)?;
            Ok(ws)
        }
    }
}

fn ensure_workspace_resource(state: &RpcState, project: &Project, slots: &[PathBuf]) {
    let resource_id = format!("workspace:{}", project.id);
    let label = format!("{} workspaces", project.name);
    let members: Vec<String> = slots
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let members_json = serde_json::to_string(&members).unwrap_or_else(|_| "[]".to_string());
    let capacity = members.len().max(1) as i64;
    let _ = state.db.write(|tx| {
        tx.execute(
            "insert into resources (id, project_id, kind, label, capacity, members_json, meta_json)
             values (?, ?, 'workspace', ?, ?, ?, '{}')
             on conflict(id) do update set
                 project_id = excluded.project_id,
                 kind = excluded.kind,
                 label = excluded.label,
                 capacity = excluded.capacity,
                 members_json = excluded.members_json",
            (&resource_id, &project.id, &label, capacity, &members_json),
        )?;
        Ok(())
    });
}

fn ensure_trunk_resource(state: &RpcState, project: &Project) {
    let resource_id = format!("trunk:{}", project.id);
    let label = format!("{} trunk", project.name);
    let _ = state.db.write(|tx| {
        tx.execute(
            "insert into resources (id, project_id, kind, label, capacity, members_json, meta_json)
             values (?, ?, 'exclusive', ?, 1, '[]', '{}')
             on conflict(id) do update set
                 project_id = excluded.project_id,
                 kind = excluded.kind,
                 label = excluded.label,
                 capacity = 1",
            (&resource_id, &project.id, &label),
        )?;
        Ok(())
    });
}

fn acquire_workspace_claim(
    state: &RpcState,
    resource_id: &str,
    member: Option<&str>,
    holder: &str,
    now: i64,
) {
    let claim_id = Uuid::new_v4().to_string();
    let ok = state
        .db
        .write(|tx| {
            // Release any stale open claim on the same member/resource before inserting the new one.
            // Use canonical `same_path` instead of SQL `member = ?` so mismatched drive casing on
            // Windows never leaves a stale claim open alongside the new one.
            if let Some(m) = member {
                let mut stmt = tx.prepare(
                    "select id, member from resource_claims
                      where resource_id = ? and released_at is null",
                )?;
                let open_rows: Vec<(String, Option<String>)> = stmt
                    .query_map((resource_id,), |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(stmt);
                for (id, existing_member) in open_rows {
                    if existing_member
                        .as_deref()
                        .is_some_and(|em| same_path(em, m))
                    {
                        tx.execute(
                            "update resource_claims set released_at = ? where id = ?",
                            (now, &id),
                        )?;
                    }
                }
            } else {
                tx.execute(
                    "update resource_claims set released_at = ?
                      where resource_id = ? and member is null and released_at is null",
                    (now, resource_id),
                )?;
            }
            tx.execute(
                "insert into resource_claims (id, resource_id, member, holder, amount, acquired_at, released_at)
                 values (?, ?, ?, ?, 1, ?, null)",
                (&claim_id, resource_id, member, holder, now),
            )?;
            Ok(())
        })
        .is_ok();
    if ok {
        crate::rpc::system::broadcast_resource_changed(state, resource_id);
    }
}

fn close_failed_dispatch(
    state: &RpcState,
    tracker: &RuntimeTracker,
    acquired_trunk_project: Option<&str>,
    task_id: &str,
    run_id: &str,
    session_id: &str,
    reason: &str,
) {
    if let Some(pid) = acquired_trunk_project {
        tracker.release_trunk(pid, task_id);
    }
    let now = now_ms();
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
                "update runs set ended_at = coalesce(ended_at, ?), outcome = 'failed', note = ? where id = ?",
                (now, reason, run_id),
            )?;
            tx.execute(
                "update sessions set state = 'failed', closed_at = coalesce(closed_at, ?) where id = ?",
                (now, session_id),
            )?;
            tx.execute(
                "update resource_claims set released_at = ? where holder = ? and released_at is null",
                (now, session_id),
            )?;
            if let Some(pid) = acquired_trunk_project {
                let trunk_res = format!("trunk:{pid}");
                let changed = tx.execute(
                    "update resource_claims set released_at = ?
                      where resource_id = ? and holder = ? and released_at is null",
                    (now, &trunk_res, task_id),
                )?;
                if changed > 0 && !resources.contains(&trunk_res) {
                    resources.push(trunk_res);
                }
            }
            Ok(resources)
        })
        .unwrap_or_default();
    for rid in affected {
        crate::rpc::system::broadcast_resource_changed(state, &rid);
    }
}

/// Resolve the permission mode to pass to an adapter spawn, mirroring `permissionModeFor` in
/// `src/daemon/sessions.ts`.
///
/// Always driven by adapter capabilities and policy — never branches on adapter IDs.
pub fn permission_mode_for(
    info: &warmstart_adapters::AdapterInfo,
    purpose: &str,
    transport: Transport,
    requested: Option<&str>,
    unattended_authority: Option<&str>,
) -> Option<String> {
    if let Some(req_mode) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(req_mode.to_string());
    }
    if purpose == "consult" {
        return info.capabilities.read_only_permission_mode.value.clone();
    }
    if purpose != "work" || transport != Transport::Stream {
        return None;
    }
    if unattended_authority == Some("full-user") {
        if let Some(ref bypass) = info.policy.bypass_permission_mode {
            return Some(bypass.clone());
        }
    }
    info.policy.headless_permission_mode.clone()
}

/// Every directory a `git commit` in `dir` writes to that a sandbox must be granted by name,
/// mirroring `gitMetadataRoots` in `src/daemon/adapters/grants.ts`.
///
/// Never fatal: unreadable metadata yields an empty list rather than blocking dispatch.
pub fn git_metadata_roots(dir: &Path) -> Vec<PathBuf> {
    let dot_git = dir.join(".git");
    let Ok(meta) = std::fs::metadata(&dot_git) else {
        return Vec::new();
    };
    if meta.is_dir() {
        return vec![dot_git];
    }
    let Ok(pointer) = std::fs::read_to_string(&dot_git) else {
        return Vec::new();
    };
    let Some(raw_gitdir) = pointer
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:").map(str::trim))
        .filter(|s| !s.is_empty())
    else {
        return Vec::new();
    };
    let git_dir_path = Path::new(raw_gitdir);
    let git_dir = if git_dir_path.is_absolute() {
        git_dir_path.to_path_buf()
    } else {
        dir.join(git_dir_path)
    };
    let git_dir = warmstart_os::canonical_path(&git_dir);
    if !git_dir.exists() {
        return Vec::new();
    }

    let mut roots = Vec::new();
    push_unique_dir(&mut roots, git_dir.clone());

    let common_file = git_dir.join("commondir");
    if let Ok(raw_common) = std::fs::read_to_string(&common_file) {
        let trimmed = raw_common.trim();
        if !trimmed.is_empty() {
            let common_path = Path::new(trimmed);
            let common = if common_path.is_absolute() {
                common_path.to_path_buf()
            } else {
                git_dir.join(common_path)
            };
            let common = warmstart_os::canonical_path(&common);
            if common.exists() {
                push_unique_dir(&mut roots, common);
            }
        }
    }

    roots
}

/// Real directories targeted by depth-1 symlinks/junctions inside `cwd` that leave `cwd`,
/// mirroring `linkedWritableRoots` in `src/daemon/adapters/grants.ts`.
pub fn linked_writable_roots(cwd: &Path) -> Vec<PathBuf> {
    if !cwd.exists() {
        return Vec::new();
    }
    let inside = std::fs::canonicalize(cwd).unwrap_or_else(|_| warmstart_os::canonical_path(cwd));
    let Ok(entries) = std::fs::read_dir(cwd) else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() && !file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let Ok(target) = std::fs::canonicalize(&path) else {
            continue;
        };
        let target = warmstart_os::canonical_path(target);
        if warmstart_os::within_path(&inside, &target) {
            continue;
        }
        if !target.is_dir() {
            continue;
        }
        push_unique_dir(&mut roots, target);
    }
    roots
}

/// Everything beyond `cwd` that a sandboxed session working in `cwd` must be allowed to write.
pub fn workspace_grants(cwd: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in git_metadata_roots(cwd)
        .into_iter()
        .chain(linked_writable_roots(cwd))
    {
        push_unique_dir(&mut out, root);
    }
    out
}

/// Each operator-granted directory plus its own `.git` metadata roots (deduplicated via `same_path`).
pub fn granted_writable_roots(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in dirs {
        push_unique_dir(&mut out, dir.clone());
        for git_root in git_metadata_roots(dir) {
            push_unique_dir(&mut out, git_root);
        }
    }
    out
}

fn build_plan_context(
    opts: &DispatchOptions,
    adapter: Option<&dyn warmstart_adapters::Adapter>,
) -> PlanContext {
    let Some(binary_override) = opts.binary_override.clone() else {
        return adapter
            .map(PlanContext::host_for)
            .unwrap_or_else(PlanContext::host);
    };
    let extra = opts.extra_args.clone();
    PlanContext {
        resolve: Arc::new(move |_name: &str| {
            let mut launch = warmstart_os::launchable(&binary_override);
            launch.prefix_args.extend(extra.clone());
            Some(launch)
        }),
        base_env: Arc::new(warmstart_os::spawn_env),
        windows: cfg!(windows),
    }
}

/// Resumable conversation handle belonging to the active Epoch.
#[derive(Debug, Clone)]
struct ResumableEpochSession {
    vendor_conversation_id: String,
}

#[allow(clippy::too_many_arguments)]
fn find_resumable_epoch_session(
    state: &RpcState,
    task_id: &str,
    epoch_id: &str,
    worker: &warmstart_db::Worker,
    info: &warmstart_adapters::AdapterInfo,
    effective_model: Option<&str>,
    effective_effort: Option<&str>,
    workspace_path: &Path,
) -> Option<ResumableEpochSession> {
    if !info.capabilities.resume_session.value {
        return None;
    }
    type SessionRow = (
        String,
        Option<String>,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
    );
    let row: Option<SessionRow> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select s.id, s.vendor_session_id, s.worker_id, s.adapter_id, s.cwd,
                        s.model, s.effort, r.outcome, s.context_tokens
                   from runs r
                   join sessions s on s.id = r.session_id
                  where r.task_id = ? and r.epoch_id = ?
                  order by r.started_at desc
                  limit 1",
            )?;
            let mut rows = stmt.query((task_id, epoch_id))?;
            match rows.next()? {
                Some(r) => Ok(Some((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))),
                None => Ok(None),
            }
        })
        .ok()
        .flatten();

    let (sid, vendor_sid, s_worker_id, s_adapter_id, s_cwd, s_model, s_effort, r_outcome, s_ctx) =
        row?;
    if s_worker_id != worker.id || s_adapter_id != worker.adapter_id {
        return None;
    }
    if r_outcome.as_deref() == Some("failed")
        && vendor_sid.as_deref().is_none_or(|s| s.trim().is_empty())
        && s_ctx.unwrap_or(0) <= 0
    {
        return None;
    }
    if !same_path(&s_cwd, workspace_path) {
        return None;
    }
    if let (Some(prev_m), Some(cur_m)) = (
        s_model.as_deref().filter(|s| !s.is_empty()),
        effective_model.filter(|s| !s.is_empty()),
    ) {
        if prev_m != cur_m {
            return None;
        }
    }
    if let (Some(prev_e), Some(cur_e)) = (
        s_effort.as_deref().filter(|s| !s.is_empty()),
        effective_effort.filter(|s| !s.is_empty()),
    ) {
        if prev_e != cur_e {
            return None;
        }
    }
    let conv_id = vendor_sid
        .filter(|s| !s.trim().is_empty())
        .or_else(|| info.capabilities.mints_session_id.value.then_some(sid))?;
    Some(ResumableEpochSession {
        vendor_conversation_id: conv_id,
    })
}

fn build_epoch_prompt(
    state: &RpcState,
    task: &Task,
    project: Option<&Project>,
    workspace_path: &Path,
    is_trunk: bool,
    epoch: &warmstart_db::TaskEpoch,
    caps: PromptToolCaps,
) -> String {
    let messages = load_task_messages(state, &task.id);
    let attachments = load_task_attachments(state, &task.id);
    let file_attachments: Vec<(String, String, String)> = attachments
        .iter()
        .filter(|a| a.kind != "folder")
        .map(|a| (a.file.clone(), a.kind.clone(), a.media_type.clone()))
        .collect();
    let granted_dirs = load_granted_dirs(state, &task.id, &attachments);
    let undelivered: Vec<String> = messages
        .iter()
        .filter(|m| {
            m.delivered_at.is_none()
                && (m.role == "human"
                    || (m.role == "system" && is_delegation_event(m.event.as_deref())))
        })
        .map(|m| format_message_for_prompt(m, caps))
        .collect();
    let human_msgs = if !undelivered.is_empty() {
        undelivered
    } else if let Some(last) = messages.iter().rev().find(|m| m.role == "human") {
        vec![format_message_for_prompt(last, caps)]
    } else {
        vec![task.title.clone()]
    };
    crate::runtime::epoch::build_epoch_cold_start_prompt_for_caps(
        state,
        task,
        project,
        workspace_path,
        is_trunk,
        epoch,
        &human_msgs,
        &file_attachments,
        &granted_dirs,
        caps,
    )
}

/// Dispatch a planned task onto `worker_id` using a live piped stream session.
///
/// Releases any acquired trunk lease and closes out the `runs`/`sessions` rows on spawn or write
/// failure without leaving the task stuck in `running`.
pub fn dispatch_planned_task(
    state: &RpcState,
    tracker: &RuntimeTracker,
    task_id: &str,
    worker_id: &str,
    model: Option<&str>,
    effort: Option<&str>,
    opts: DispatchOptions,
) -> Result<DispatchOutcome, String> {
    let task = state
        .db
        .get_task(task_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("task '{task_id}' not found"))?;
    let current_status = parse_status(&task.status).map_err(|e| e.to_string())?;
    if matches!(
        current_status,
        TaskStatus::Ready | TaskStatus::Blocked | TaskStatus::Scheduled
    ) {
        let checked = admit(&state.db, &task.id, now_ms()).map_err(|e| e.to_string())?;
        if checked != TaskStatus::Ready {
            if let Ok(Some(updated)) = state.db.get_task(&task.id) {
                let task_json = task_to_json(state, &updated);
                state.broadcast(&json!({ "type": "task.changed", "task": task_json }));
            }
            return Err(format!(
                "task t{} is {} (unmet prerequisites)",
                task.seq,
                status_to_str(checked)
            ));
        }
    }
    let worker = state
        .db
        .get_worker(worker_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("worker '{worker_id}' not found"))?;

    if worker.retired_at.is_some() {
        return Err(format!("worker '{}' is retired", worker.label));
    }
    if !worker.enabled {
        return Err(format!("worker '{}' is disabled", worker.label));
    }
    if worker.human_occupied {
        return Err(format!("worker '{}' is human-occupied", worker.label));
    }

    let project = match task.project_id.as_deref() {
        Some(pid) => state.db.get_project(pid).map_err(|e| e.to_string())?,
        None => None,
    };

    // Ensure an active Epoch exists and evaluate pre-dispatch rollover before claiming workspace.
    let active_epoch = match crate::runtime::epoch::check_pre_dispatch_rollout(
        state,
        tracker,
        &task,
        now_ms(),
    ) {
        crate::runtime::epoch::PreDispatchRollout::Proceed(ep) => ep,
        crate::runtime::epoch::PreDispatchRollout::Hold(reason) => return Err(reason),
    };
    let preferred_slot: Option<PathBuf> =
        crate::runtime::epoch::latest_epoch_session(state, &task.id, &active_epoch.id)
            .filter(|s| s.worker_id == worker.id)
            .map(|s| PathBuf::from(s.cwd));

    let mut acquired_trunk_project: Option<String> = None;
    let mut dispatch_ws_guard: Option<WorkspaceLeaseGuard> = None;
    let claimed = match (&project, opts.is_trunk_override) {
        (Some(proj), Some(true)) => {
            let ws = claim_trunk_workspace(tracker, &task, proj)
                .map_err(|h| format!("workspace held: {}", h.reason))?;
            acquired_trunk_project = Some(proj.id.clone());
            ws
        }
        (Some(proj), Some(false)) => {
            let uses_branches = proj.vcs == "git" || proj.vcs == "jj";
            if uses_branches {
                let (ws, guard) = claim_worktree_workspace_with_guard(
                    state,
                    tracker,
                    &task,
                    proj,
                    preferred_slot.as_deref(),
                )
                .map_err(|h| format!("workspace held: {}", h.reason))?;
                dispatch_ws_guard = Some(guard);
                ws
            } else {
                ClaimedWorkspace {
                    path: PathBuf::from(&proj.root),
                    branch: None,
                    is_trunk: false,
                    pool_slots: Vec::new(),
                }
            }
        }
        (Some(proj), None) => {
            let uses_branches = proj.vcs == "git" || proj.vcs == "jj";
            if !uses_branches {
                ClaimedWorkspace {
                    path: PathBuf::from(&proj.root),
                    branch: None,
                    is_trunk: true,
                    pool_slots: Vec::new(),
                }
            } else {
                let task_mode = parse_workspace_mode(&task.workspace_mode);
                let project_mode = project_workspace_mode(proj);
                let (mode, _) = resolve_workspace_mode(uses_branches, task_mode, project_mode);
                match mode {
                    WorkspaceMode::Trunk => {
                        let ws = claim_trunk_workspace(tracker, &task, proj)
                            .map_err(|h| format!("workspace held: {}", h.reason))?;
                        acquired_trunk_project = Some(proj.id.clone());
                        ws
                    }
                    WorkspaceMode::Worktree => {
                        let (ws, guard) = claim_worktree_workspace_with_guard(
                            state,
                            tracker,
                            &task,
                            proj,
                            preferred_slot.as_deref(),
                        )
                        .map_err(|h| format!("workspace held: {}", h.reason))?;
                        dispatch_ws_guard = Some(guard);
                        ws
                    }
                }
            }
        }
        (None, _) => {
            let scratch = state.data_dir.join("scratch");
            let _ = std::fs::create_dir_all(&scratch);
            ClaimedWorkspace {
                path: scratch,
                branch: None,
                is_trunk: false,
                pool_slots: Vec::new(),
            }
        }
    };

    let mut task_for_prompt = task.clone();
    if task_for_prompt.branch.is_none() {
        task_for_prompt.branch = claimed.branch.clone();
    }

    let run_id = Uuid::new_v4().to_string();
    let session_id = Uuid::new_v4().to_string();
    let now = now_ms();

    crate::rpc::workflow::void_open_questions_for_task(
        state,
        &task.id,
        "task continued on new run",
        now,
    );

    let adapter = match state.adapters.get(&worker.adapter_id) {
        Ok(ad) => ad,
        Err(err) => {
            if let Some(pid) = acquired_trunk_project.as_deref() {
                tracker.release_trunk(pid, &task.id);
            }
            return Err(err.to_string());
        }
    };

    let info = adapter.info();
    // The scheduler has resolved worker defaults already. A routed pair may intentionally
    // omit effort even on a worker whose own default uses one.
    let effective_model = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let mut effective_effort = if info.capabilities.selectable_effort.value {
        effort
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    } else {
        None
    };
    if warmstart_core::orchestrator::is_orchestrator_model_id(effective_model.as_deref()) {
        effective_effort = None;
    } else if effective_effort.is_some() {
        if let Some(ref m) = effective_model {
            if let Ok(spec) = crate::rpc::tasks::resolve_adapter_model_spec(
                state,
                &worker.adapter_id,
                Some(&worker),
                m,
            ) {
                if spec.effort_levels.is_empty() {
                    effective_effort = None;
                }
            }
        }
    }

    let resumable = find_resumable_epoch_session(
        state,
        &task.id,
        &active_epoch.id,
        &worker,
        info,
        effective_model.as_deref(),
        effective_effort.as_deref(),
        &claimed.path,
    );
    let resume_conv_id = resumable.as_ref().map(|r| r.vendor_conversation_id.clone());
    let warm_resume = resume_conv_id.is_some();

    let tool_caps = PromptToolCaps::from_adapter(info);
    let prompt_text = if !warm_resume && active_epoch.epoch_num > 1 {
        build_epoch_prompt(
            state,
            &task_for_prompt,
            project.as_ref(),
            &claimed.path,
            claimed.is_trunk,
            &active_epoch,
            tool_caps,
        )
    } else {
        build_task_prompt_for_caps(
            state,
            &task_for_prompt,
            project.as_ref(),
            &claimed.path,
            claimed.is_trunk,
            warm_resume,
            tool_caps,
        )
    };

    let attachments_rows = load_task_attachments(state, &task.id);
    let grant_dirs = load_granted_dirs(state, &task.id, &attachments_rows);
    let adapter_attachments: Vec<AdapterAttachment> = attachments_rows
        .iter()
        .map(|a| AdapterAttachment {
            kind: match a.kind.as_str() {
                "image" => AttachmentKind::Image,
                "folder" => AttachmentKind::Folder,
                _ => AttachmentKind::File,
            },
            file: resolve_attachment_path(state, &task.id, &a.file),
        })
        .collect();

    let _ = std::fs::create_dir_all(&worker.isolation_root);

    let mut req = SpawnRequest::new(
        session_id.clone(),
        &worker.isolation_root,
        &claimed.path,
        Transport::Stream,
    );
    req.model = effective_model.clone();
    req.effort = effective_effort.clone();
    req.resume_from = resume_conv_id.clone();
    let epoch_policy = crate::runtime::epoch::resolve_epoch_policy(state, &task);
    if epoch_policy.strategy == crate::runtime::epoch::EpochStrategy::Epoch
        && info.capabilities.autocompact_ceiling.value
    {
        req.autocompact_ceiling_tokens = Some(
            epoch_policy
                .context_window
                .unwrap_or(1_000_000)
                .min(1_000_000),
        );
        req.autocompact_ceiling_pct = Some(95);
    }
    req.permission_mode = permission_mode_for(
        info,
        "work",
        Transport::Stream,
        None,
        worker.unattended_authority.as_deref(),
    );
    if warmstart_core::orchestrator::is_orchestrator_preset_id(effective_model.as_deref()) {
        if let Some(raw_presets) = worker.orchestrator_presets_json.as_deref() {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw_presets) {
                if let Some(found) = warmstart_core::orchestrator::read_orchestrator_presets(&v)
                    .into_iter()
                    .find(|p| Some(p.id.as_str()) == effective_model.as_deref())
                {
                    req.orchestrator_preset = Some(warmstart_adapters::OrchestratorPreset {
                        planner_model: found.planner_model,
                        planner_effort: found.planner_effort,
                        executor_model: found.executor_model,
                        executor_effort: found.executor_effort,
                    });
                }
            }
        }
    }
    req.workspace_grants = workspace_grants(&claimed.path);
    req.grant_dirs = granted_writable_roots(&grant_dirs);
    req.attachments = adapter_attachments;

    let helper_opts = crate::runtime::helpers::HelperResolveOptions::from_process();
    let mut mcp_config_written = false;
    if info.capabilities.mcp.value {
        match crate::runtime::helpers::write_mcp_config(
            &state.data_dir,
            &session_id,
            crate::runtime::helpers::McpTier::Worker,
            &helper_opts,
        ) {
            Ok(Some(mcp_path)) => {
                mcp_config_written = true;
                if let Ok(raw) = std::fs::read_to_string(&mcp_path) {
                    req.mcp_servers = warmstart_adapters::parse_mcp_config(&raw);
                }
                req.mcp_config = Some(mcp_path);
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!("could not write MCP config for session {session_id}: {err}");
            }
        }
    }

    let ctx = build_plan_context(&opts, state.adapters.get(&worker.adapter_id).ok());
    let mut plan = match state.adapters.plan(&worker.adapter_id, &req, &ctx) {
        Ok(p) => p,
        Err(err) => {
            if mcp_config_written {
                crate::runtime::helpers::remove_mcp_config(&state.data_dir, &session_id);
            }
            if let Some(pid) = acquired_trunk_project.as_deref() {
                tracker.release_trunk(pid, &task.id);
            }
            return Err(err.to_string());
        }
    };
    if info.capabilities.agent_cli.value {
        if let Some(agent_url) = state.agent_url() {
            let _ = crate::runtime::helpers::prepare_agent_cli_env(
                &state.data_dir,
                "",
                &agent_url,
                &mut plan.env,
                &helper_opts,
            );
        }
    }
    if opts.binary_override.is_none() && !opts.extra_args.is_empty() {
        plan.args.extend(opts.extra_args.clone());
    }
    for dir in &plan.prepare_dirs {
        let _ = std::fs::create_dir_all(dir);
    }

    let mut encoded_prompt = adapter.encode_stream_prompt(&prompt_text, &[]);
    if !encoded_prompt.ends_with('\n') {
        encoded_prompt.push('\n');
    }

    // Persist session & open run rows before spawning so spawn failures are recorded cleanly.
    if let Err(err) = state.db.insert_session(&NewSession {
        id: session_id.clone(),
        worker_id: worker.id.clone(),
        adapter_id: worker.adapter_id.clone(),
        transport: "stream".to_string(),
        cwd: claimed.path.to_string_lossy().into_owned(),
        state: "live".to_string(),
        started_at: now,
        project_id: task.project_id.clone(),
        model: effective_model.clone(),
        effort: effective_effort.clone(),
    }) {
        if mcp_config_written {
            crate::runtime::helpers::remove_mcp_config(&state.data_dir, &session_id);
        }
        if let Some(pid) = acquired_trunk_project.as_deref() {
            tracker.release_trunk(pid, &task.id);
        }
        return Err(err.to_string());
    }

    if let Some(ref conv_id) = resume_conv_id {
        let _ = state.db.write(|tx| {
            tx.execute(
                "update sessions set vendor_session_id = ? where id = ?",
                (conv_id, &session_id),
            )?;
            Ok(())
        });
    }

    if info.capabilities.mints_session_id.value {
        let transcript_id = resume_conv_id.as_deref().unwrap_or(&session_id);
        let tp = crate::rpc::sessions::compute_transcript_path(
            &worker.isolation_root,
            &claimed.path,
            transcript_id,
        );
        let _ = state.db.write(|tx| {
            tx.execute(
                "update sessions set transcript_path = ? where id = ?",
                (&tp, &session_id),
            )?;
            Ok(())
        });
    }

    if let Err(err) = state.db.insert_run(&NewRun {
        id: run_id.clone(),
        worker_id: worker.id.clone(),
        started_at: now,
        task_id: Some(task.id.clone()),
        project_id: task.project_id.clone(),
        session_id: Some(session_id.clone()),
        adapter_id: Some(worker.adapter_id.clone()),
        model: effective_model.clone(),
    }) {
        if mcp_config_written {
            crate::runtime::helpers::remove_mcp_config(&state.data_dir, &session_id);
        }
        if let Some(pid) = acquired_trunk_project.as_deref() {
            tracker.release_trunk(pid, &task.id);
        }
        let _ = state.db.write(|tx| {
            tx.execute(
                "update sessions set state = 'failed', closed_at = ? where id = ?",
                (now, &session_id),
            )?;
            Ok(())
        });
        return Err(err.to_string());
    }

    let cost_model_id = if info.policy.cost_model_id.is_empty() {
        None
    } else {
        Some(info.policy.cost_model_id.as_str())
    };
    let _ = state.db.write(|tx| {
        tx.execute(
            "update runs set prompt = ?, cost_model_id = coalesce(?, cost_model_id), started_warm = ?, epoch_id = ? where id = ?",
            (&prompt_text, cost_model_id, if warm_resume { 1i64 } else { 0i64 }, &active_epoch.id, &run_id),
        )?;
        Ok(())
    });
    if let Some(ref ov_json) = worker.pricing_override_json {
        let _ = state.db.write(|tx| {
            tx.execute(
                "update runs set pricing_override_json = ?, plan_source = 'override' where id = ?",
                (ov_json, &run_id),
            )?;
            Ok(())
        });
    } else {
        crate::pricing::stamp_run_plan(state, &run_id, &[]);
    }
    if let Some(quota_before) = crate::pricing::snapshot_to_run_quota_json(state, &worker.id, now) {
        crate::pricing::set_run_quota(state, &run_id, "before", Some(&quota_before));
    }

    let decoder = adapter.stream_decoder(DecodeOptions::default());
    let framing = match info.capabilities.output_framing.value {
        warmstart_adapters::capabilities::OutputFraming::Message => OutputFraming::Message,
        warmstart_adapters::capabilities::OutputFraming::Delta => OutputFraming::Delta,
    };
    let spawned_sid = match state.sessions.spawn_stream(StreamSpawnSpec {
        session_id: Some(session_id.clone()),
        worker_id: worker.id.clone(),
        adapter_id: worker.adapter_id.clone(),
        command: plan.command,
        args: plan.args,
        cwd: claimed.path.clone(),
        env_overrides: plan.env,
        task_id: Some(task.id.clone()),
        run_id: Some(run_id.clone()),
        output_framing: framing,
        decoder,
        agent_url: state.agent_url(),
    }) {
        Ok(sid) => sid,
        Err(err) => {
            if mcp_config_written {
                crate::runtime::helpers::remove_mcp_config(&state.data_dir, &session_id);
            }
            let reason = format!("spawn failed: {err}");
            close_failed_dispatch(
                state,
                tracker,
                acquired_trunk_project.as_deref(),
                &task.id,
                &run_id,
                &session_id,
                &reason,
            );
            return Err(reason);
        }
    };

    // Live session registration now protects the pool slot from competing claims.
    drop(dispatch_ws_guard.take());

    let _ = state.db.write(|tx| {
        tx.execute(
            "update task_epochs set session_id = ? where id = ?",
            (&spawned_sid, &active_epoch.id),
        )?;
        Ok(())
    });

    if let Err(err) = state
        .sessions
        .write_input(&spawned_sid, encoded_prompt.as_bytes())
    {
        let reason = format!("prompt write failed: {err}");
        state.sessions.close_session(&spawned_sid);
        close_failed_dispatch(
            state,
            tracker,
            acquired_trunk_project.as_deref(),
            &task.id,
            &run_id,
            &spawned_sid,
            &reason,
        );
        return Err(reason);
    }
    // `codex exec` reads stdin to EOF before starting work.
    if info.capabilities.stream_prompts.value
        == warmstart_adapters::capabilities::StreamPrompts::Once
    {
        let _ = state.sessions.end_input(&spawned_sid);
    }

    if let Some(pid) = state.sessions.get(&spawned_sid).and_then(|s| s.pid) {
        let _ = state.db.write(|tx| {
            tx.execute(
                "update sessions set pid = ? where id = ?",
                (pid as i64, &spawned_sid),
            )?;
            Ok(())
        });
    }

    if let Some(ref proj) = project {
        let uses_branches = proj.vcs == "git" || proj.vcs == "jj";
        if uses_branches {
            if claimed.is_trunk {
                ensure_trunk_resource(state, proj);
                let trunk_res = format!("trunk:{}", proj.id);
                acquire_workspace_claim(state, &trunk_res, None, &task.id, now);
            } else {
                ensure_workspace_resource(state, proj, &claimed.pool_slots);
                let ws_res = format!("workspace:{}", proj.id);
                let member = claimed.path.to_string_lossy().into_owned();
                acquire_workspace_claim(state, &ws_res, Some(&member), &spawned_sid, now);
            }
        }
    }

    let reset_ev = state.sessions.peephole.clear_activity(&task.id, now);
    state.broadcast(&json!({
        "type": "task.activity",
        "taskId": reset_ev.task_id,
        "text": reset_ev.text,
        "ts": reset_ev.ts,
        "reset": true,
        "totalCount": reset_ev.total_count.unwrap_or(0),
    }));

    let undelivered_human_ids: Vec<i64> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from task_messages
                  where task_id = ?
                    and delivered_at is null
                    and (role = 'human'
                         or (role = 'system' and event in ('delegation.settled', 'delegation.toggled', 'delegation.brief')))
                  order by coalesce(sort_order, id) asc, id asc",
            )?;
            let mut rows = stmt.query((&task.id,))?;
            let mut ids = Vec::new();
            while let Some(r) = rows.next()? {
                ids.push(r.get::<_, i64>(0)?);
            }
            Ok(ids)
        })
        .unwrap_or_default();
    if let Ok(anchored) =
        warmstart_workflow::lifecycle::mark_messages_delivered(&state.db, &undelivered_human_ids, now)
    {
        for (tid, mid) in anchored {
            crate::rpc::tasks::anchor_thread_message(state, &tid, mid);
        }
    }
    if let Ok(Some(latest_mid)) = state.db.read(|conn| {
        let mid: Option<i64> = conn.query_row(
            "select max(id) from task_messages where task_id = ? and not (queued = 1 and delivered_at is null)",
            (&task.id,),
            |r| r.get(0),
        )?;
        Ok(mid)
    }) {
        crate::rpc::tasks::anchor_thread_message(state, &task.id, latest_mid);
    }

    let updated = set_status(
        &state.db,
        &task.id,
        TaskStatus::Running,
        StatusExtra {
            assignee: Some(Some(worker.id.clone())),
            hold_reason: Some(None),
            hold_until: Some(None),
            ..Default::default()
        },
        now,
    )
    .map_err(|e| e.to_string())?;

    let out = task_to_json(state, &updated);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));

    Ok(DispatchOutcome {
        task_id: task.id,
        run_id,
        session_id: spawned_sid,
        worker_id: worker.id,
        workspace_path: claimed.path,
        branch: claimed.branch,
        is_trunk: claimed.is_trunk,
        warm_resume,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use warmstart_adapters::AdapterRegistry;

    #[test]
    fn permission_mode_for_respects_capabilities_and_authority() {
        let reg = AdapterRegistry::builtin();
        let codex = reg.get("openai-compatible").unwrap();
        let claude = reg.get("claude-code").unwrap();

        assert_eq!(
            permission_mode_for(codex.info(), "work", Transport::Stream, None, Some("full-user")),
            Some("dangerously-bypass-approvals-and-sandbox".to_string())
        );
        assert_eq!(
            permission_mode_for(
                codex.info(),
                "work",
                Transport::Stream,
                None,
                Some("sandboxed-only")
            ),
            None
        );
        assert_eq!(
            permission_mode_for(codex.info(), "consult", Transport::Stream, None, Some("full-user")),
            Some("read-only".to_string())
        );
        assert_eq!(
            permission_mode_for(codex.info(), "work", Transport::Pty, None, Some("full-user")),
            None
        );
        assert_eq!(
            permission_mode_for(
                codex.info(),
                "work",
                Transport::Stream,
                Some("workspace-write"),
                Some("full-user")
            ),
            Some("workspace-write".to_string())
        );
        assert_eq!(
            permission_mode_for(claude.info(), "work", Transport::Stream, None, Some("full-user")),
            claude.info().policy.headless_permission_mode
        );
    }

    #[test]
    fn git_metadata_roots_and_workspace_grants_cover_clone_worktree_and_plain_dir() {
        let base = std::env::temp_dir().join(format!(
            "warmstart-grants-test-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        let plain = base.join("plain");
        let clone = base.join("clone");
        let worktree = base.join("ws1");
        let common_git = clone.join(".git");
        let wt_git = common_git.join("worktrees").join("ws1");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();

        assert!(git_metadata_roots(&plain).is_empty());
        assert!(workspace_grants(&plain).is_empty());

        let clone_roots = git_metadata_roots(&clone);
        assert_eq!(clone_roots.len(), 1);
        assert!(same_path(&clone_roots[0], &common_git));

        let wt_roots = git_metadata_roots(&worktree);
        assert_eq!(wt_roots.len(), 2);
        assert!(wt_roots.iter().any(|p| same_path(p, &wt_git)));
        assert!(wt_roots.iter().any(|p| same_path(p, &common_git)));

        let granted = granted_writable_roots(&[clone.clone(), plain.clone(), clone.clone()]);
        assert_eq!(granted.len(), 3);
        assert!(granted.iter().any(|p| same_path(p, &clone)));
        assert!(granted.iter().any(|p| same_path(p, &common_git)));
        assert!(granted.iter().any(|p| same_path(p, &plain)));

        let _ = std::fs::remove_dir_all(&base);
    }
}
