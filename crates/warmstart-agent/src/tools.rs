//! Worker-tier tool definitions and handlers matching `src/mcp/workertools.ts` verbatim (v0.3.18,
//! including `t1615` `--not-before` on `task_create`).

use serde_json::{json, Map, Value};

use crate::ask::{normalise_ask, parse_option_list, QuestionOption};
use crate::http::{RpcClient, RpcTransportError};
use crate::schedule::{
    format_iso_utc, parse_schedule_time_number, parse_schedule_time_str, ParsedSchedule,
};

pub const FINISH_POLICY_CHOICES: &[&str] = &[
    "await-human",
    "commit-only",
    "commit-and-verify",
    "commit-and-merge",
    "commit-and-push",
    "pull-request",
    "custom",
    "report-only",
    "inherit",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlagKind {
    String,
    Number,
    Boolean,
    List,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldType {
    String,
    Number,
    Int,
    Boolean,
    Enum(&'static [&'static str]),
    StringList,
    IntList,
    /// `task_create`'s `not_before`: `z.union([z.string(), z.number()])`.
    StringOrNumber,
    /// Schedule shorthand string or structured JSON object.
    StringOrJson,
    /// `ask_human`'s `options`: `z.union([z.array(z.union([z.string(), z.object({label, detail?})])), z.string()])`.
    AskOptions,
    /// `task_split`'s `pieces`.
    SplitPieces,
    /// `debate_round`'s `briefs`.
    DebateBriefs,
    /// `z.unknown()`.
    Unknown,
}

#[derive(Debug, Clone, Copy)]
pub struct FieldSpec {
    pub key: &'static str,
    pub field_type: FieldType,
    pub required: bool,
    pub nullable: bool,
    pub description: &'static str,
}

impl FieldSpec {
    pub fn kind(&self) -> FlagKind {
        match self.field_type {
            FieldType::Boolean => FlagKind::Boolean,
            FieldType::Number | FieldType::Int => FlagKind::Number,
            FieldType::String | FieldType::Enum(_) | FieldType::StringOrNumber | FieldType::StringOrJson => FlagKind::String,
            FieldType::StringList | FieldType::IntList | FieldType::AskOptions => FlagKind::List,
            FieldType::SplitPieces | FieldType::DebateBriefs | FieldType::Unknown => FlagKind::Json,
        }
    }

    pub fn choices(&self) -> Option<&'static [&'static str]> {
        match self.field_type {
            FieldType::Enum(c) => Some(c),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ToolSpec {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub fields: &'static [FieldSpec],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResult {
    pub text: String,
    pub is_error: bool,
}

impl ToolResult {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
        }
    }

    pub fn err(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
        }
    }
}

fn format_value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        _ => serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()),
    }
}

fn str_field<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn nonempty_str<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    str_field(args, key).filter(|s| !s.is_empty())
}

fn bool_field(args: &Map<String, Value>, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn val_field<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    args.get(key)
}

fn insert_if_nonempty_str(obj: &mut Map<String, Value>, args: &Map<String, Value>, from: &str, to: &str) {
    if let Some(s) = nonempty_str(args, from) {
        obj.insert(to.to_string(), Value::String(s.to_string()));
    }
}

fn insert_if_defined(obj: &mut Map<String, Value>, args: &Map<String, Value>, from: &str, to: &str) {
    if let Some(v) = val_field(args, from) {
        obj.insert(to.to_string(), v.clone());
    }
}

fn reply_ok_result(val: &Value) -> ToolResult {
    let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let reply = val
        .get("reply")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| val.get("reason").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    ToolResult {
        text: reply,
        is_error: !ok,
    }
}

fn call_rpc(
    client: &dyn RpcClient,
    method: &str,
    params: Value,
) -> Result<Result<Value, String>, RpcTransportError> {
    match client.call(method, params) {
        Ok(val) => Ok(Ok(val)),
        Err(RpcTransportError::DaemonError(msg)) => Ok(Err(msg)),
        Err(fatal) => Err(fatal),
    }
}

fn conversation_landing_result_text(
    landed_sha: &str,
    branch: &str,
    target: &str,
    next_branch: &str,
) -> String {
    format!(
        "Landed {landed_sha} from `{branch}` onto {target}. \
This conversation continues on {next_branch} — commit any further work there. \
The task is not finished; carry on."
    )
}

fn utf8_prefix_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Dispatch one validated worker tool call against `client`.
///
/// Transport errors (`MissingEnv` / `Unreachable` / `InvalidResponse`) propagate as `Err` so
/// the CLI exits `2`. Daemon RPC errors (`DaemonError`) are caught per tool matching `workertools.ts`
/// so the CLI prints the tool's message and exits `1`.
pub fn execute_tool(
    name: &str,
    args: &Map<String, Value>,
    client: &dyn RpcClient,
) -> Result<ToolResult, RpcTransportError> {
    match name {
        "task_read" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            insert_if_nonempty_str(&mut params, args, "task", "task");
            Ok(match call_rpc(client, "agent.taskRead", Value::Object(params))? {
                Ok(val) if val.is_null() => {
                    ToolResult::err("No active task is associated with this session.")
                }
                Ok(val) => ToolResult::ok(format_value_text(&val)),
                Err(msg) => ToolResult::err(msg),
            })
        }
        "task_list" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            insert_if_nonempty_str(&mut params, args, "project", "project");
            insert_if_nonempty_str(&mut params, args, "status", "status");
            insert_if_defined(&mut params, args, "limit", "limit");
            Ok(match call_rpc(client, "agent.taskList", Value::Object(params))? {
                Ok(val) => reply_ok_result(&val),
                Err(msg) => ToolResult::err(msg),
            })
        }
        "task_resume" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            params.insert("task".into(), json!(str_field(args, "task").unwrap_or("")));
            insert_if_defined(&mut params, args, "action", "action");
            insert_if_defined(&mut params, args, "message", "message");
            insert_if_defined(&mut params, args, "worker", "worker");
            insert_if_defined(&mut params, args, "model", "model");
            insert_if_defined(&mut params, args, "effort", "effort");
            insert_if_defined(&mut params, args, "tags", "tags");
            Ok(match call_rpc(client, "agent.taskResume", Value::Object(params))? {
                Ok(val) => reply_ok_result(&val),
                Err(msg) => ToolResult::err(msg),
            })
        }
        "task_modify" => {
            let mut not_before_val: Option<Value> = None;
            if let Some(raw_nb) = args.get("not_before") {
                match raw_nb {
                    Value::Null => not_before_val = Some(Value::Null),
                    Value::String(s)
                        if matches!(s.trim().to_ascii_lowercase().as_str(), "" | "none" | "clear") =>
                    {
                        not_before_val = Some(Value::Null);
                    }
                    Value::String(s) => {
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as i64)
                            .unwrap_or(0);
                        match parse_schedule_time_str(s, now_ms) {
                            Ok(ps) => not_before_val = Some(ps.to_json_value()),
                            Err(reason) => return Ok(ToolResult::err(format!("Cannot modify: {reason}"))),
                        }
                    }
                    Value::Number(n) => match n.as_f64() {
                        Some(f) => match parse_schedule_time_number(f) {
                            Ok(ps) => not_before_val = Some(ps.to_json_value()),
                            Err(reason) => return Ok(ToolResult::err(format!("Cannot modify: {reason}"))),
                        },
                        None => return Ok(ToolResult::err("Cannot modify: invalid not_before")),
                    },
                    _ => return Ok(ToolResult::err("Cannot modify: invalid not_before")),
                }
            }

            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            params.insert("task".into(), json!(str_field(args, "task").unwrap_or("")));
            insert_if_defined(&mut params, args, "title", "title");
            insert_if_defined(&mut params, args, "priority", "priority");
            if let Some(nb) = not_before_val {
                params.insert("notBefore".into(), nb);
            }
            insert_if_defined(&mut params, args, "finish_policy", "finishPolicy");
            insert_if_defined(&mut params, args, "workspace_mode", "workspaceMode");
            insert_if_defined(&mut params, args, "completion_mode", "completionMode");
            insert_if_defined(&mut params, args, "session_sharing", "sessionSharing");
            insert_if_defined(&mut params, args, "auto_compact", "autoCompact");
            insert_if_defined(&mut params, args, "objective", "objective");
            insert_if_defined(&mut params, args, "handoff", "handoff");
            insert_if_defined(&mut params, args, "message", "message");
            insert_if_defined(&mut params, args, "worker", "worker");
            insert_if_defined(&mut params, args, "model", "model");
            insert_if_defined(&mut params, args, "effort", "effort");
            insert_if_defined(&mut params, args, "tags", "tags");
            insert_if_defined(&mut params, args, "add_depends_on", "addDependsOn");
            insert_if_defined(&mut params, args, "remove_depends_on", "removeDependsOn");
            Ok(match call_rpc(client, "agent.taskModify", Value::Object(params))? {
                Ok(val) => reply_ok_result(&val),
                Err(msg) => ToolResult::err(msg),
            })
        }
        "project_settings" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            insert_if_nonempty_str(&mut params, args, "project", "project");
            Ok(
                match call_rpc(client, "agent.projectSettings", Value::Object(params))? {
                    Ok(val) if val.is_null() => {
                        ToolResult::err("This session is not working on a task in a project.")
                    }
                    Ok(val) => ToolResult::ok(format_value_text(&val)),
                    Err(msg) => ToolResult::err(msg),
                },
            )
        }
        "project_add" => {
            let mut policy = Map::new();
            insert_if_defined(&mut policy, args, "finish", "finish");
            insert_if_defined(&mut policy, args, "landing_target", "landingTarget");
            insert_if_defined(&mut policy, args, "workspace_mode", "workspaceMode");
            insert_if_defined(&mut policy, args, "pool_size", "poolSize");
            insert_if_defined(&mut policy, args, "loomfs", "loomfs");

            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            insert_if_defined(&mut params, args, "root", "root");
            insert_if_defined(&mut params, args, "name", "name");
            insert_if_defined(&mut params, args, "create_directory", "createDirectory");
            insert_if_defined(&mut params, args, "init_vcs", "initVcs");
            insert_if_defined(&mut params, args, "scaffolding_git", "scaffoldingGit");
            insert_if_defined(&mut params, args, "workspace_location", "workspaceLocation");
            insert_if_defined(&mut params, args, "workspace_root", "workspaceRoot");
            match (val_field(args, "checks"), val_field(args, "check")) {
                (Some(_), Some(_)) => {
                    return Ok(ToolResult::err("Pass either 'checks' or 'check', not both."));
                }
                (Some(v), None) | (None, Some(v)) => {
                    params.insert("checks".into(), v.clone());
                }
                (None, None) => {}
            }
            insert_if_defined(&mut params, args, "post_landing", "postLanding");
            if !policy.is_empty() {
                params.insert("policy".into(), Value::Object(policy));
            }
            insert_if_defined(&mut params, args, "grant_directory", "grantDirectory");
            insert_if_defined(&mut params, args, "restart", "restart");

            Ok(match call_rpc(client, "agent.projectAdd", Value::Object(params))? {
                Ok(val) => reply_ok_result(&val),
                Err(msg) => ToolResult::err(msg),
            })
        }
        "project_settings_update" => {
            let mut policy = Map::new();
            insert_if_defined(&mut policy, args, "finish", "finish");
            insert_if_defined(&mut policy, args, "landing_target", "landingTarget");
            insert_if_defined(&mut policy, args, "push_remote", "pushRemote");
            insert_if_defined(&mut policy, args, "upstream_remote", "upstreamRemote");
            insert_if_defined(&mut policy, args, "fork_only", "forkOnly");
            insert_if_defined(&mut policy, args, "finish_instruction", "finishInstruction");
            insert_if_defined(&mut policy, args, "session_share", "sessionShare");
            insert_if_defined(&mut policy, args, "completion", "completion");
            insert_if_defined(&mut policy, args, "epoch", "epoch");
            insert_if_defined(&mut policy, args, "workspace_mode", "workspaceMode");
            insert_if_defined(&mut policy, args, "pool_size", "poolSize");
            insert_if_defined(&mut policy, args, "workspace_root", "workspaceRoot");
            insert_if_defined(&mut policy, args, "workspace_location", "workspaceLocation");
            insert_if_defined(&mut policy, args, "prune_on_release", "pruneOnRelease");
            insert_if_defined(&mut policy, args, "prepare", "prepare");
            insert_if_defined(&mut policy, args, "quota_auto_resume", "quotaAutoResume");
            insert_if_defined(&mut policy, args, "prompt_orientation", "promptOrientation");
            insert_if_defined(&mut policy, args, "prompt_seed", "promptSeed");
            insert_if_defined(&mut policy, args, "dependency_store", "dependencyStore");
            insert_if_defined(&mut policy, args, "cow", "cow");
            insert_if_defined(&mut policy, args, "loomfs", "loomfs");

            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            insert_if_nonempty_str(&mut params, args, "project", "project");
            insert_if_defined(&mut params, args, "name", "name");
            match (val_field(args, "checks"), val_field(args, "check")) {
                (Some(_), Some(_)) => {
                    return Ok(ToolResult::err("Pass either 'checks' or 'check', not both."));
                }
                (Some(v), None) | (None, Some(v)) => {
                    params.insert("checks".into(), v.clone());
                }
                (None, None) => {}
            }
            insert_if_defined(&mut params, args, "check_groups", "checkGroups");
            insert_if_defined(&mut params, args, "post_landing", "postLanding");
            if !policy.is_empty() {
                params.insert("policy".into(), Value::Object(policy));
            }

            Ok(
                match call_rpc(client, "agent.projectUpdateSettings", Value::Object(params))? {
                    Ok(val) => reply_ok_result(&val),
                    Err(msg) => ToolResult::err(msg),
                },
            )
        }
        "ask_human" => {
            let question = str_field(args, "question").unwrap_or("");
            let header = str_field(args, "header");
            let supplied_options = match args.get("options") {
                Some(Value::String(s)) => parse_option_list(s),
                Some(Value::Array(arr)) => arr
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, entry)| match entry {
                        Value::String(s) => Some(QuestionOption {
                            id: format!("opt{}", idx + 1),
                            label: s.clone(),
                            detail: None,
                        }),
                        Value::Object(obj) => {
                            let label = obj.get("label")?.as_str()?.to_string();
                            let detail = obj
                                .get("detail")
                                .and_then(Value::as_str)
                                .filter(|d| !d.is_empty())
                                .map(str::to_string);
                            Some(QuestionOption {
                                id: format!("opt{}", idx + 1),
                                label,
                                detail,
                            })
                        }
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };
            let explicit_multi = bool_field(args, "multi_select") == Some(true)
                || bool_field(args, "multiSelect") == Some(true)
                || bool_field(args, "is_multi_select") == Some(true)
                || bool_field(args, "multiple") == Some(true);
            let initial_kind = if explicit_multi {
                "multi"
            } else if !supplied_options.is_empty() {
                "choice"
            } else {
                "text"
            };
            let asked = normalise_ask(question, header, initial_kind, supplied_options);

            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            params.insert("origin".into(), json!("ask_human"));
            params.insert("kind".into(), json!(asked.kind));
            params.insert("question".into(), json!(asked.question));
            if let Some(h) = asked.header {
                params.insert("header".into(), json!(h));
            }
            if !asked.options.is_empty() {
                let opts: Vec<Value> = asked.options.iter().map(QuestionOption::to_json).collect();
                params.insert("options".into(), Value::Array(opts));
            }

            Ok(match call_rpc(client, "question.ask", Value::Object(params))? {
                Ok(val) => ToolResult::ok(
                    val.get("reply")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ),
                Err(msg) => ToolResult::err(format!("Could not reach the operator: Error: {msg}")),
            })
        }
        "checkpoint" => {
            let phase = str_field(args, "phase").unwrap_or("");
            let done = str_field(args, "done").unwrap_or("");
            let next = str_field(args, "next").unwrap_or("");
            let params = json!({
                "sessionId": "",
                "origin": "checkpoint",
                "kind": "choice",
                "header": phase,
                "question": format!("Finished: {done}\n\n  Proposed next: {next}"),
                "options": [
                    { "id": "continue", "label": "Carry on", "detail": "Do exactly what you proposed." },
                    { "id": "redirect", "label": "Do something else", "detail": "Follow the note instead." },
                    { "id": "stop", "label": "Stop here", "detail": "Leave a handoff and end the run." }
                ]
            });
            Ok(match call_rpc(client, "question.ask", params)? {
                Ok(val) => ToolResult::ok(
                    val.get("reply")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ),
                Err(msg) => ToolResult::err(format!("Could not reach the operator: Error: {msg}")),
            })
        }
        "task_complete" => {
            let pr_title = str_field(args, "pr_title").or_else(|| str_field(args, "prTitle"));
            let pr_body = str_field(args, "pr_body").or_else(|| str_field(args, "prBody"));
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            params.insert(
                "summary".into(),
                json!(str_field(args, "summary").unwrap_or("")),
            );
            if let Some(t) = pr_title.filter(|s| !s.is_empty()) {
                params.insert("prTitle".into(), json!(t));
            }
            if let Some(b) = pr_body.filter(|s| !s.is_empty()) {
                params.insert("prBody".into(), json!(b));
            }
            Ok(
                match call_rpc(client, "agent.complete", Value::Object(params))? {
                    Ok(result)
                        if matches!(
                            result["status"].as_str(),
                            Some("idle" | "waiting_workers")
                        ) =>
                    {
                        reply_ok_result(&result)
                    }
                    Ok(_) => ToolResult::ok("Recorded. The controller is landing the work."),
                    Err(msg) => {
                        ToolResult::err(format!("Could not report completion: Error: {msg}"))
                    }
                },
            )
        }
        "turn_complete" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            insert_if_nonempty_str(&mut params, args, "summary", "reason");
            Ok(
                match call_rpc(client, "agent.turnComplete", Value::Object(params))? {
                    Ok(val) => reply_ok_result(&val),
                    Err(msg) => ToolResult::err(msg),
                },
            )
        }
        "wait_workers" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            insert_if_defined(&mut params, args, "watch_mode", "watchMode");
            insert_if_defined(&mut params, args, "interval_minutes", "intervalMinutes");
            Ok(
                match call_rpc(client, "agent.waitWorkers", Value::Object(params))? {
                    Ok(val) => reply_ok_result(&val),
                    Err(msg) => ToolResult::err(msg),
                },
            )
        }
        "await_human" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            params.insert(
                "reason".into(),
                json!(str_field(args, "reason").unwrap_or("")),
            );
            insert_if_nonempty_str(&mut params, args, "state", "state");
            Ok(match call_rpc(client, "agent.awaitHuman", Value::Object(params))? {
                Ok(val) => reply_ok_result(&val),
                Err(msg) => ToolResult::err(format!("Could not hand this over: Error: {msg}")),
            })
        }
        "directory_add" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            params.insert("path".into(), json!(str_field(args, "path").unwrap_or("")));
            insert_if_defined(&mut params, args, "create", "create");
            insert_if_nonempty_str(&mut params, args, "reason", "reason");
            insert_if_nonempty_str(&mut params, args, "state", "state");
            insert_if_defined(&mut params, args, "restart", "restart");
            Ok(match call_rpc(client, "agent.addDirectory", Value::Object(params))? {
                Ok(val) => reply_ok_result(&val),
                Err(msg) => ToolResult::err(msg),
            })
        }
        "request_directory" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            params.insert("path".into(), json!(str_field(args, "path").unwrap_or("")));
            params.insert(
                "reason".into(),
                json!(str_field(args, "reason").unwrap_or("")),
            );
            insert_if_nonempty_str(&mut params, args, "state", "state");
            Ok(
                match call_rpc(client, "agent.requestDirectory", Value::Object(params))? {
                    // Never `isError` on a daemon reply — refusal is a real answer the agent acts on.
                    Ok(val) => ToolResult::ok(
                        val.get("reply")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    ),
                    Err(msg) => {
                        ToolResult::err(format!("Could not reach the operator: Error: {msg}"))
                    }
                },
            )
        }
        "land_work" => {
            let pr_title = str_field(args, "pr_title").or_else(|| str_field(args, "prTitle"));
            let pr_body = str_field(args, "pr_body").or_else(|| str_field(args, "prBody"));
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            insert_if_nonempty_str(&mut params, args, "summary", "summary");
            insert_if_nonempty_str(&mut params, args, "finishPolicy", "finishPolicy");
            if let Some(t) = pr_title.filter(|s| !s.is_empty()) {
                params.insert("prTitle".into(), json!(t));
            }
            if let Some(b) = pr_body.filter(|s| !s.is_empty()) {
                params.insert("prBody".into(), json!(b));
            }
            if let Some(Value::Array(arr)) = args.get("set_aside") {
                if !arr.is_empty() {
                    params.insert("setAside".into(), Value::Array(arr.clone()));
                }
            }
            Ok(match call_rpc(client, "agent.land", Value::Object(params))? {
                Ok(val) => {
                    let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
                    if !ok {
                        let reason = val
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        ToolResult::err(format!("Nothing was landed: {reason}"))
                    } else {
                        let next_branch = val.get("nextBranch").and_then(Value::as_str);
                        let branch = val.get("branch").and_then(Value::as_str);
                        let target = val.get("target").and_then(Value::as_str).unwrap_or("unknown");
                        if let (Some(nb), Some(br)) = (
                            next_branch.filter(|s| !s.is_empty()),
                            branch.filter(|s| !s.is_empty()),
                        ) {
                            let sha = val
                                .get("landedSha")
                                .and_then(Value::as_str)
                                .map(|s| utf8_prefix_chars(s, 8))
                                .unwrap_or("unknown");
                            ToolResult::ok(conversation_landing_result_text(sha, br, target, nb))
                        } else {
                            let target_display = val
                                .get("target")
                                .and_then(Value::as_str)
                                .unwrap_or("undefined");
                            ToolResult::ok(format!(
                                "This conversation continues in the trunk on {target_display} — no branch to switch to. The task is not finished; carry on."
                            ))
                        }
                    }
                }
                Err(msg) => ToolResult::err(format!("Could not land: Error: {msg}")),
            })
        }
        "project_list" => {
            let params = json!({ "sessionId": "" });
            Ok(match call_rpc(client, "agent.projectList", params)? {
                Ok(val) => ToolResult::ok(format_value_text(&val)),
                Err(msg) => ToolResult::err(format!("Error: {msg}")),
            })
        }
        "task_create" => {
            let mut not_before_val: Option<Value> = None;
            if let Some(raw_nb) = args.get("not_before") {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                let parsed: Result<ParsedSchedule, String> = match raw_nb {
                    Value::String(s) => parse_schedule_time_str(s, now_ms),
                    Value::Number(n) => match n.as_f64() {
                        Some(f) => parse_schedule_time_number(f),
                        None => Err("invalid not_before: not a finite number".to_string()),
                    },
                    _ => Err("invalid not_before: expected string or number".to_string()),
                };
                match parsed {
                    Ok(ps) => not_before_val = Some(ps.to_json_value()),
                    Err(reason) => return Ok(ToolResult::ok(format!("Not filed: {reason}"))),
                }
            }

            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            params.insert(
                "title".into(),
                json!(str_field(args, "title").unwrap_or("")),
            );
            insert_if_nonempty_str(&mut params, args, "prompt", "prompt");
            insert_if_nonempty_str(&mut params, args, "project", "project");
            insert_if_nonempty_str(&mut params, args, "kind", "kind");
            insert_if_nonempty_str(&mut params, args, "priority", "priority");
            if let Some(nb) = not_before_val {
                params.insert("notBefore".into(), nb);
            }
            insert_if_nonempty_str(&mut params, args, "assignee_hint", "assigneeHint");
            if bool_field(args, "aggregate") == Some(true) {
                params.insert("aggregate".into(), Value::Bool(true));
            }

            Ok(match call_rpc(client, "agent.createTask", Value::Object(params))? {
                Ok(val) => {
                    let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
                    if !ok {
                        let reason = val
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        ToolResult::ok(format!("Not filed: {reason}"))
                    } else {
                        let seq = val
                            .get("seq")
                            .and_then(Value::as_i64)
                            .map(|n| n.to_string())
                            .unwrap_or_default();
                        let where_part = val
                            .get("projectName")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(|name| format!(" in {name}"))
                            .unwrap_or_default();
                        let status = val.get("status").and_then(Value::as_str);
                        let not_before_ms = val.get("notBefore").and_then(Value::as_i64);
                        let state = match (status, not_before_ms) {
                            (Some("scheduled"), Some(ms)) => {
                                format!(" (scheduled for {})", format_iso_utc(ms))
                            }
                            (Some(s), _) if !s.is_empty() => format!(" ({s})"),
                            _ => String::new(),
                        };
                        let landing = val
                            .get("landingTarget")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(|lt| format!(" Landing into {lt}."))
                            .unwrap_or_default();
                        ToolResult::ok(format!("Filed as t{seq}{where_part}{state}.{landing}"))
                    }
                }
                Err(msg) => ToolResult::err(format!("Error: {msg}")),
            })
        }
        "task_split" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            insert_if_nonempty_str(&mut params, args, "approval", "approval");
            insert_if_nonempty_str(&mut params, args, "token", "token");
            insert_if_defined(&mut params, args, "watch_mode", "watchMode");
            insert_if_defined(&mut params, args, "interval_minutes", "intervalMinutes");
            let pieces: Vec<Value> = args
                .get("pieces")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let p = item.as_object()?;
                            let mut out = Map::new();
                            out.insert(
                                "title".into(),
                                p.get("instruction").cloned().unwrap_or(json!("")),
                            );
                            if let Some(s) = p.get("summary").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                out.insert("summary".into(), json!(s));
                            }
                            if let Some(tags) = p.get("tags").and_then(Value::as_array).filter(|t| !t.is_empty()) {
                                out.insert("modelTags".into(), Value::Array(tags.clone()));
                            }
                            if let Some(c) = p.get("class").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                out.insert("modelClass".into(), json!(c));
                            }
                            for key in ["adapter", "worker", "model", "effort"] {
                                if let Some(s) = p.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                    out.insert(key.into(), json!(s));
                                }
                            }
                            let deps = p
                                .get("depends_on")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            out.insert("dependsOn".into(), Value::Array(deps));
                            Some(Value::Object(out))
                        })
                        .collect()
                })
                .unwrap_or_default();
            params.insert("pieces".into(), Value::Array(pieces));

            Ok(match call_rpc(client, "agent.split", Value::Object(params))? {
                Ok(val) => reply_ok_result(&val),
                Err(msg) => ToolResult::err(format!("Error: {msg}")),
            })
        }
        "delegation_status" => {
            let params = json!({ "sessionId": "" });
            Ok(match call_rpc(client, "agent.delegationStatus", params)? {
                Ok(val) => reply_ok_result(&val),
                Err(msg) => ToolResult::err(msg),
            })
        }
        "subtask_brief" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            insert_if_defined(&mut params, args, "include_closed", "includeClosed");
            Ok(
                match call_rpc(client, "agent.subtaskBrief", Value::Object(params))? {
                    Ok(val) => reply_ok_result(&val),
                    Err(msg) => ToolResult::err(msg),
                },
            )
        }
        "subtask_brief_alarm" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            insert_if_defined(&mut params, args, "enabled", "enabled");
            insert_if_defined(&mut params, args, "interval_minutes", "intervalMinutes");
            insert_if_defined(&mut params, args, "early_on_settle", "earlyOnSettle");
            Ok(
                match call_rpc(client, "agent.subtaskBriefAlarm", Value::Object(params))? {
                    Ok(val) => reply_ok_result(&val),
                    Err(msg) => ToolResult::err(msg),
                },
            )
        }
        "debate_round" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            insert_if_defined(&mut params, args, "continue", "continue");
            if let Some(Value::Array(briefs)) = args.get("briefs") {
                params.insert("briefs".into(), Value::Array(briefs.clone()));
            }
            insert_if_defined(&mut params, args, "converged", "converged");
            insert_if_nonempty_str(&mut params, args, "agreement", "agreement");
            insert_if_nonempty_str(&mut params, args, "dissent", "dissent");
            insert_if_nonempty_str(&mut params, args, "confidence", "confidence");
            insert_if_nonempty_str(&mut params, args, "unresolved", "unresolved");
            Ok(
                match call_rpc(client, "agent.debateRound", Value::Object(params))? {
                    Ok(val) => reply_ok_result(&val),
                    Err(msg) => ToolResult::err(format!("Error: {msg}")),
                },
            )
        }
        "task_depend" => {
            let task_seq = val_field(args, "task").cloned().unwrap_or(json!(0));
            let deps_seq = val_field(args, "depends_on").cloned().unwrap_or(json!(0));
            let params = json!({
                "sessionId": "",
                "taskSeq": task_seq,
                "dependsOnSeq": deps_seq
            });
            Ok(match call_rpc(client, "agent.depend", params)? {
                Ok(val) => {
                    let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
                    if ok {
                        ToolResult::ok(format!("t{} now waits for t{}.", fmt_num(&task_seq), fmt_num(&deps_seq)))
                    } else {
                        let reason = val
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        ToolResult::err(format!("Not added: {reason}"))
                    }
                }
                Err(msg) => ToolResult::err(format!("Error: {msg}")),
            })
        }
        "handoff" => {
            let params = json!({
                "sessionId": "",
                "note": str_field(args, "note").unwrap_or("")
            });
            Ok(match call_rpc(client, "agent.handoff", params)? {
                Ok(_) => ToolResult::ok("Handoff recorded."),
                Err(msg) => ToolResult::err(format!("Error: {msg}")),
            })
        }
        "recurring_list" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            insert_if_nonempty_str(&mut params, args, "project", "project");
            insert_if_defined(&mut params, args, "include_disabled", "includeDisabled");
            Ok(match call_rpc(client, "agent.recurringList", Value::Object(params))? {
                Ok(val) => reply_ok_result(&val),
                Err(msg) => ToolResult::err(msg),
            })
        }
        "recurring_create" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            insert_if_nonempty_str(&mut params, args, "title", "title");
            insert_if_nonempty_str(&mut params, args, "prompt", "prompt");
            insert_schedule_arg(&mut params, args);
            insert_if_nonempty_str(&mut params, args, "timezone", "timezone");
            insert_if_nonempty_str(&mut params, args, "project", "project");
            insert_if_nonempty_str(&mut params, args, "priority", "priority");
            insert_if_nonempty_str(&mut params, args, "finish_policy", "finishPolicy");
            insert_if_nonempty_str(&mut params, args, "workspace_mode", "workspaceMode");
            insert_if_nonempty_str(&mut params, args, "overlap_policy", "overlapPolicy");
            insert_if_nonempty_str(&mut params, args, "missed_policy", "missedPolicy");
            insert_if_defined(&mut params, args, "max_runs", "maxRuns");
            insert_if_defined(&mut params, args, "enabled", "enabled");
            Ok(match call_rpc(client, "agent.recurringCreate", Value::Object(params))? {
                Ok(val) => reply_ok_result(&val),
                Err(msg) => ToolResult::err(msg),
            })
        }
        "recurring_update" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(""));
            insert_if_nonempty_str(&mut params, args, "id", "id");
            insert_if_defined(&mut params, args, "title", "title");
            insert_if_defined(&mut params, args, "prompt", "prompt");
            insert_schedule_arg(&mut params, args);
            insert_if_defined(&mut params, args, "timezone", "timezone");
            insert_if_defined(&mut params, args, "priority", "priority");
            insert_if_defined(&mut params, args, "finish_policy", "finishPolicy");
            insert_if_defined(&mut params, args, "workspace_mode", "workspaceMode");
            insert_if_defined(&mut params, args, "overlap_policy", "overlapPolicy");
            insert_if_defined(&mut params, args, "missed_policy", "missedPolicy");
            insert_if_defined(&mut params, args, "max_runs", "maxRuns");
            insert_if_defined(&mut params, args, "enabled", "enabled");
            Ok(match call_rpc(client, "agent.recurringUpdate", Value::Object(params))? {
                Ok(val) => reply_ok_result(&val),
                Err(msg) => ToolResult::err(msg),
            })
        }
        other => Ok(ToolResult::err(format!("No tool called '{other}'."))),
    }
}

fn insert_schedule_arg(obj: &mut Map<String, Value>, args: &Map<String, Value>) {
    let Some(val) = args.get("schedule") else {
        return;
    };
    if let Value::String(s) = val {
        let trimmed = s.trim();
        if trimmed.starts_with('{') {
            if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                obj.insert("schedule".to_string(), parsed);
                return;
            }
        }
    }
    obj.insert("schedule".to_string(), val.clone());
}

fn fmt_num(v: &Value) -> String {
    match v.as_i64() {
        Some(i) => i.to_string(),
        None => v.to_string(),
    }
}

pub const WORKER_TOOLS: &[ToolSpec] = &[
    ToolSpec {
        name: "task_read",
        title: "Read a task and its recorded history",
        description: "Read the task you are currently working on, including its whole thread and every prior run. Use this when an earlier reference or result matters. Pass `task` (a t-number like `t12`, or an id) to read another accessible task within this project or across projects (subject to mandate.projectIds) — deleted or inaccessible tasks are refused.",
        fields: &[FieldSpec {
            key: "task",
            field_type: FieldType::String,
            required: false,
            nullable: false,
            description: "Another accessible task to read (within this project or across projects), as a t-number (t12) or an id. Omit to read this task.",
        }],
    },
    ToolSpec {
        name: "task_list",
        title: "List tasks in this project or across projects",
        description: "List non-deleted Warmstart tasks (read-only). Omit `project` for this task’s project, pass a project name/id/root for another accessible project, or pass \"all\" for every accessible project (respects `mandate.projectIds`). Filter with optional `status` and `limit` (1–200, default 50).",
        fields: &[
            FieldSpec { key: "project", field_type: FieldType::String, required: false, nullable: false, description: "Target project name, UUID, root path, or \"all\". Omit for this task’s project." },
            FieldSpec { key: "status", field_type: FieldType::String, required: false, nullable: false, description: "Optional status filter (e.g. awaiting_human, paused_user, or comma-separated list)." },
            FieldSpec { key: "limit", field_type: FieldType::Int, required: false, nullable: false, description: "Maximum number of tasks to return (1–200, default 50)." },
        ],
    },
    ToolSpec {
        name: "task_resume",
        title: "Resume, retry, land, pause, or cancel another task",
        description: "Act on another accessible task within this project or across projects (respects `mandate.projectIds`; refuses self-targeting). `action`: `resume` (default), `resolve_retry`, `land`, `pause`, or `cancel` (never deletes). Optional `worker`/`model`/`effort`/`tags` reassign before acting.",
        fields: &[
            FieldSpec { key: "task", field_type: FieldType::String, required: true, nullable: false, description: "Target task reference (e.g. t1685, 1685, or UUID)." },
            FieldSpec { key: "action", field_type: FieldType::Enum(&["resume", "resolve_retry", "land", "pause", "cancel"]), required: false, nullable: false, description: "Action to perform (default: resume)." },
            FieldSpec { key: "message", field_type: FieldType::String, required: false, nullable: false, description: "Optional follow-up instruction or reason (required when resuming a completed task)." },
            FieldSpec { key: "worker", field_type: FieldType::String, required: false, nullable: true, description: "Optional worker label, UUID, or \"auto\"/null to reassign before acting." },
            FieldSpec { key: "model", field_type: FieldType::String, required: false, nullable: true, description: "Optional model id to pin before acting." },
            FieldSpec { key: "effort", field_type: FieldType::String, required: false, nullable: true, description: "Optional reasoning effort level." },
            FieldSpec { key: "tags", field_type: FieldType::StringList, required: false, nullable: true, description: "Optional model tags filter." },
        ],
    },
    ToolSpec {
        name: "task_modify",
        title: "Modify another task’s settings, routing, dependencies, or notes",
        description: "Modify safe fields on another accessible task within this project or across projects (respects `mandate.projectIds`). Supports title, priority, schedule (`not_before`; null/\"\"/\"none\"/\"clear\" clears), finish/workspace/completion/session/compaction/objective settings, handoff note, attributed `message`, worker/model/effort/tags routing, and adding/removing dependencies (`add_depends_on`, `remove_depends_on`). Never deletes tasks or edits mandate/budget/projectId.",
        fields: &[
            FieldSpec { key: "task", field_type: FieldType::String, required: true, nullable: false, description: "Target task reference (e.g. t1685, 1685, or UUID)." },
            FieldSpec { key: "title", field_type: FieldType::String, required: false, nullable: false, description: "New task title (non-empty)." },
            FieldSpec { key: "priority", field_type: FieldType::Enum(&["P0", "P1", "P2", "P3"]), required: false, nullable: false, description: "New priority (P0..P3)." },
            FieldSpec { key: "not_before", field_type: FieldType::StringOrNumber, required: false, nullable: true, description: "Schedule time (ISO-8601, +2h/30m, epoch ms), or null/\"\"/\"none\"/\"clear\" to clear." },
            FieldSpec { key: "finish_policy", field_type: FieldType::Enum(FINISH_POLICY_CHOICES), required: false, nullable: false, description: "Finish policy choice." },
            FieldSpec { key: "workspace_mode", field_type: FieldType::Enum(&["inherit", "worktree", "trunk"]), required: false, nullable: false, description: "Workspace mode choice." },
            FieldSpec { key: "completion_mode", field_type: FieldType::Enum(&["inherit", "autonomous", "checkpointed"]), required: false, nullable: false, description: "Completion mode choice." },
            FieldSpec { key: "session_sharing", field_type: FieldType::Enum(&["inherit", "on", "off"]), required: false, nullable: false, description: "Session sharing choice." },
            FieldSpec { key: "auto_compact", field_type: FieldType::Enum(&["inherit", "on", "off"]), required: false, nullable: false, description: "Auto-compact choice." },
            FieldSpec { key: "objective", field_type: FieldType::Enum(&["economy", "balanced", "velocity", "quality", "inherit"]), required: false, nullable: true, description: "Objective preset (economy, balanced, velocity, quality), or inherit/null." },
            FieldSpec { key: "handoff", field_type: FieldType::String, required: false, nullable: true, description: "Set or clear (null/\"\") handoff note." },
            FieldSpec { key: "message", field_type: FieldType::String, required: false, nullable: false, description: "Append an attributed note to the task thread without changing status." },
            FieldSpec { key: "worker", field_type: FieldType::String, required: false, nullable: true, description: "Worker label, UUID, or \"auto\"/null." },
            FieldSpec { key: "model", field_type: FieldType::String, required: false, nullable: true, description: "Model id pin or null." },
            FieldSpec { key: "effort", field_type: FieldType::String, required: false, nullable: true, description: "Reasoning effort level or null." },
            FieldSpec { key: "tags", field_type: FieldType::StringList, required: false, nullable: true, description: "Model tags filter or null." },
            FieldSpec { key: "add_depends_on", field_type: FieldType::StringList, required: false, nullable: false, description: "Prerequisite task references (e.g. t1684) to wait on." },
            FieldSpec { key: "remove_depends_on", field_type: FieldType::StringList, required: false, nullable: false, description: "Prerequisite task references (e.g. t1684) to stop waiting on." },
        ],
    },
    ToolSpec {
        name: "project_settings",
        title: "Read project settings",
        description: "Read how a project lands work (finish policy, target, remotes, checks, post-landing, workspace/completion modes, mandate). Omit `project` for this task’s project; use `project_settings_update` to change settings.",
        fields: &[FieldSpec {
            key: "project",
            field_type: FieldType::String,
            required: false,
            nullable: false,
            description: "Optional target project by name, UUID, or root path. Omit for this task’s project.",
        }],
    },
    ToolSpec {
        name: "project_add",
        title: "Create or register a project",
        description: "Register a project directory in Warmstart (creating the folder and optionally initializing git/jj, checks, policy, and starter config). Restores archived/deleted projects at the same root. Pass `grant_directory: true` to attach the new root to this task as well.",
        fields: &[
            FieldSpec { key: "root", field_type: FieldType::String, required: true, nullable: false, description: "Absolute path to the project directory" },
            FieldSpec { key: "name", field_type: FieldType::String, required: false, nullable: false, description: "Display name (defaults to directory/config name)" },
            FieldSpec { key: "create_directory", field_type: FieldType::Boolean, required: false, nullable: false, description: "Create `root` if missing (default true)" },
            FieldSpec { key: "init_vcs", field_type: FieldType::Enum(&["none", "git", "jj"]), required: false, nullable: false, description: "Initialize repo if not already a git repo" },
            FieldSpec { key: "scaffolding_git", field_type: FieldType::Enum(&["commit", "ignore", "local"]), required: false, nullable: false, description: "How to handle starter config in git" },
            FieldSpec { key: "workspace_location", field_type: FieldType::Enum(&["managed", "custom"]), required: false, nullable: false, description: "Managed pool location or custom path" },
            FieldSpec { key: "workspace_root", field_type: FieldType::String, required: false, nullable: false, description: "Custom workspace pool path (same drive)" },
            FieldSpec { key: "checks", field_type: FieldType::StringList, required: false, nullable: false, description: "Landing verify check commands written to `.warmstart/project.json` under `check`" },
            FieldSpec { key: "check", field_type: FieldType::StringList, required: false, nullable: false, description: "Alias for `checks` (landing verify commands under `check`)" },
            FieldSpec { key: "post_landing", field_type: FieldType::StringList, required: false, nullable: false, description: "Commands to run after landing" },
            FieldSpec { key: "finish", field_type: FieldType::Enum(FINISH_POLICY_CHOICES), required: false, nullable: false, description: "Finish policy" },
            FieldSpec { key: "landing_target", field_type: FieldType::String, required: false, nullable: false, description: "Target branch (default main)" },
            FieldSpec { key: "workspace_mode", field_type: FieldType::Enum(&["worktree", "trunk"]), required: false, nullable: false, description: "Default workspace mode" },
            FieldSpec { key: "pool_size", field_type: FieldType::Int, required: false, nullable: false, description: "Workspace pool size (0–32)" },
            FieldSpec { key: "loomfs", field_type: FieldType::Unknown, required: false, nullable: true, description: "Optional LoomFS pool backend config object (`workspaces.loomfs`) or null" },
            FieldSpec { key: "grant_directory", field_type: FieldType::Boolean, required: false, nullable: false, description: "Also attach the project root to this task" },
            FieldSpec { key: "restart", field_type: FieldType::Boolean, required: false, nullable: false, description: "With `grant_directory`: restart this run so sandboxes pick it up (default true)" },
        ],
    },
    ToolSpec {
        name: "project_settings_update",
        title: "Update project settings",
        description: "Update a project’s name, landing verify checks (saved to `.warmstart/project.json` under `check` / `checkGroups`), post-landing commands, or `.warmstart/project.json` policy directly. Omit `project` to target this task’s project.",
        fields: &[
            FieldSpec { key: "project", field_type: FieldType::String, required: false, nullable: false, description: "Target project by name, UUID, or root path. Omit for this task’s project." },
            FieldSpec { key: "name", field_type: FieldType::String, required: false, nullable: false, description: "Rename the project in Warmstart" },
            FieldSpec { key: "finish", field_type: FieldType::Enum(FINISH_POLICY_CHOICES), required: false, nullable: false, description: "Finish policy" },
            FieldSpec { key: "landing_target", field_type: FieldType::String, required: false, nullable: false, description: "Landing target branch" },
            FieldSpec { key: "push_remote", field_type: FieldType::String, required: false, nullable: true, description: "Push remote (empty/null/origin clears)" },
            FieldSpec { key: "upstream_remote", field_type: FieldType::String, required: false, nullable: true, description: "Upstream remote (never origin; empty/null clears)" },
            FieldSpec { key: "fork_only", field_type: FieldType::StringList, required: false, nullable: true, description: "Fork-only repo-relative paths" },
            FieldSpec { key: "finish_instruction", field_type: FieldType::String, required: false, nullable: true, description: "Custom finish instruction" },
            FieldSpec { key: "session_share", field_type: FieldType::Enum(&["on", "off", "inherit"]), required: false, nullable: false, description: "Session sharing" },
            FieldSpec { key: "completion", field_type: FieldType::Enum(&["autonomous", "checkpointed", "inherit"]), required: false, nullable: false, description: "Completion mode" },
            FieldSpec { key: "epoch", field_type: FieldType::Unknown, required: false, nullable: true, description: "Context rollout (Epochs) policy object (`session.epoch`) or null" },
            FieldSpec { key: "workspace_mode", field_type: FieldType::Enum(&["worktree", "trunk"]), required: false, nullable: false, description: "Default workspace mode" },
            FieldSpec { key: "pool_size", field_type: FieldType::Int, required: false, nullable: false, description: "Workspace pool size (0–32)" },
            FieldSpec { key: "workspace_root", field_type: FieldType::String, required: false, nullable: false, description: "Workspace pool root (relative to project root)" },
            FieldSpec { key: "workspace_location", field_type: FieldType::Enum(&["managed", "custom"]), required: false, nullable: false, description: "Managed pool location or custom path" },
            FieldSpec { key: "prune_on_release", field_type: FieldType::StringList, required: false, nullable: true, description: "Ignored repo-relative dirs pruned on slot release" },
            FieldSpec { key: "prepare", field_type: FieldType::StringList, required: false, nullable: false, description: "Prepare commands run on fresh workspaces" },
            FieldSpec { key: "quota_auto_resume", field_type: FieldType::Boolean, required: false, nullable: false, description: "Auto-resume after quota reset" },
            FieldSpec { key: "prompt_orientation", field_type: FieldType::Enum(&["auto", "off"]), required: false, nullable: false, description: "Orientation docs guidance" },
            FieldSpec { key: "prompt_seed", field_type: FieldType::String, required: false, nullable: true, description: "Cold-start seed prompt" },
            FieldSpec { key: "checks", field_type: FieldType::StringList, required: false, nullable: false, description: "Landing verify check commands written to `.warmstart/project.json` under `check`" },
            FieldSpec { key: "check", field_type: FieldType::StringList, required: false, nullable: false, description: "Alias for `checks` (landing verify commands under `check`)" },
            FieldSpec { key: "check_groups", field_type: FieldType::Unknown, required: false, nullable: true, description: "Optional staged landing verify checks (`checkGroups`) as array of string arrays, or null to clear" },
            FieldSpec { key: "post_landing", field_type: FieldType::StringList, required: false, nullable: false, description: "Commands run after landing" },
            FieldSpec { key: "dependency_store", field_type: FieldType::Unknown, required: false, nullable: true, description: "Shared dependency store config object or null" },
            FieldSpec { key: "cow", field_type: FieldType::Unknown, required: false, nullable: true, description: "Copy-on-write clone config object or null" },
            FieldSpec { key: "loomfs", field_type: FieldType::Unknown, required: false, nullable: true, description: "Optional LoomFS pool backend config object (`workspaces.loomfs`) or null" },
        ],
    },
    ToolSpec {
        name: "ask_human",
        title: "Ask the operator a question and wait for the answer",
        description: "Put a question to the operator and wait for a real answer. Use this instead of guessing whenever the answer changes what you build. Offer options when there is a fixed set of sensible ones — the operator answers those in one click. Put each one in `options`, one per entry, rather than lettering them out inside `question`: only `options` becomes buttons, and a question that also lists them in its prose is answered twice over. Set `multi_select` to true (or `multiSelect`) if the operator can choose more than one option (checkboxes). Leave options empty for an open question. If nobody answers in time you are told so plainly; stop rather than guessing.",
        fields: &[
            FieldSpec { key: "question", field_type: FieldType::String, required: true, nullable: false, description: "The question, in full. The operator sees exactly this text. State the decision and the context for it; leave the choices themselves to `options`." },
            FieldSpec { key: "header", field_type: FieldType::String, required: false, nullable: false, description: "A few words naming the decision, e.g. \"Auth approach\"" },
            FieldSpec { key: "options", field_type: FieldType::AskOptions, required: false, nullable: false, description: "Leave empty for an open question" },
            FieldSpec { key: "multi_select", field_type: FieldType::Boolean, required: false, nullable: false, description: "May the operator choose more than one option (checkboxes)? Set true for multiple selection." },
            FieldSpec { key: "multiSelect", field_type: FieldType::Boolean, required: false, nullable: false, description: "Alias for multi_select" },
            FieldSpec { key: "is_multi_select", field_type: FieldType::Boolean, required: false, nullable: false, description: "Alias for multi_select" },
            FieldSpec { key: "multiple", field_type: FieldType::Boolean, required: false, nullable: false, description: "Alias for multi_select" },
        ],
    },
    ToolSpec {
        name: "checkpoint",
        title: "Report a finished phase and wait for the go-ahead",
        description: "Call this at a phase boundary when the task is being run in phases. Say what you have done and what you propose to do next, then wait. The operator can let you carry on, redirect you, or stop you. Do not use this to ask a question — `ask_human` is for that.",
        fields: &[
            FieldSpec { key: "phase", field_type: FieldType::String, required: true, nullable: false, description: "A few words naming the phase just finished" },
            FieldSpec { key: "done", field_type: FieldType::String, required: true, nullable: false, description: "What you actually did in it" },
            FieldSpec { key: "next", field_type: FieldType::String, required: true, nullable: false, description: "What you propose to do next, in one or two sentences" },
        ],
    },
    ToolSpec {
        name: "task_complete",
        title: "Report that the task is finished",
        description: "Call this when the work is done. The controller will run the project checks and land the branch according to project policy. Nothing else marks a task complete.",
        fields: &[
            FieldSpec { key: "summary", field_type: FieldType::String, required: true, nullable: false, description: "One line: what was done" },
            FieldSpec { key: "pr_title", field_type: FieldType::String, required: false, nullable: false, description: "When landing under pull-request: a concise, public-safe pull request title. Omit to let the controller summarize from commits." },
            FieldSpec { key: "prTitle", field_type: FieldType::String, required: false, nullable: false, description: "Alias for pr_title." },
            FieldSpec { key: "pr_body", field_type: FieldType::String, required: false, nullable: false, description: "When landing under pull-request: a public-safe pull request description. Omit to let the controller summarize from commits." },
            FieldSpec { key: "prBody", field_type: FieldType::String, required: false, nullable: false, description: "Alias for pr_body." },
        ],
    },
    ToolSpec {
        name: "turn_complete",
        title: "End this turn",
        description: "Finish this turn and leave the task open. The task rests at Idle or keeps waiting for workers when a watch is armed.",
        fields: &[
            FieldSpec { key: "summary", field_type: FieldType::String, required: false, nullable: false, description: "Optional short turn summary." },
        ],
    },
    ToolSpec {
        name: "wait_workers",
        title: "Wait for subtasks",
        description: "Watch direct subtasks in progressive or batch mode. Either mode supports periodic updates and alerts after 60 minutes without activity. Read individual details with task_read.",
        fields: &[
            FieldSpec { key: "watch_mode", field_type: FieldType::Enum(&["progressive", "batch"]), required: false, nullable: false, description: "Wake on each settlement (progressive) or when all settle (batch)." },
            FieldSpec { key: "interval_minutes", field_type: FieldType::Int, required: false, nullable: false, description: "Optional minutes between progress updates (5–1440, or 0 for no periodic updates)." },
        ],
    },
    ToolSpec {
        name: "await_human",
        title: "Hand the task back to a person and stop",
        description: "Call this when you have gone as far as you can and the rest genuinely needs a person: a step only they can take, a decision that is theirs to make, or work they have said they will close out themselves. It is NOT a way to finish early — if the work is done, call `task_complete`; if you only need an answer to carry on, call `ask_human`, which waits and lets you continue. This one ends the run. Nothing is landed, committed or discarded, and the task rests where a person can see your reason and reply. For a routine end of turn, simply reply or use `turn_complete`.",
        fields: &[
            FieldSpec { key: "reason", field_type: FieldType::String, required: true, nullable: false, description: "One line: what a person now has to decide or do. They see exactly this on the task." },
            FieldSpec { key: "state", field_type: FieldType::String, required: false, nullable: false, description: "Where things stand — what is done, what is not, and where the work is. Recorded as the handoff, so a successor does not pay to rediscover the state of the branch." },
        ],
    },
    ToolSpec {
        name: "directory_add",
        title: "Add and attach a directory to this task",
        description: "Add (and optionally create) a directory outside your workspace and attach it to this task. Follows the operator’s directory access mode: in Trust mode it creates/attaches directly; in Confirm mode it prompts the operator with Yes / No (plus optional rejection reason) first. By default restarts this run so sandboxes pick it up writable — put context in `state` before calling. Pass `restart: false` to attach without stopping.",
        fields: &[
            FieldSpec { key: "path", field_type: FieldType::String, required: true, nullable: false, description: "Full absolute path to the directory" },
            FieldSpec { key: "create", field_type: FieldType::Boolean, required: false, nullable: false, description: "Create the directory if missing (default true)" },
            FieldSpec { key: "reason", field_type: FieldType::String, required: false, nullable: false, description: "Short note recorded with the attachment" },
            FieldSpec { key: "state", field_type: FieldType::String, required: false, nullable: false, description: "Where things stand, recorded for the resumed run when restarting" },
            FieldSpec { key: "restart", field_type: FieldType::Boolean, required: false, nullable: false, description: "Restart this run to widen sandbox roots (default true)" },
        ],
    },
    ToolSpec {
        name: "request_directory",
        title: "Ask the operator to grant a directory outside your workspace",
        description: "Call this whenever the work needs to look up, read, or write a directory outside your workspace instead of asking the operator to attach it manually. Name the full absolute path and why you need it. In Trust mode Warmstart auto-approves immediately; in Confirm mode the operator gets a Yes / No card (with optional rejection reason). If refused, or the path is wrong, or already granted, you are told so and carry on in this same turn. When granted, this run ENDS and a new run resumes this conversation with the directory writable — put everything you have worked out into `state`. Ask once: asking for a directory you already have is refused.",
        fields: &[
            FieldSpec { key: "path", field_type: FieldType::String, required: true, nullable: false, description: "The full absolute path of the directory, e.g. C:\\Dev\\site or /Users/me/site" },
            FieldSpec { key: "reason", field_type: FieldType::String, required: true, nullable: false, description: "Why the work needs it, in one line. The operator sees exactly this and is deciding whether to hand an agent write access to it." },
            FieldSpec { key: "state", field_type: FieldType::String, required: false, nullable: false, description: "Where things stand — what is already done, what is left, and what you were about to do with this directory. Recorded as the handoff, and read by the run that picks the grant up." },
        ],
    },
    ToolSpec {
        name: "land_work",
        title: "Land this conversation's committed work",
        description: "In a conversation, after you have committed: call this when the person has asked you to land the work. It rebases your branch onto the landing target, runs the project checks, and merges or pushes according to the project policy. Commit first with `git` yourself — this does not commit — and never merge or push to the target by hand. It is NOT `task_complete` and it ends nothing: the conversation carries on, and the reply names the new branch to keep working on. It refuses on anything that is not a conversation, and on a landing that would not be safe, and tells you why.",
        fields: &[
            FieldSpec { key: "summary", field_type: FieldType::String, required: false, nullable: false, description: "One line: what this landing contains. Recorded on the thread beside it." },
            FieldSpec { key: "finishPolicy", field_type: FieldType::Enum(&["commit-and-merge", "commit-and-push", "pull-request"]), required: false, nullable: false, description: "How far to take it, when the person named one. Omit to use the project's own policy." },
            FieldSpec { key: "pr_title", field_type: FieldType::String, required: false, nullable: false, description: "When landing under pull-request: a concise, public-safe pull request title. Omit to let the controller summarize from commits." },
            FieldSpec { key: "prTitle", field_type: FieldType::String, required: false, nullable: false, description: "Alias for pr_title." },
            FieldSpec { key: "pr_body", field_type: FieldType::String, required: false, nullable: false, description: "When landing under pull-request: a public-safe pull request description. Omit to let the controller summarize from commits." },
            FieldSpec { key: "prBody", field_type: FieldType::String, required: false, nullable: false, description: "Alias for pr_body." },
            FieldSpec { key: "set_aside", field_type: FieldType::IntList, required: false, nullable: false, description: "Delegated pieces (t-numbers, digits only) you reviewed and deliberately did not merge. Without this, a landing is refused while a completed piece’s branch is not in yours." },
        ],
    },
    ToolSpec {
        name: "project_list",
        title: "List registered projects",
        description: "List the active Warmstart projects (name, id, root directory, VCS, and which one this task belongs to). Read-only. Use the returned project name, id, or root with `task_create` (`project` / `--project`) when filing work for another repository.",
        fields: &[],
    },
    ToolSpec {
        name: "task_create",
        title: "File a follow-up task",
        description: "File work that should not be part of this task. It inherits a narrowed version of this task's authority and a share of its budget, and goes through the admission gate. Pass `--kind conversation` for an interactive conversation task (cannot be combined with `aggregate`); omit for normal `work`. Pass `not_before` (ISO-8601 timestamp, relative delay like `+2h`/`30m`/`+2d`, or Unix epoch ms) to schedule the task to start no earlier than that time. Pass `project` (project name, UUID, or root directory path; see `project_list`) to file the task into another registered project — omitted, it defaults to this task’s project. Pass `aggregate` only within the same project when you will review and land the piece yourself: it branches off your branch and merges back into it, and nothing reaches the trunk until you land it. Telling the piece \"do not land to main\" in its prompt cannot do this — landing is the daemon’s job, not the agent’s, so the finish policy would merge it onto the trunk anyway.",
        fields: &[
            FieldSpec { key: "title", field_type: FieldType::String, required: true, nullable: false, description: "" },
            FieldSpec { key: "prompt", field_type: FieldType::String, required: false, nullable: false, description: "" },
            FieldSpec { key: "project", field_type: FieldType::String, required: false, nullable: false, description: "Target project by name, UUID, or root directory path (call `project_list` to inspect registered projects). Omit to file into this task’s project." },
            FieldSpec { key: "kind", field_type: FieldType::Enum(&["work", "conversation"]), required: false, nullable: false, description: "Task kind (`work` default, or `conversation` for an interactive conversation thread; cannot be combined with `aggregate`)." },
            FieldSpec { key: "priority", field_type: FieldType::Enum(&["P0", "P1", "P2", "P3"]), required: false, nullable: false, description: "Priority (`P0` highest through `P3`, default `P2`)." },
            FieldSpec { key: "not_before", field_type: FieldType::StringOrNumber, required: false, nullable: false, description: "Schedule the task to start no earlier than this time (holds it in `scheduled` until due): ISO-8601 timestamp (e.g. \"2026-12-27T10:00:00-08:00\" or \"2026-12-27T18:00:00Z\"), relative delay (e.g. \"+2h\", \"30m\", \"+2d\"), or Unix epoch milliseconds. Omit to queue immediately." },
            FieldSpec { key: "assignee_hint", field_type: FieldType::Enum(&["human", "any"]), required: false, nullable: false, description: "" },
            FieldSpec { key: "aggregate", field_type: FieldType::Boolean, required: false, nullable: false, description: "File this as a piece you will aggregate: it lands into your own branch, not the project’s target. Same project only; omit it for standalone work." },
        ],
    },
    ToolSpec {
        name: "task_split",
        title: "Delegate work to other agents, or break a plan into subtasks",
        description: "File work for other agents in one call, as concrete pieces each with its own full instruction. A Plan & Split uses it to file its plan; any other task or conversation uses it to delegate, when delegation is on for it (you are refused with the reason when it is not). The operator approves the pieces before anything is filed — unless they asked for this delegation with /delegate — so make each piece legible on a card. Each piece must be completable by an agent that has NOT read this conversation, so its instruction has to carry its own context: what to change, where, and what done looks like. Pieces without dependency edges may run in parallel. If the plan calls for sequential execution or landing, encode that order with depends_on; otherwise add an edge only where it is genuinely needed, because it costs a subtask’s wait. HOW MANY PIECES is decided by the task, not by you, and your own instructions say which: a Plan & Split files two or more and you are woken again when every piece has settled; a delegation files one or more, each committed on its own branch for you to review and merge when you are told they have settled. After this returns, do what its reply says — the delegated work is no longer yours to do.",
        fields: &[
            FieldSpec { key: "watch_mode", field_type: FieldType::Enum(&["progressive", "batch"]), required: false, nullable: false, description: "Wake on each settlement (progressive) or when all settle (batch)." },
            FieldSpec { key: "interval_minutes", field_type: FieldType::Int, required: false, nullable: false, description: "Optional minutes between progress updates (5–1440, or 0 for no periodic updates)." },
            FieldSpec { key: "pieces", field_type: FieldType::SplitPieces, required: false, nullable: false, description: "As many pieces as this task allows: two or more for a Plan & Split, one or more for a delegation. Anything else is refused with the reason." },
            FieldSpec { key: "approval", field_type: FieldType::String, required: false, nullable: false, description: "Instead of `pieces`: the approval card id an earlier task_split reply or the operator’s approval gave you, once they have answered it. Files exactly the pieces they approved; do not send them again." },
            FieldSpec { key: "token", field_type: FieldType::String, required: false, nullable: false, description: "Session delegation token obtained from `delegation_status`. When delegation is enabled and all pieces target allowed tiers or models, passing this token auto-approves the delegation." },
        ],
    },
    ToolSpec {
        name: "delegation_status",
        title: "Look up capability tiers, allowed delegation models, and the delegation token",
        description: "Look up the available models configured per capability tier ([tier:high], [tier:med], [tier:low], and any custom tiers), check whether delegation is currently enabled for this session, inspect which tiers or specific models are allowed for delegation, and obtain this session’s delegation token. Pass the returned `token` to `task_split` along with an allowed tier or model to delegate.",
        fields: &[],
    },
    ToolSpec {
        name: "subtask_brief",
        title: "Read a concise progress summary of all subtasks",
        description: "Return a one-line-per-subtask progress brief for this task’s subtasks (status, elapsed runtime, worker/model, branch/summary, or hold reason) along with summary counts and current brief-alarm settings.",
        fields: &[FieldSpec {
            key: "include_closed",
            field_type: FieldType::Boolean,
            required: false,
            nullable: false,
            description: "Include completed, failed, and cancelled subtasks in the list (default true).",
        }],
    },
    ToolSpec {
        name: "subtask_brief_alarm",
        title: "Configure periodic or early-completion subtask progress briefs",
        description: "Enable, update, or disable automatic subtask progress briefs for this task. When enabled, the daemon posts a brief every `interval_minutes` (default 30, clamped 5..1440) and, when `early_on_settle` is true (default), posts an early brief as soon as any subtask settles while others are still running so you can launch follow-up waves early.",
        fields: &[
            FieldSpec { key: "enabled", field_type: FieldType::Boolean, required: false, nullable: false, description: "Enable (true, default) or disable (false) the subtask brief alarm." },
            FieldSpec { key: "interval_minutes", field_type: FieldType::Int, required: false, nullable: false, description: "Periodic brief interval in minutes (default 30, clamped to 5..1440)." },
            FieldSpec { key: "early_on_settle", field_type: FieldType::Boolean, required: false, nullable: false, description: "Post an early brief when a subtask settles while others are still running (default true)." },
        ],
    },
    ToolSpec {
        name: "debate_round",
        title: "Arbitrate this round of the debate",
        description: "The debate organizer calls this ONCE per round, in one of two shapes. Either continue: pass `continue: true` and one brief per seat, each naming the SPECIFIC disagreement that seat must address — the seats are re-queued and you are stopped until they answer. Or converge: pass `converged: true` with the agreement, the dissent, your confidence and what is unresolved — this raises a card with five choices and BLOCKS until a person answers, and the reply tells you what to do next. ⛔ An empty dissent is refused: if there genuinely was no disagreement, say that in the dissent field and say what was never contested. You may converge early; you may not ask for more rounds than the operator authorised.",
        fields: &[
            FieldSpec { key: "continue", field_type: FieldType::Boolean, required: false, nullable: false, description: "Open another round. Requires one brief per seat, and rounds remaining." },
            FieldSpec { key: "briefs", field_type: FieldType::DebateBriefs, required: false, nullable: false, description: "One per seat, in any order. Required with `continue`." },
            FieldSpec { key: "converged", field_type: FieldType::Boolean, required: false, nullable: false, description: "Report the agreement and ask the operator what happens next." },
            FieldSpec { key: "agreement", field_type: FieldType::String, required: false, nullable: false, description: "What to do, concretely enough to execute." },
            FieldSpec { key: "dissent", field_type: FieldType::String, required: false, nullable: false, description: "Who disagreed, with what, on what grounds. ⛔ Never empty — see the description." },
            FieldSpec { key: "confidence", field_type: FieldType::String, required: false, nullable: false, description: "Your own confidence in this agreement, with the reason." },
            FieldSpec { key: "unresolved", field_type: FieldType::String, required: false, nullable: false, description: "What the debate did not settle, and what would settle it." },
        ],
    },
    ToolSpec {
        name: "task_depend",
        title: "Make one piece of this plan wait for another",
        description: "Add a dependency between two pieces of THIS task’s split, by their t-numbers. The blocked piece will not be dispatched until the one it needs has completed. Prefer passing depends_on to task_split; use this only for an ordering you discovered afterwards.",
        fields: &[
            FieldSpec { key: "task", field_type: FieldType::Int, required: true, nullable: false, description: "The t-number of the piece that must WAIT" },
            FieldSpec { key: "depends_on", field_type: FieldType::Int, required: true, nullable: false, description: "The t-number of the piece it waits FOR" },
        ],
    },
    ToolSpec {
        name: "handoff",
        title: "Leave a note for whoever continues this task",
        description: "Record what you were doing, what is done and what the next step is. Prepended to the next session's prompt, so a successor does not pay to rediscover the state of the branch.",
        fields: &[FieldSpec {
            key: "note",
            field_type: FieldType::String,
            required: true,
            nullable: false,
            description: "",
        }],
    },
    ToolSpec {
        name: "recurring_list",
        title: "List recurring task schedules",
        description: "List recurring tasks in this project, a named project, or \"all\" accessible projects.",
        fields: &[
            FieldSpec { key: "project", field_type: FieldType::String, required: false, nullable: false, description: "Project name, UUID, root path, or \"all\"" },
            FieldSpec { key: "include_disabled", field_type: FieldType::Boolean, required: false, nullable: false, description: "Include paused schedules (default true)" },
        ],
    },
    ToolSpec {
        name: "recurring_create",
        title: "Schedule a recurring task",
        description: "Create a recurring task (daily, weekly, monthly, interval, or 5-field cron). E.g. --schedule \"daily 09:00\", \"weekdays 09:00\", \"weekly mon,fri 10:00\", \"every 2h\", or \"0 9 * * 1-5\".",
        fields: &[
            FieldSpec { key: "title", field_type: FieldType::String, required: true, nullable: false, description: "Title for each spawned task" },
            FieldSpec { key: "schedule", field_type: FieldType::StringOrJson, required: true, nullable: false, description: "Schedule string or JSON object" },
            FieldSpec { key: "prompt", field_type: FieldType::String, required: false, nullable: false, description: "Prompt for each spawned task (defaults to title)" },
            FieldSpec { key: "timezone", field_type: FieldType::String, required: false, nullable: false, description: "\"local\" (default), \"UTC\", or offset like \"-08:00\"" },
            FieldSpec { key: "project", field_type: FieldType::String, required: false, nullable: false, description: "Target project name, UUID, or root path" },
            FieldSpec { key: "priority", field_type: FieldType::Enum(&["P0", "P1", "P2", "P3"]), required: false, nullable: false, description: "Task priority" },
            FieldSpec { key: "finish_policy", field_type: FieldType::Enum(FINISH_POLICY_CHOICES), required: false, nullable: false, description: "Finish policy" },
            FieldSpec { key: "workspace_mode", field_type: FieldType::Enum(&["inherit", "worktree", "trunk"]), required: false, nullable: false, description: "Workspace mode" },
            FieldSpec { key: "overlap_policy", field_type: FieldType::Enum(&["allow", "skip_if_active"]), required: false, nullable: false, description: "Overlap handling (default allow)" },
            FieldSpec { key: "missed_policy", field_type: FieldType::Enum(&["run_once", "skip"]), required: false, nullable: false, description: "Missed run handling (default run_once)" },
            FieldSpec { key: "max_runs", field_type: FieldType::Int, required: false, nullable: false, description: "Optional max runs before auto-pausing" },
            FieldSpec { key: "enabled", field_type: FieldType::Boolean, required: false, nullable: false, description: "Start active (default true)" },
        ],
    },
    ToolSpec {
        name: "recurring_update",
        title: "Update, pause, or resume a recurring task",
        description: "Modify a recurring task by r<seq> or UUID. Pass --enabled false to pause or --enabled true to resume.",
        fields: &[
            FieldSpec { key: "id", field_type: FieldType::String, required: true, nullable: false, description: "Recurring task ref (r1, 1, or UUID)" },
            FieldSpec { key: "title", field_type: FieldType::String, required: false, nullable: false, description: "New title" },
            FieldSpec { key: "prompt", field_type: FieldType::String, required: false, nullable: false, description: "New prompt" },
            FieldSpec { key: "schedule", field_type: FieldType::StringOrJson, required: false, nullable: false, description: "New schedule string or JSON object" },
            FieldSpec { key: "timezone", field_type: FieldType::String, required: false, nullable: false, description: "New timezone" },
            FieldSpec { key: "priority", field_type: FieldType::Enum(&["P0", "P1", "P2", "P3"]), required: false, nullable: false, description: "New priority" },
            FieldSpec { key: "finish_policy", field_type: FieldType::Enum(FINISH_POLICY_CHOICES), required: false, nullable: false, description: "New finish policy" },
            FieldSpec { key: "workspace_mode", field_type: FieldType::Enum(&["inherit", "worktree", "trunk"]), required: false, nullable: false, description: "New workspace mode" },
            FieldSpec { key: "overlap_policy", field_type: FieldType::Enum(&["allow", "skip_if_active"]), required: false, nullable: false, description: "New overlap policy" },
            FieldSpec { key: "missed_policy", field_type: FieldType::Enum(&["run_once", "skip"]), required: false, nullable: false, description: "New missed policy" },
            FieldSpec { key: "max_runs", field_type: FieldType::Int, required: false, nullable: true, description: "New max runs (or null)" },
            FieldSpec { key: "enabled", field_type: FieldType::Boolean, required: false, nullable: false, description: "Pause (false) or resume (true)" },
        ],
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{parse_args, tool_named, validate_args, ParseResult};
    use std::sync::Mutex;

    struct FakeClient {
        calls: Mutex<Vec<(String, Value)>>,
        reply: Value,
    }

    impl FakeClient {
        fn new(reply: Value) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                reply,
            }
        }
    }

    impl RpcClient for FakeClient {
        fn call(&self, method: &str, params: Value) -> Result<Value, RpcTransportError> {
            self.calls.lock().unwrap().push((method.to_string(), params));
            Ok(self.reply.clone())
        }
    }

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|i| (*i).to_string()).collect()
    }

    #[test]
    fn project_settings_update_cli_and_json_handle_check_alias_groups_epoch_and_reason_fallback() {
        let tool = tool_named(WORKER_TOOLS, "project_settings_update").unwrap();

        // Repeatable --check flags map to `checks` and validate cleanly.
        let parsed = parse_args(tool, &s(&["--check", "cargo clippy", "--check", "cargo test"]));
        let args = match parsed {
            ParseResult::Ok { args, .. } => args,
            ParseResult::Err(e) => panic!("unexpected parse error: {e}"),
        };
        assert_eq!(validate_args(tool, &args), None);

        let client = FakeClient::new(json!({ "ok": true, "reply": "saved" }));
        let res = execute_tool(tool.name, &args, &client).unwrap();
        assert!(!res.is_error);
        assert_eq!(res.text, "saved");
        {
            let calls = client.calls.lock().unwrap();
            assert_eq!(calls[0].0, "agent.projectUpdateSettings");
            assert_eq!(calls[0].1["checks"], json!(["cargo clippy", "cargo test"]));
        }

        // JSON `--checks []` clears landing verify checks.
        let empty = match parse_args(tool, &s(&["--checks", "[]"])) {
            ParseResult::Ok { args, .. } => args,
            ParseResult::Err(e) => panic!("unexpected parse error: {e}"),
        };
        assert_eq!(validate_args(tool, &empty), None);
        assert_eq!(empty["checks"], json!([]));

        // `--json` with singular `check`, `check_groups`, and `epoch`.
        let via_json = match parse_args(
            tool,
            &s(&[
                "--json",
                r#"{"check":["cargo test"],"check_groups":[["cargo clippy"],["cargo test"]],"epoch":{"mode":"epoch"}}"#,
            ]),
        ) {
            ParseResult::Ok { args, .. } => args,
            ParseResult::Err(e) => panic!("unexpected parse error: {e}"),
        };
        assert_eq!(validate_args(tool, &via_json), None);

        let fail_client = FakeClient::new(json!({ "ok": false, "reason": "bad target" }));
        let fail_res = execute_tool(tool.name, &via_json, &fail_client).unwrap();
        assert!(fail_res.is_error);
        assert_eq!(fail_res.text, "bad target");
        {
            let calls = fail_client.calls.lock().unwrap();
            assert_eq!(calls[0].1["checks"], json!(["cargo test"]));
            assert_eq!(calls[0].1["checkGroups"], json!([["cargo clippy"], ["cargo test"]]));
            assert_eq!(calls[0].1["policy"]["epoch"], json!({ "mode": "epoch" }));
        }

        // Passing both `checks` and `check` is refused before RPC.
        let both_args: Map<String, Value> = serde_json::from_value(json!({
            "checks": ["a"],
            "check": ["b"]
        }))
        .unwrap();
        let both_client = FakeClient::new(json!({ "ok": true }));
        let both_res = execute_tool(tool.name, &both_args, &both_client).unwrap();
        assert!(both_res.is_error);
        assert!(both_client.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn recurring_create_accepts_shorthand_and_json_schedule() {
        let tool = tool_named(WORKER_TOOLS, "recurring_create").unwrap();
        let parsed = parse_args(
            tool,
            &s(&["--title", "Daily check", "--schedule", "daily 09:00"]),
        );
        let args = match parsed {
            ParseResult::Ok { args, .. } => args,
            ParseResult::Err(e) => panic!("unexpected parse error: {e}"),
        };
        assert_eq!(validate_args(tool, &args), None);
        let client = FakeClient::new(json!({ "ok": true, "reply": "Created r1" }));
        let res = execute_tool(tool.name, &args, &client).unwrap();
        assert!(!res.is_error);
        assert_eq!(res.text, "Created r1");
        assert_eq!(
            client.calls.lock().unwrap()[0],
            (
                "agent.recurringCreate".to_string(),
                json!({ "sessionId": "", "title": "Daily check", "schedule": "daily 09:00" })
            )
        );

        let parsed_json = parse_args(
            tool,
            &s(&[
                "--title",
                "Weekly",
                "--schedule",
                r#"{"kind":"weekly","days":[1,3,5],"time":"10:00"}"#,
                "--overlap-policy",
                "skip_if_active",
            ]),
        );
        let args_json = match parsed_json {
            ParseResult::Ok { args, .. } => args,
            ParseResult::Err(e) => panic!("unexpected parse error: {e}"),
        };
        assert_eq!(validate_args(tool, &args_json), None);
        let client2 = FakeClient::new(json!({ "ok": true, "reply": "Created r2" }));
        let res2 = execute_tool(tool.name, &args_json, &client2).unwrap();
        assert!(!res2.is_error);
        assert_eq!(
            client2.calls.lock().unwrap()[0].1["schedule"],
            json!({ "kind": "weekly", "days": [1, 3, 5], "time": "10:00" })
        );
        assert_eq!(
            client2.calls.lock().unwrap()[0].1["overlapPolicy"],
            json!("skip_if_active")
        );
    }

    #[test]
    fn task_create_forwards_kind_conversation_and_rejects_invalid_kind() {
        let tool = tool_named(WORKER_TOOLS, "task_create").unwrap();
        let parsed = parse_args(tool, &s(&["Plan storage", "--kind", "conversation"]));
        let args = match parsed {
            ParseResult::Ok { args, .. } => args,
            ParseResult::Err(e) => panic!("unexpected parse error: {e}"),
        };
        assert_eq!(validate_args(tool, &args), None);
        let client = FakeClient::new(json!({ "ok": true, "seq": 1874, "kind": "conversation", "status": "ready" }));
        let res = execute_tool(tool.name, &args, &client).unwrap();
        assert!(!res.is_error);
        assert_eq!(
            client.calls.lock().unwrap()[0],
            (
                "agent.createTask".to_string(),
                json!({ "sessionId": "", "title": "Plan storage", "kind": "conversation" })
            )
        );

        let bad = parse_args(tool, &s(&["Bad task", "--kind", "plan"]));
        let bad_args = match bad {
            ParseResult::Ok { args, .. } => args,
            ParseResult::Err(e) => panic!("unexpected parse error: {e}"),
        };
        assert!(validate_args(tool, &bad_args).is_some());
    }
}
