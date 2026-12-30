//! Complete MCP tool catalog, JSON schemas, tier filtering, and dispatch.
//!
//! Matches `src/mcp/index.ts` and `src/mcp/workertools.ts` at baseline `v0.3.18`.
//! `task_delete` is deliberately absent from both tiers.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::config::Tier;
use crate::payload::{
    conversation_landing_result_text, describe_target, normalise_ask, parse_option_list,
    questions_from, truncate_chars, NativeQuestion, QuestionKind, QuestionOption, ToolResult,
};
use crate::rpc::RpcClient;
use crate::schedule::{format_iso_utc_ms, now_epoch_ms, parse_schedule_value};

const FINISH_POLICY_CHOICES: &[&str] = &[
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

const PRIORITY_CHOICES: &[&str] = &["P0", "P1", "P2", "P3"];
const TASK_KIND_CHOICES: &[&str] = &["work", "conversation"];
const INIT_VCS_CHOICES: &[&str] = &["none", "git", "jj"];
const SCAFFOLDING_GIT_CHOICES: &[&str] = &["commit", "ignore", "local"];
const WORKSPACE_LOCATION_CHOICES: &[&str] = &["managed", "custom"];
const WORKSPACE_MODE_CHOICES: &[&str] = &["worktree", "trunk"];
const SESSION_SHARE_CHOICES: &[&str] = &["on", "off", "inherit"];
const COMPLETION_CHOICES: &[&str] = &["autonomous", "checkpointed", "inherit"];
const ORIENTATION_CHOICES: &[&str] = &["auto", "off"];
const ASSIGNEE_HINT_CHOICES: &[&str] = &["human", "any"];
const LAND_POLICY_CHOICES: &[&str] = &["commit-and-merge", "commit-and-push", "pull-request"];
const MODEL_CLASS_CHOICES: &[&str] = &["low", "med", "high"];
const RESTING_STATE_CHOICES: &[&str] = &["paused_user", "cancelled"];
const APPROVAL_DECISION_CHOICES: &[&str] = &["allow", "allow_always", "deny"];

/// Tool definition returned in `tools/list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDef {
    pub name: String,
    pub title: String,
    pub description: String,
    pub input_schema: Value,
}

/// Callback interface used by held RPC calls to keep the client's idle timer alive.
pub trait HoldController: Send + Sync {
    /// Invoke `f` while emitting periodic progress heartbeats (when a progressToken was sent).
    fn run_held(&self, f: Box<dyn FnOnce() -> Result<Value, String> + Send>) -> Result<Value, String>;
}

/// No-op hold controller for unit tests.
pub struct NoopHold;

impl HoldController for NoopHold {
    fn run_held(&self, f: Box<dyn FnOnce() -> Result<Value, String> + Send>) -> Result<Value, String> {
        f()
    }
}

/// Execution context for a single `tools/call` invocation.
pub struct ToolContext<'a> {
    pub tier: Tier,
    pub session_id: &'a str,
    pub request_id: Option<&'a Value>,
    pub rpc: Arc<dyn RpcClient>,
    pub hold: &'a dyn HoldController,
}

impl<'a> ToolContext<'a> {
    fn rpc_call(&self, method: &str, params: Value) -> Result<Value, String> {
        self.rpc.call(method, Some(params))
    }

    fn rpc_call_empty(&self, method: &str) -> Result<Value, String> {
        self.rpc.call(method, None)
    }

    fn held_call(&self, method: &str, params: Value) -> Result<Value, String> {
        let rpc = Arc::clone(&self.rpc);
        let method = method.to_string();
        self.hold.run_held(Box::new(move || rpc.call(&method, Some(params))))
    }
}

/// Return the exact tool list visible to `tier`.
pub fn list_tools(tier: Tier) -> Vec<ToolDef> {
    let mut tools = vec![approve_tool_def()];
    match tier {
        Tier::Worker => tools.extend(worker_tool_defs()),
        Tier::Controller => tools.extend(controller_tool_defs()),
    }
    debug_assert!(!tools.iter().any(|t| t.name == "task_delete"));
    tools
}

/// Dispatch a `tools/call` strictly within `ctx.tier`.
///
/// Never allows `task_delete` or any tool outside the caller's tier, regardless of arguments.
pub fn call_tool(ctx: &ToolContext<'_>, name: &str, raw_args: Option<&Value>) -> ToolResult {
    // Hard invariant: task_delete never exists in either tier.
    if name == "task_delete" {
        return ToolResult::failed(format!("Tool {name} not found"));
    }

    let empty = Map::new();
    let args = match raw_args {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(map)) => map,
        Some(_) => {
            return ToolResult::failed(format!(
                "Input validation error: Invalid arguments for tool {name}: expected object"
            ))
        }
    };

    if name == "approve" {
        return handle_approve(ctx, name, args);
    }

    match ctx.tier {
        Tier::Worker => dispatch_worker(ctx, name, args),
        Tier::Controller => dispatch_controller(ctx, name, args),
    }
}

// ============================================================================ validation helpers

fn invalid_args(tool: &str, msg: impl Into<String>) -> ToolResult {
    ToolResult::failed(format!(
        "Input validation error: Invalid arguments for tool {tool}: {}",
        msg.into()
    ))
}

fn req_str<'a>(tool: &str, args: &'a Map<String, Value>, key: &str) -> Result<&'a str, ToolResult> {
    match args.get(key).and_then(Value::as_str) {
        Some(s) => Ok(s),
        None => Err(invalid_args(tool, format!("expected string for `{key}`"))),
    }
}

fn opt_str<'a>(
    tool: &str,
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, ToolResult> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(invalid_args(tool, format!("expected string for `{key}`"))),
    }
}

fn opt_nullable_str<'a>(
    tool: &str,
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<Option<&'a str>>, ToolResult> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) => Ok(Some(Some(s.as_str()))),
        Some(_) => Err(invalid_args(
            tool,
            format!("expected string or null for `{key}`"),
        )),
    }
}

fn opt_bool(tool: &str, args: &Map<String, Value>, key: &str) -> Result<Option<bool>, ToolResult> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(invalid_args(tool, format!("expected boolean for `{key}`"))),
    }
}

fn opt_num(tool: &str, args: &Map<String, Value>, key: &str) -> Result<Option<f64>, ToolResult> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .map(Some)
            .ok_or_else(|| invalid_args(tool, format!("expected finite number for `{key}`"))),
        Some(_) => Err(invalid_args(tool, format!("expected number for `{key}`"))),
    }
}

fn req_i64(tool: &str, args: &Map<String, Value>, key: &str) -> Result<i64, ToolResult> {
    match args.get(key).and_then(Value::as_i64) {
        Some(n) => Ok(n),
        None => Err(invalid_args(tool, format!("expected integer for `{key}`"))),
    }
}

fn opt_i64(tool: &str, args: &Map<String, Value>, key: &str) -> Result<Option<i64>, ToolResult> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| invalid_args(tool, format!("expected integer for `{key}`"))),
        Some(_) => Err(invalid_args(tool, format!("expected integer for `{key}`"))),
    }
}

fn opt_enum<'a>(
    tool: &str,
    args: &'a Map<String, Value>,
    key: &str,
    allowed: &[&str],
) -> Result<Option<&'a str>, ToolResult> {
    let Some(s) = opt_str(tool, args, key)? else {
        return Ok(None);
    };
    if allowed.contains(&s) {
        Ok(Some(s))
    } else {
        Err(invalid_args(
            tool,
            format!("invalid value `{s}` for `{key}` (expected one of {allowed:?})"),
        ))
    }
}

fn req_enum<'a>(
    tool: &str,
    args: &'a Map<String, Value>,
    key: &str,
    allowed: &[&str],
) -> Result<&'a str, ToolResult> {
    let s = req_str(tool, args, key)?;
    if allowed.contains(&s) {
        Ok(s)
    } else {
        Err(invalid_args(
            tool,
            format!("invalid value `{s}` for `{key}` (expected one of {allowed:?})"),
        ))
    }
}

fn opt_str_vec(
    tool: &str,
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, ToolResult> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                match item.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => {
                        return Err(invalid_args(
                            tool,
                            format!("expected string array for `{key}`"),
                        ))
                    }
                }
            }
            Ok(Some(out))
        }
        Some(_) => Err(invalid_args(
            tool,
            format!("expected string array for `{key}`"),
        )),
    }
}

fn opt_nullable_str_vec(
    tool: &str,
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<Option<Vec<String>>>, ToolResult> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                match item.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => {
                        return Err(invalid_args(
                            tool,
                            format!("expected string array or null for `{key}`"),
                        ))
                    }
                }
            }
            Ok(Some(Some(out)))
        }
        Some(_) => Err(invalid_args(
            tool,
            format!("expected string array or null for `{key}`"),
        )),
    }
}

fn opt_i64_vec(
    tool: &str,
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<i64>>, ToolResult> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                match item.as_i64() {
                    Some(n) => out.push(n),
                    None => {
                        return Err(invalid_args(
                            tool,
                            format!("expected integer array for `{key}`"),
                        ))
                    }
                }
            }
            Ok(Some(out))
        }
        Some(_) => Err(invalid_args(
            tool,
            format!("expected integer array for `{key}`"),
        )),
    }
}

fn insert_if_non_empty(map: &mut Map<String, Value>, key: &str, val: Option<&str>) {
    if let Some(s) = val {
        if !s.is_empty() {
            map.insert(key.to_string(), Value::String(s.to_string()));
        }
    }
}

fn insert_if_some_str(map: &mut Map<String, Value>, key: &str, val: Option<&str>) {
    if let Some(s) = val {
        map.insert(key.to_string(), Value::String(s.to_string()));
    }
}

fn insert_nullable_str(map: &mut Map<String, Value>, key: &str, val: Option<Option<&str>>) {
    match val {
        None => {}
        Some(None) => {
            map.insert(key.to_string(), Value::Null);
        }
        Some(Some(s)) => {
            map.insert(key.to_string(), Value::String(s.to_string()));
        }
    }
}

fn build_policy_patch(tool: &str, args: &Map<String, Value>) -> Result<Map<String, Value>, ToolResult> {
    let mut policy = Map::new();
    if let Some(v) = opt_enum(tool, args, "finish", FINISH_POLICY_CHOICES)? {
        policy.insert("finish".into(), json!(v));
    }
    if let Some(v) = opt_str(tool, args, "landing_target")? {
        policy.insert("landingTarget".into(), json!(v));
    }
    insert_nullable_str(
        &mut policy,
        "pushRemote",
        opt_nullable_str(tool, args, "push_remote")?,
    );
    insert_nullable_str(
        &mut policy,
        "upstreamRemote",
        opt_nullable_str(tool, args, "upstream_remote")?,
    );
    match opt_nullable_str_vec(tool, args, "fork_only")? {
        None => {}
        Some(None) => {
            policy.insert("forkOnly".into(), Value::Null);
        }
        Some(Some(v)) => {
            policy.insert("forkOnly".into(), json!(v));
        }
    }
    insert_nullable_str(
        &mut policy,
        "finishInstruction",
        opt_nullable_str(tool, args, "finish_instruction")?,
    );
    if let Some(v) = opt_enum(tool, args, "session_share", SESSION_SHARE_CHOICES)? {
        policy.insert("sessionShare".into(), json!(v));
    }
    if let Some(v) = opt_enum(tool, args, "completion", COMPLETION_CHOICES)? {
        policy.insert("completion".into(), json!(v));
    }
    if let Some(v) = opt_enum(tool, args, "workspace_mode", WORKSPACE_MODE_CHOICES)? {
        policy.insert("workspaceMode".into(), json!(v));
    }
    if let Some(v) = opt_i64(tool, args, "pool_size")? {
        policy.insert("poolSize".into(), json!(v));
    }
    if let Some(v) = opt_str(tool, args, "workspace_root")? {
        policy.insert("workspaceRoot".into(), json!(v));
    }
    if let Some(v) = opt_enum(tool, args, "workspace_location", WORKSPACE_LOCATION_CHOICES)? {
        policy.insert("workspaceLocation".into(), json!(v));
    }
    match opt_nullable_str_vec(tool, args, "prune_on_release")? {
        None => {}
        Some(None) => {
            policy.insert("pruneOnRelease".into(), Value::Null);
        }
        Some(Some(v)) => {
            policy.insert("pruneOnRelease".into(), json!(v));
        }
    }
    if let Some(v) = opt_str_vec(tool, args, "prepare")? {
        policy.insert("prepare".into(), json!(v));
    }
    if let Some(v) = opt_bool(tool, args, "quota_auto_resume")? {
        policy.insert("quotaAutoResume".into(), json!(v));
    }
    if let Some(v) = opt_enum(tool, args, "prompt_orientation", ORIENTATION_CHOICES)? {
        policy.insert("promptOrientation".into(), json!(v));
    }
    insert_nullable_str(
        &mut policy,
        "promptSeed",
        opt_nullable_str(tool, args, "prompt_seed")?,
    );
    if let Some(v) = args.get("dependency_store") {
        policy.insert("dependencyStore".into(), v.clone());
    }
    if let Some(v) = args.get("cow") {
        policy.insert("cow".into(), v.clone());
    }
    if let Some(v) = args.get("loomfs") {
        policy.insert("loomfs".into(), v.clone());
    }
    if let Some(v) = args.get("epoch") {
        policy.insert("epoch".into(), v.clone());
    }
    if let Some(v) = args.get("check_groups") {
        match v {
            Value::Null => {
                policy.insert("checkGroups".into(), Value::Null);
            }
            Value::Array(outer) => {
                for stage in outer {
                    let Some(arr) = stage.as_array() else {
                        return Err(invalid_args(
                            tool,
                            "expected `check_groups` to be an array of string arrays or null".to_string(),
                        ));
                    };
                    if !arr.iter().all(Value::is_string) {
                        return Err(invalid_args(
                            tool,
                            "expected `check_groups` to be an array of string arrays or null".to_string(),
                        ));
                    }
                }
                policy.insert("checkGroups".into(), v.clone());
            }
            _ => {
                return Err(invalid_args(
                    tool,
                    "expected `check_groups` to be an array of string arrays or null".to_string(),
                ));
            }
        }
    }
    Ok(policy)
}

fn opt_checks_param(tool: &str, args: &Map<String, Value>) -> Result<Option<Vec<String>>, ToolResult> {
    let plural = opt_str_vec(tool, args, "checks")?;
    let singular = opt_str_vec(tool, args, "check")?;
    match (plural, singular) {
        (Some(_), Some(_)) => Err(invalid_args(
            tool,
            "pass either `checks` or `check`, not both".to_string(),
        )),
        (Some(v), None) | (None, Some(v)) => Ok(Some(v)),
        (None, None) => Ok(None),
    }
}

fn reply_from_rpc(val: &Value) -> ToolResult {
    let reply = val
        .get("reply")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| val.get("reason").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
    ToolResult::reply(reply, ok)
}

fn obj_schema(properties: Value, required: &[&str]) -> Value {
    let mut map = Map::new();
    map.insert("$schema".into(), json!("http://json-schema.org/draft-07/schema#"));
    map.insert("type".into(), json!("object"));
    map.insert("properties".into(), properties);
    if !required.is_empty() {
        map.insert("required".into(), json!(required));
    }
    map.insert("additionalProperties".into(), json!(false));
    Value::Object(map)
}

fn def(name: &str, title: &str, description: &str, input_schema: Value) -> ToolDef {
    ToolDef {
        name: name.to_string(),
        title: title.to_string(),
        description: description.to_string(),
        input_schema,
    }
}

// ============================================================================ shared: approve

fn approve_tool_def() -> ToolDef {
    def(
        "approve",
        "Ask Warmstart whether this action may run",
        "Called by the agent CLI in place of showing a permission prompt. The controller answers from the project's rules where it can, and asks the operator where it cannot.",
        obj_schema(
            json!({
                "tool_name": { "type": "string", "description": "The tool the agent wants to use" },
                "input": { "description": "The tool input the agent proposed" },
                "tool_use_id": { "type": "string" }
            }),
            &["tool_name"],
        ),
    )
}

fn handle_approve(ctx: &ToolContext<'_>, tool: &str, args: &Map<String, Value>) -> ToolResult {
    let tool_name = match req_str(tool, args, "tool_name") {
        Ok(s) => s,
        Err(e) => return e,
    };
    let input = args.get("input");
    let target = describe_target(input);

    let asked_list = questions_from(input);
    if matches!(
        tool_name,
        "AskUserQuestion" | "ask_question" | "AskQuestion" | "ask_human"
    ) && !asked_list.is_empty()
    {
        return answer_native_questions(ctx, asked_list);
    }

    let summary = if target.is_empty() {
        tool_name.to_string()
    } else {
        format!("{tool_name}: {target}")
    };
    let raw_obj = json!({
        "args": Value::Object(args.clone()),
        "extra": { "requestId": ctx.request_id }
    });
    let raw_str = truncate_chars(&raw_obj.to_string(), 4000).to_string();

    let (decision, message) = match ctx.held_call(
        "approval.request",
        json!({
            "sessionId": ctx.session_id,
            "origin": "permission_prompt",
            "tool": tool_name,
            "target": target,
            "summary": summary,
            "raw": raw_str
        }),
    ) {
        Ok(answer) => {
            let dec = if answer.get("decision").and_then(Value::as_str) == Some("deny") {
                "deny"
            } else {
                "allow"
            };
            let msg = answer
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (dec, msg)
        }
        Err(err) => ("deny", format!("Denied by default: {err}")),
    };

    let payload = if decision == "allow" {
        json!({
            "behavior": "allow",
            "updatedInput": input.cloned().unwrap_or_else(|| json!({}))
        })
    } else {
        json!({
            "behavior": "deny",
            "message": if message.is_empty() { "Denied by Warmstart policy." } else { &message }
        })
    };
    ToolResult::text(payload.to_string())
}

fn answer_native_questions(ctx: &ToolContext<'_>, asked_list: Vec<NativeQuestion>) -> ToolResult {
    let mut replies = Vec::with_capacity(asked_list.len());
    for asked in asked_list {
        let kind = if asked.options.is_empty() {
            "text"
        } else if asked.multi_select {
            "multi"
        } else {
            "choice"
        };
        let mut params = Map::new();
        params.insert("sessionId".into(), json!(ctx.session_id));
        params.insert("origin".into(), json!("native_tool"));
        params.insert("kind".into(), json!(kind));
        params.insert("question".into(), json!(asked.question));
        if let Some(header) = asked.header {
            params.insert("header".into(), json!(header));
        }
        if !asked.options.is_empty() {
            params.insert("options".into(), json!(asked.options));
        }
        match ctx.held_call("question.ask", Value::Object(params)) {
            Ok(res) => {
                let reply = res
                    .get("reply")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                replies.push(reply);
            }
            Err(err) => {
                replies.push(format!(
                    "The question could not be put to the operator ({err}). Do not guess: stop and say what you were about to do."
                ));
                break;
            }
        }
    }
    let message = replies.join("\n");
    ToolResult::text(json!({ "behavior": "deny", "message": message }).to_string())
}

// ============================================================================ worker tier

fn worker_tool_defs() -> Vec<ToolDef> {
    vec![
        def(
            "task_read",
            "Read a task and its recorded history",
            "Read the task you are currently working on, including its whole thread and every prior run. Use this when an earlier reference or result matters. Pass `task` (a t-number like `t12`, or an id) to read another accessible task within this project or across projects (subject to mandate.projectIds) \u{2014} deleted or inaccessible tasks are refused.",
            obj_schema(
                json!({
                    "task": {
                        "type": "string",
                        "description": "Another accessible task to read (within this project or across projects), as a t-number (t12) or an id. Omit to read this task."
                    }
                }),
                &[],
            ),
        ),
        def(
            "task_list",
            "List tasks in this project or across projects",
            "List non-deleted Warmstart tasks (read-only). Omit `project` for this task\u{2019}s project, pass a project name/id/root for another accessible project, or pass \"all\" for every accessible project (respects `mandate.projectIds`). Filter with optional `status` and `limit` (1\u{2013}200, default 50).",
            obj_schema(
                json!({
                    "project": { "type": "string", "description": "Target project name, UUID, root path, or \"all\". Omit for this task\u{2019}s project." },
                    "status": { "type": "string", "description": "Optional status filter (e.g. awaiting_human, paused_user, or comma-separated list)." },
                    "limit": { "type": "integer", "description": "Maximum number of tasks to return (1\u{2013}200, default 50)." }
                }),
                &[],
            ),
        ),
        def(
            "task_resume",
            "Resume, retry, land, pause, or cancel another task",
            "Act on another accessible task within this project or across projects (respects `mandate.projectIds`; refuses self-targeting). `action`: `resume` (default), `resolve_retry`, `land`, `pause`, or `cancel` (never deletes). Optional `worker`/`model`/`effort`/`tags` reassign before acting.",
            obj_schema(
                json!({
                    "task": { "type": "string", "description": "Target task reference (e.g. t1685, 1685, or UUID)." },
                    "action": { "type": "string", "enum": ["resume", "resolve_retry", "land", "pause", "cancel"], "description": "Action to perform (default: resume)." },
                    "message": { "type": "string", "description": "Optional follow-up instruction or reason (required when resuming a completed task)." },
                    "worker": { "type": ["string", "null"], "description": "Optional worker label, UUID, or \"auto\"/null to reassign before acting." },
                    "model": { "type": ["string", "null"], "description": "Optional model id to pin before acting." },
                    "effort": { "type": ["string", "null"], "description": "Optional reasoning effort level." },
                    "tags": { "type": ["array", "null"], "items": { "type": "string" }, "description": "Optional model tags filter." }
                }),
                &["task"],
            ),
        ),
        def(
            "task_modify",
            "Modify another task\u{2019}s settings, routing, dependencies, or notes",
            "Modify safe fields on another accessible task within this project or across projects (respects `mandate.projectIds`). Supports title, priority, schedule (`not_before`; null/\"\"/\"none\"/\"clear\" clears), finish/workspace/completion/session/compaction/objective settings, handoff note, attributed `message`, worker/model/effort/tags routing, and adding/removing dependencies (`add_depends_on`, `remove_depends_on`). Never deletes tasks or edits mandate/budget/projectId.",
            obj_schema(
                json!({
                    "task": { "type": "string", "description": "Target task reference (e.g. t1685, 1685, or UUID)." },
                    "title": { "type": "string", "description": "New task title (non-empty)." },
                    "priority": { "type": "string", "enum": PRIORITY_CHOICES, "description": "New priority (P0..P3)." },
                    "not_before": { "anyOf": [{ "type": "string" }, { "type": "number" }, { "type": "null" }], "description": "Schedule time (ISO-8601, +2h/30m, epoch ms), or null/\"\"/\"none\"/\"clear\" to clear." },
                    "finish_policy": { "type": "string", "enum": FINISH_POLICY_CHOICES, "description": "Finish policy choice." },
                    "workspace_mode": { "type": "string", "enum": ["inherit", "worktree", "trunk"], "description": "Workspace mode choice." },
                    "completion_mode": { "type": "string", "enum": COMPLETION_CHOICES, "description": "Completion mode choice." },
                    "session_sharing": { "type": "string", "enum": SESSION_SHARE_CHOICES, "description": "Session sharing choice." },
                    "auto_compact": { "type": "string", "enum": ["inherit", "on", "off"], "description": "Auto-compact choice." },
                    "objective": { "anyOf": [{ "type": "string", "enum": ["economy", "balanced", "velocity", "quality", "inherit"] }, { "type": "null" }], "description": "Objective preset (economy, balanced, velocity, quality), or inherit/null." },
                    "handoff": { "type": ["string", "null"], "description": "Set or clear (null/\"\") handoff note." },
                    "message": { "type": "string", "description": "Append an attributed note to the task thread without changing status." },
                    "worker": { "type": ["string", "null"], "description": "Worker label, UUID, or \"auto\"/null." },
                    "model": { "type": ["string", "null"], "description": "Model id pin or null." },
                    "effort": { "type": ["string", "null"], "description": "Reasoning effort level or null." },
                    "tags": { "type": ["array", "null"], "items": { "type": "string" }, "description": "Model tags filter or null." },
                    "add_depends_on": { "type": "array", "items": { "type": "string" }, "description": "Prerequisite task references (e.g. t1684) to wait on." },
                    "remove_depends_on": { "type": "array", "items": { "type": "string" }, "description": "Prerequisite task references (e.g. t1684) to stop waiting on." }
                }),
                &["task"],
            ),
        ),
        def(
            "project_settings",
            "Read project settings",
            "Read how a project lands work (finish policy, target, remotes, checks, post-landing, workspace/completion modes, mandate). Omit `project` for this task\u{2019}s project; use `project_settings_update` to change settings.",
            obj_schema(
                json!({
                    "project": {
                        "type": "string",
                        "description": "Optional target project by name, UUID, or root path. Omit for this task\u{2019}s project."
                    }
                }),
                &[],
            ),
        ),
        def(
            "project_add",
            "Create or register a project",
            "Register a project directory in Warmstart (creating the folder and optionally initializing git/jj, checks, policy, and starter config). Restores archived/deleted projects at the same root. Pass `grant_directory: true` to attach the new root to this task as well.",
            obj_schema(
                json!({
                    "root": { "type": "string", "description": "Absolute path to the project directory" },
                    "name": { "type": "string", "description": "Display name (defaults to directory/config name)" },
                    "create_directory": { "type": "boolean", "description": "Create `root` if missing (default true)" },
                    "init_vcs": { "type": "string", "enum": INIT_VCS_CHOICES, "description": "Initialize repo if not already a git repo" },
                    "scaffolding_git": { "type": "string", "enum": SCAFFOLDING_GIT_CHOICES, "description": "How to handle starter config in git" },
                    "workspace_location": { "type": "string", "enum": WORKSPACE_LOCATION_CHOICES, "description": "Managed pool location or custom path" },
                    "workspace_root": { "type": "string", "description": "Custom workspace pool path (same drive)" },
                    "checks": { "type": "array", "items": { "type": "string" }, "description": "Check commands to run before landing" },
                    "post_landing": { "type": "array", "items": { "type": "string" }, "description": "Commands to run after landing" },
                    "finish": { "type": "string", "enum": FINISH_POLICY_CHOICES, "description": "Finish policy" },
                    "landing_target": { "type": "string", "description": "Target branch (default main)" },
                    "workspace_mode": { "type": "string", "enum": WORKSPACE_MODE_CHOICES, "description": "Default workspace mode" },
                    "pool_size": { "type": "integer", "description": "Workspace pool size (0\u{2013}32)" },
                    "loomfs": { "description": "Optional LoomFS pool backend config object (`workspaces.loomfs`) or null" },
                    "grant_directory": { "type": "boolean", "description": "Also attach the project root to this task" },
                    "restart": { "type": "boolean", "description": "With `grant_directory`: restart this run so sandboxes pick it up (default true)" }
                }),
                &["root"],
            ),
        ),
        def(
            "project_settings_update",
            "Update project settings",
            "Update a project\u{2019}s name, landing verify checks (saved to `.warmstart/project.json` under `check` / `checkGroups`), post-landing commands, or `.warmstart/project.json` policy directly. Omit `project` to target this task\u{2019}s project.",
            obj_schema(
                json!({
                    "project": { "type": "string", "description": "Target project by name, UUID, or root path. Omit for this task\u{2019}s project." },
                    "name": { "type": "string", "description": "Rename the project in Warmstart" },
                    "finish": { "type": "string", "enum": FINISH_POLICY_CHOICES, "description": "Finish policy" },
                    "landing_target": { "type": "string", "description": "Landing target branch" },
                    "push_remote": { "type": ["string", "null"], "description": "Push remote (empty/null/origin clears)" },
                    "upstream_remote": { "type": ["string", "null"], "description": "Upstream remote (never origin; empty/null clears)" },
                    "fork_only": { "type": ["array", "null"], "items": { "type": "string" }, "description": "Fork-only repo-relative paths" },
                    "finish_instruction": { "type": ["string", "null"], "description": "Custom finish instruction" },
                    "session_share": { "type": "string", "enum": SESSION_SHARE_CHOICES, "description": "Session sharing" },
                    "completion": { "type": "string", "enum": COMPLETION_CHOICES, "description": "Completion mode" },
                    "epoch": { "description": "Context rollout (Epochs) policy object (`session.epoch`) or null" },
                    "workspace_mode": { "type": "string", "enum": WORKSPACE_MODE_CHOICES, "description": "Default workspace mode" },
                    "pool_size": { "type": "integer", "description": "Workspace pool size (0\u{2013}32)" },
                    "workspace_root": { "type": "string", "description": "Workspace pool root (relative to project root)" },
                    "workspace_location": { "type": "string", "enum": WORKSPACE_LOCATION_CHOICES, "description": "Managed pool location or custom path" },
                    "prune_on_release": { "type": ["array", "null"], "items": { "type": "string" }, "description": "Ignored repo-relative dirs pruned on slot release" },
                    "prepare": { "type": "array", "items": { "type": "string" }, "description": "Prepare commands run on fresh workspaces" },
                    "quota_auto_resume": { "type": "boolean", "description": "Auto-resume after quota reset" },
                    "prompt_orientation": { "type": "string", "enum": ORIENTATION_CHOICES, "description": "Orientation docs guidance" },
                    "prompt_seed": { "type": ["string", "null"], "description": "Cold-start seed prompt" },
                    "checks": { "type": "array", "items": { "type": "string" }, "description": "Landing verify check commands written to `.warmstart/project.json` under `check`" },
                    "check": { "type": "array", "items": { "type": "string" }, "description": "Alias for `checks` (landing verify commands under `check`)" },
                    "check_groups": { "type": ["array", "null"], "items": { "type": "array", "items": { "type": "string" } }, "description": "Optional staged landing verify checks (`checkGroups`) or null to clear" },
                    "post_landing": { "type": "array", "items": { "type": "string" }, "description": "Commands to run after landing" },
                    "dependency_store": { "description": "Shared dependency store config object or null" },
                    "cow": { "description": "Copy-on-write clone config object or null" },
                    "loomfs": { "description": "Optional LoomFS pool backend config object (`workspaces.loomfs`) or null" }
                }),
                &[],
            ),
        ),
        def(
            "ask_human",
            "Ask the operator a question and wait for the answer",
            "Put a question to the operator and wait for a real answer. Use this instead of guessing whenever the answer changes what you build. Offer options when there is a fixed set of sensible ones \u{2014} the operator answers those in one click. Put each one in `options`, one per entry, rather than lettering them out inside `question`: only `options` becomes buttons, and a question that also lists them in its prose is answered twice over. Set `multi_select` to true (or `multiSelect`) if the operator can choose more than one option (checkboxes). Leave options empty for an open question. If nobody answers in time you are told so plainly; stop rather than guessing.",
            obj_schema(
                json!({
                    "question": {
                        "type": "string",
                        "description": "The question, in full. The operator sees exactly this text. State the decision and the context for it; leave the choices themselves to `options`."
                    },
                    "header": { "type": "string", "description": "A few words naming the decision, e.g. \"Auth approach\"" },
                    "options": {
                        "description": "Leave empty for an open question",
                        "anyOf": [
                            {
                                "type": "array",
                                "items": {
                                    "anyOf": [
                                        { "type": "string" },
                                        {
                                            "type": "object",
                                            "properties": {
                                                "label": { "type": "string", "description": "The choice, as the operator will see it on a button" },
                                                "detail": { "type": "string", "description": "What choosing this means, and what it costs" }
                                            },
                                            "required": ["label"],
                                            "additionalProperties": false
                                        }
                                    ]
                                }
                            },
                            { "type": "string" }
                        ]
                    },
                    "multi_select": { "type": "boolean", "description": "May the operator choose more than one option (checkboxes)? Set true for multiple selection." },
                    "multiSelect": { "type": "boolean", "description": "Alias for multi_select" },
                    "is_multi_select": { "type": "boolean", "description": "Alias for multi_select" },
                    "multiple": { "type": "boolean", "description": "Alias for multi_select" }
                }),
                &["question"],
            ),
        ),
        def(
            "checkpoint",
            "Report a finished phase and wait for the go-ahead",
            "Call this at a phase boundary when the task is being run in phases. Say what you have done and what you propose to do next, then wait. The operator can let you carry on, redirect you, or stop you. Do not use this to ask a question \u{2014} `ask_human` is for that.",
            obj_schema(
                json!({
                    "phase": { "type": "string", "description": "A few words naming the phase just finished" },
                    "done": { "type": "string", "description": "What you actually did in it" },
                    "next": { "type": "string", "description": "What you propose to do next, in one or two sentences" }
                }),
                &["phase", "done", "next"],
            ),
        ),
        def(
            "task_complete",
            "Report that the task is finished",
            "Call this when the work is done. The controller will run the project checks and land the branch according to project policy. Nothing else marks a task complete.",
            obj_schema(
                json!({
                    "summary": { "type": "string", "description": "One line: what was done" },
                    "pr_title": { "type": "string", "description": "When landing under pull-request: a concise, public-safe pull request title. Omit to let the controller summarize from commits." },
                    "prTitle": { "type": "string", "description": "Alias for pr_title." },
                    "pr_body": { "type": "string", "description": "When landing under pull-request: a public-safe pull request description. Omit to let the controller summarize from commits." },
                    "prBody": { "type": "string", "description": "Alias for pr_body." }
                }),
                &["summary"],
            ),
        ),
        def(
            "turn_complete",
            "End this turn",
            "Finish the current reply and leave the task open. The task rests at Idle or continues waiting for workers if a watch is armed. Use task_complete when the task itself is finished.",
            obj_schema(json!({ "summary": { "type": "string", "description": "Optional short turn summary." } }), &[]),
        ),
        def(
            "wait_workers",
            "Wait for subtasks",
            "End this turn waiting for direct subtasks. Progressive wakes on each settlement, batch wakes when all settle. Either mode can send periodic updates and alerts after 60 minutes without activity. Use task_read for individual details or subtask_brief for a snapshot.",
            obj_schema(json!({
                "watch_mode": { "type": "string", "enum": ["progressive", "batch"], "description": "Settlement mode (default batch on a new watch)." },
                "interval_minutes": { "type": "integer", "description": "Optional periodic update, 5–1440 minutes. Zero turns periodic updates off." }
            }), &[]),
        ),
        def(
            "await_human",
            "Hand the task back to a person and stop",
            "Call this when you have gone as far as you can and the rest genuinely needs a person: a step only they can take, a decision that is theirs to make, or work they have said they will close out themselves. It is NOT a way to finish early \u{2014} if the work is done, call `task_complete`; if you only need an answer to carry on, call `ask_human`, which waits and lets you continue. This one ends the run. Nothing is landed, committed or discarded, and the task rests where a person can see your reason and reply. For a routine end of turn, simply reply or use `turn_complete`.",
            obj_schema(
                json!({
                    "reason": { "type": "string", "description": "One line: what a person now has to decide or do. They see exactly this on the task." },
                    "state": { "type": "string", "description": "Where things stand \u{2014} what is done, what is not, and where the work is. Recorded as the handoff, so a successor does not pay to rediscover the state of the branch." }
                }),
                &["reason"],
            ),
        ),
        def(
            "directory_add",
            "Add and attach a directory to this task",
            "Add (and optionally create) a directory outside your workspace and attach it to this task. Follows the operator\u{2019}s directory access mode: in Trust mode it creates/attaches directly; in Confirm mode it prompts the operator with Yes / No (plus optional rejection reason) first. By default restarts this run so sandboxes pick it up writable \u{2014} put context in `state` before calling. Pass `restart: false` to attach without stopping.",
            obj_schema(
                json!({
                    "path": { "type": "string", "description": "Full absolute path to the directory" },
                    "create": { "type": "boolean", "description": "Create the directory if missing (default true)" },
                    "reason": { "type": "string", "description": "Short note recorded with the attachment" },
                    "state": { "type": "string", "description": "Where things stand, recorded for the resumed run when restarting" },
                    "restart": { "type": "boolean", "description": "Restart this run to widen sandbox roots (default true)" }
                }),
                &["path"],
            ),
        ),
        def(
            "request_directory",
            "Ask the operator to grant a directory outside your workspace",
            "Call this whenever the work needs to look up, read, or write a directory outside your workspace instead of asking the operator to attach it manually. Name the full absolute path and why you need it. In Trust mode Warmstart auto-approves immediately; in Confirm mode the operator gets a Yes / No card (with optional rejection reason). If refused, or the path is wrong, or already granted, you are told so and carry on in this same turn. When granted, this run ENDS and a new run resumes this conversation with the directory writable \u{2014} put everything you have worked out into `state`. Ask once: asking for a directory you already have is refused.",
            obj_schema(
                json!({
                    "path": { "type": "string", "description": "The full absolute path of the directory, e.g. C:\\Dev\\site or /Users/me/site" },
                    "reason": { "type": "string", "description": "Why the work needs it, in one line. The operator sees exactly this and is deciding whether to hand an agent write access to it." },
                    "state": { "type": "string", "description": "Where things stand \u{2014} what is already done, what is left, and what you were about to do with this directory. Recorded as the handoff, and read by the run that picks the grant up." }
                }),
                &["path", "reason"],
            ),
        ),
        def(
            "land_work",
            "Land this conversation's committed work",
            "In a conversation, after you have committed: call this when the person has asked you to land the work. It rebases your branch onto the landing target, runs the project checks, and merges or pushes according to the project policy. Commit first with `git` yourself \u{2014} this does not commit \u{2014} and never merge or push to the target by hand. It is NOT `task_complete` and it ends nothing: the conversation carries on, and the reply names the new branch to keep working on. It refuses on anything that is not a conversation, and on a landing that would not be safe, and tells you why.",
            obj_schema(
                json!({
                    "summary": { "type": "string", "description": "One line: what this landing contains. Recorded on the thread beside it." },
                    "finishPolicy": { "type": "string", "enum": LAND_POLICY_CHOICES, "description": "How far to take it, when the person named one. Omit to use the project's own policy." },
                    "pr_title": { "type": "string", "description": "When landing under pull-request: a concise, public-safe pull request title. Omit to let the controller summarize from commits." },
                    "prTitle": { "type": "string", "description": "Alias for pr_title." },
                    "pr_body": { "type": "string", "description": "When landing under pull-request: a public-safe pull request description. Omit to let the controller summarize from commits." },
                    "prBody": { "type": "string", "description": "Alias for pr_body." },
                    "set_aside": { "type": "array", "items": { "type": "integer" }, "description": "Delegated pieces (t-numbers, digits only) you reviewed and deliberately did not merge. Without this, a landing is refused while a completed piece\u{2019}s branch is not in yours." }
                }),
                &[],
            ),
        ),
        def(
            "project_list",
            "List registered projects",
            "List the active Warmstart projects (name, id, root directory, VCS, and which one this task belongs to). Read-only. Use the returned project name, id, or root with `task_create` (`project` / `--project`) when filing work for another repository.",
            obj_schema(json!({}), &[]),
        ),
        def(
            "task_create",
            "File a follow-up task",
            "File work that should not be part of this task. It inherits a narrowed version of this task's authority and a share of its budget, and goes through the admission gate. Pass `kind: \"conversation\"` for an interactive conversation task (cannot be combined with `aggregate`); omit for normal `work`. Pass `not_before` (ISO-8601 timestamp, relative delay like `+2h`/`30m`/`+2d`, or Unix epoch ms) to schedule the task to start no earlier than that time. Pass `project` (project name, UUID, or root directory path; see `project_list`) to file the task into another registered project \u{2014} omitted, it defaults to this task\u{2019}s project. Pass `aggregate` only within the same project when you will review and land the piece yourself: it branches off your branch and merges back into it, and nothing reaches the trunk until you land it. Telling the piece \"do not land to main\" in its prompt cannot do this \u{2014} landing is the daemon\u{2019}s job, not the agent\u{2019}s, so the finish policy would merge it onto the trunk anyway.",
            obj_schema(
                json!({
                    "title": { "type": "string" },
                    "prompt": { "type": "string" },
                    "project": { "type": "string", "description": "Target project by name, UUID, or root directory path (call `project_list` to inspect registered projects). Omit to file into this task\u{2019}s project." },
                    "kind": { "type": "string", "enum": TASK_KIND_CHOICES, "description": "Task kind (`work` default, or `conversation` for an interactive conversation thread; cannot be combined with `aggregate`)." },
                    "priority": { "type": "string", "enum": PRIORITY_CHOICES, "description": "Priority (`P0` highest through `P3`, default `P2`)." },
                    "not_before": {
                        "anyOf": [{ "type": "string" }, { "type": "number" }],
                        "description": "Schedule the task to start no earlier than this time (holds it in `scheduled` until due): ISO-8601 timestamp (e.g. \"2026-12-27T10:00:00-08:00\" or \"2026-12-27T18:00:00Z\"), relative delay (e.g. \"+2h\", \"30m\", \"+2d\"), or Unix epoch milliseconds. Omit to queue immediately."
                    },
                    "assignee_hint": { "type": "string", "enum": ASSIGNEE_HINT_CHOICES },
                    "aggregate": { "type": "boolean", "description": "File this as a piece you will aggregate: it lands into your own branch, not the project\u{2019}s target. Same project only; omit it for standalone work." }
                }),
                &["title"],
            ),
        ),
        def(
            "task_split",
            "Delegate work to other agents, or break a plan into subtasks",
            "File work for other agents in one call, as concrete pieces each with its own full instruction. A Plan & Split uses it to file its plan; any other task or conversation uses it to delegate, when delegation is on for it (you are refused with the reason when it is not). The operator approves the pieces before anything is filed \u{2014} unless they asked for this delegation with /delegate \u{2014} so make each piece legible on a card. Each piece must be completable by an agent that has NOT read this conversation, so its instruction has to carry its own context: what to change, where, and what done looks like. Pieces without dependency edges may run in parallel. If the plan calls for sequential execution or landing, encode that order with depends_on; otherwise add an edge only where it is genuinely needed, because it costs a subtask\u{2019}s wait. HOW MANY PIECES is decided by the task, not by you, and your own instructions say which: a Plan & Split files two or more and you are woken again when every piece has settled; a delegation files one or more, each committed on its own branch for you to review and merge when you are told they have settled. After this returns, do what its reply says \u{2014} the delegated work is no longer yours to do.",
            obj_schema(
                json!({
                    "pieces": {
                        "type": "array",
                        "description": "As many pieces as this task allows: two or more for a Plan & Split, one or more for a delegation. Anything else is refused with the reason.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "instruction": { "type": "string", "description": "The full prompt for this piece, self-contained. This is what the agent is sent." },
                                "summary": { "type": "string", "description": "A short label for the board, e.g. \"Add the migration\"" },
                                "tags": { "type": "array", "items": { "type": "string" }, "description": "Optional tags the model/effort pair running this piece must ALL carry, e.g. [\"Low\"] for mechanical work a cheaper model can do, [\"High\"] for hard reasoning, or an operator tag such as \"ZDR\". The scheduler picks the account; a tag nothing carries holds the piece." },
                                "class": { "type": "string", "enum": MODEL_CLASS_CHOICES, "description": "Older spelling of one tag: low, med or high. Prefer tags." },
                                "adapter": { "type": "string", "description": "Optional target adapter type or command alias (e.g. \"openai-compatible\", \"codex\", \"claude-code\", \"claude\", \"antigravity-cli\", \"antigravity\", \"agy\", \"muse-code\", \"muse\")." },
                                "worker": { "type": "string", "description": "Optional target worker label or UUID (e.g. \"CodexFirst\", \"ClaudeFirst\")." },
                                "model": { "type": "string", "description": "Optional target model name (e.g. \"gpt-5-codex\", \"claude-sonnet-5-5\")." },
                                "effort": { "type": "string", "description": "Optional reasoning effort level where supported (e.g. \"low\", \"medium\", \"high\")." },
                                "depends_on": { "type": "array", "items": { "type": "integer" }, "description": "Indices of EARLIER pieces this piece must wait for, starting at 0. Use these to encode every promised execution or landing order; omitted pieces may run in parallel." }
                            },
                            "required": ["instruction"],
                            "additionalProperties": false
                        }
                    },
                    "approval": { "type": "string", "description": "Instead of `pieces`: the approval card id an earlier task_split reply or the operator\u{2019}s approval gave you, once they have answered it. Files exactly the pieces they approved; do not send them again." },
                    "token": { "type": "string", "description": "Session delegation token obtained from `delegation_status`. When delegation is enabled and all pieces target allowed tiers or models, passing this token auto-approves the delegation." },
                    "watch_mode": { "type": "string", "enum": ["progressive", "batch"], "description": "Wake on each settlement or once all settle (default batch)." },
                    "interval_minutes": { "type": "integer", "description": "Optional periodic updates, 5–1440 minutes. Zero turns periodic updates off." }
                }),
                &[],
            ),
        ),
        def(
            "delegation_status",
            "Look up capability tiers, allowed delegation models, and the delegation token",
            "Look up the available models configured per capability tier ([tier:high], [tier:med], [tier:low], and any custom tiers), check whether delegation is currently enabled for this session, inspect which tiers or specific models are allowed for delegation, and obtain this session\u{2019}s delegation token. Pass the returned `token` to `task_split` along with an allowed tier or model to delegate.",
            obj_schema(json!({}), &[]),
        ),
        def(
            "subtask_brief",
            "Read a concise progress summary of all subtasks",
            "Return a one-line-per-subtask progress brief for this task\u{2019}s subtasks (status, elapsed runtime, worker/model, branch/summary, or hold reason) along with summary counts and current brief-alarm settings.",
            obj_schema(
                json!({
                    "include_closed": { "type": "boolean", "description": "Include completed, failed, and cancelled subtasks in the list (default true)." }
                }),
                &[],
            ),
        ),
        def(
            "subtask_brief_alarm",
            "Configure periodic or early-completion subtask progress briefs",
            "Enable, update, or disable automatic subtask progress briefs for this task. When enabled, the daemon posts a brief every `interval_minutes` (default 30, clamped 5..1440) and, when `early_on_settle` is true (default), posts an early brief as soon as any subtask settles while others are still running so you can launch follow-up waves early.",
            obj_schema(
                json!({
                    "enabled": { "type": "boolean", "description": "Enable (true, default) or disable (false) the subtask brief alarm." },
                    "interval_minutes": { "type": "number", "description": "Periodic brief interval in minutes (default 30, clamped to 5..1440)." },
                    "early_on_settle": { "type": "boolean", "description": "Post an early brief when a subtask settles while others are still running (default true)." }
                }),
                &[],
            ),
        ),
        def(
            "debate_round",
            "Arbitrate this round of the debate",
            "The debate organizer calls this ONCE per round, in one of two shapes. Either continue: pass `continue: true` and one brief per seat, each naming the SPECIFIC disagreement that seat must address \u{2014} the seats are re-queued and you are stopped until they answer. Or converge: pass `converged: true` with the agreement, the dissent, your confidence and what is unresolved \u{2014} this raises a card with five choices and BLOCKS until a person answers, and the reply tells you what to do next. \u{26d4} An empty dissent is refused: if there genuinely was no disagreement, say that in the dissent field and say what was never contested. You may converge early; you may not ask for more rounds than the operator authorised.",
            obj_schema(
                json!({
                    "continue": { "type": "boolean", "description": "Open another round. Requires one brief per seat, and rounds remaining." },
                    "briefs": {
                        "type": "array",
                        "description": "One per seat, in any order. Required with `continue`.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "seat": { "type": "integer", "description": "The seat number, starting at 1, as labelled in your prompt." },
                                "text": { "type": "string", "description": "What this seat must address next. Name the specific disagreement." }
                            },
                            "required": ["seat", "text"],
                            "additionalProperties": false
                        }
                    },
                    "converged": { "type": "boolean", "description": "Report the agreement and ask the operator what happens next." },
                    "agreement": { "type": "string", "description": "What to do, concretely enough to execute." },
                    "dissent": { "type": "string", "description": "Who disagreed, with what, on what grounds. \u{26d4} Never empty \u{2014} see the description." },
                    "confidence": { "type": "string", "description": "Your own confidence in this agreement, with the reason." },
                    "unresolved": { "type": "string", "description": "What the debate did not settle, and what would settle it." }
                }),
                &[],
            ),
        ),
        def(
            "task_depend",
            "Make one piece of this plan wait for another",
            "Add a dependency between two pieces of THIS task\u{2019}s split, by their t-numbers. The blocked piece will not be dispatched until the one it needs has completed. Prefer passing depends_on to task_split; use this only for an ordering you discovered afterwards.",
            obj_schema(
                json!({
                    "task": { "type": "integer", "description": "The t-number of the piece that must WAIT" },
                    "depends_on": { "type": "integer", "description": "The t-number of the piece it waits FOR" }
                }),
                &["task", "depends_on"],
            ),
        ),
        def(
            "handoff",
            "Leave a note for whoever continues this task",
            "Record what you were doing, what is done and what the next step is. Prepended to the next session's prompt, so a successor does not pay to rediscover the state of the branch.",
            obj_schema(
                json!({
                    "note": { "type": "string" }
                }),
                &["note"],
            ),
        ),
        def(
            "recurring_list",
            "List recurring task schedules",
            "List recurring tasks in this project, a named `project`, or `\"all\"` accessible projects (respecting `mandate.projectIds`). Shows id (`r<seq>`), status, cadence, next run time, and run count.",
            obj_schema(
                json!({
                    "project": { "type": "string", "description": "Optional project name, UUID, root path, or \"all\"." },
                    "include_disabled": { "type": "boolean", "description": "Include paused schedules (default true)." }
                }),
                &[],
            ),
        ),
        def(
            "recurring_create",
            "Schedule a recurring task",
            "Create a recurring task schedule (daily, weekly, monthly, interval, or 5-field cron) that automatically spawns a new task on each due occurrence without spending tokens in between. Accepts a shorthand string like \"daily 09:00\", \"weekdays 09:00\", \"weekly mon,wed,fri 10:00\", \"monthly 1 08:30\", \"every 2h\", or \"0 9 * * 1-5\", or a structured object `{ kind: \"daily\"|\"weekly\"|\"monthly\"|\"interval\"|\"cron\", ... }`.",
            obj_schema(
                json!({
                    "title": { "type": "string", "description": "Title for each spawned task." },
                    "prompt": { "type": "string", "description": "Full prompt sent to each spawned task (defaults to title)." },
                    "schedule": { "description": "Schedule string (e.g. \"daily 09:00\", \"weekdays 09:00\", \"weekly mon,fri 10:00\", \"monthly 1 08:00\", \"every 2h\", \"0 9 * * 1-5\") or structured object." },
                    "timezone": { "type": "string", "description": "\"local\" (default), \"UTC\", or fixed offset like \"-08:00\" / \"+09:00\"." },
                    "project": { "type": "string", "description": "Optional target project (name, UUID, or root path; defaults to this task's project)." },
                    "priority": { "type": "string", "enum": PRIORITY_CHOICES },
                    "finish_policy": { "type": "string", "enum": FINISH_POLICY_CHOICES },
                    "workspace_mode": { "type": "string", "enum": WORKSPACE_MODE_CHOICES },
                    "overlap_policy": { "type": "string", "enum": ["allow", "skip_if_active"], "description": "Skip spawning if the previous spawned task is still active (default \"allow\")." },
                    "missed_policy": { "type": "string", "enum": ["run_once", "skip"], "description": "How to handle overdue occurrences after downtime (default \"run_once\")." },
                    "max_runs": { "type": "integer", "description": "Optional maximum number of occurrences before auto-pausing." },
                    "enabled": { "type": "boolean", "description": "Start active (true, default) or paused (false)." }
                }),
                &["title", "schedule"],
            ),
        ),
        def(
            "recurring_update",
            "Update, pause, or resume a recurring task",
            "Modify an existing recurring task (by `r<seq>` or UUID) within accessible projects. Pass `enabled: false` to pause or `enabled: true` to resume. Deleting recurring tasks is human-only.",
            obj_schema(
                json!({
                    "id": { "type": "string", "description": "Recurring task ref (`r1`, `1`, or UUID)." },
                    "title": { "type": "string" },
                    "prompt": { "type": "string" },
                    "schedule": { "description": "New schedule string or structured object." },
                    "timezone": { "type": "string" },
                    "priority": { "type": "string", "enum": PRIORITY_CHOICES },
                    "finish_policy": { "type": "string", "enum": FINISH_POLICY_CHOICES },
                    "workspace_mode": { "type": "string", "enum": WORKSPACE_MODE_CHOICES },
                    "overlap_policy": { "type": "string", "enum": ["allow", "skip_if_active"] },
                    "missed_policy": { "type": "string", "enum": ["run_once", "skip"] },
                    "max_runs": { "type": ["integer", "null"] },
                    "enabled": { "type": "boolean" }
                }),
                &["id"],
            ),
        ),
    ]
}

fn dispatch_worker(ctx: &ToolContext<'_>, name: &str, args: &Map<String, Value>) -> ToolResult {
    match name {
        "task_read" => {
            let task = match opt_str(name, args, "task") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            insert_if_non_empty(&mut params, "task", task);
            match ctx.rpc_call("agent.taskRead", Value::Object(params)) {
                Ok(res) if res.is_null() || res == Value::Bool(false) => {
                    ToolResult::failed("No active task is associated with this session.")
                }
                Ok(res) => ToolResult::from_value(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "task_list" => {
            let project = match opt_str(name, args, "project") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let status = match opt_str(name, args, "status") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let limit = match opt_i64(name, args, "limit") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            insert_if_non_empty(&mut params, "project", project);
            insert_if_non_empty(&mut params, "status", status);
            if let Some(l) = limit {
                params.insert("limit".into(), json!(l));
            }
            match ctx.rpc_call("agent.taskList", Value::Object(params)) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "task_resume" => {
            let task = match req_str(name, args, "task") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let action = match opt_enum(name, args, "action", &["resume", "resolve_retry", "land", "pause", "cancel"]) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let message = match opt_str(name, args, "message") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let worker = match opt_nullable_str(name, args, "worker") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let model = match opt_nullable_str(name, args, "model") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let effort = match opt_nullable_str(name, args, "effort") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let tags = match opt_nullable_str_vec(name, args, "tags") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            params.insert("task".into(), json!(task));
            if let Some(a) = action {
                params.insert("action".into(), json!(a));
            }
            if let Some(m) = message {
                params.insert("message".into(), json!(m));
            }
            insert_nullable_str(&mut params, "worker", worker);
            insert_nullable_str(&mut params, "model", model);
            insert_nullable_str(&mut params, "effort", effort);
            match tags {
                None => {}
                Some(None) => {
                    params.insert("tags".into(), Value::Null);
                }
                Some(Some(v)) => {
                    params.insert("tags".into(), json!(v));
                }
            }
            match ctx.held_call("agent.taskResume", Value::Object(params)) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "task_modify" => {
            let task = match req_str(name, args, "task") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            params.insert("task".into(), json!(task));
            if let Some(v) = match opt_str(name, args, "title") { Ok(v) => v, Err(e) => return e } {
                params.insert("title".into(), json!(v));
            }
            if let Some(v) = match opt_enum(name, args, "priority", PRIORITY_CHOICES) { Ok(v) => v, Err(e) => return e } {
                params.insert("priority".into(), json!(v));
            }
            if let Some(raw_nb) = args.get("not_before") {
                match raw_nb {
                    Value::Null => {
                        params.insert("notBefore".into(), Value::Null);
                    }
                    Value::String(s)
                        if matches!(s.trim().to_ascii_lowercase().as_str(), "" | "none" | "clear") =>
                    {
                        params.insert("notBefore".into(), Value::Null);
                    }
                    _ => match parse_schedule_value(raw_nb, now_epoch_ms()) {
                        Ok(ms) => {
                            params.insert("notBefore".into(), json!(ms));
                        }
                        Err(reason) => return ToolResult::failed(format!("Cannot modify: {reason}")),
                    },
                }
            }
            if let Some(v) = match opt_enum(name, args, "finish_policy", FINISH_POLICY_CHOICES) { Ok(v) => v, Err(e) => return e } {
                params.insert("finishPolicy".into(), json!(v));
            }
            if let Some(v) = match opt_enum(name, args, "workspace_mode", &["inherit", "worktree", "trunk"]) { Ok(v) => v, Err(e) => return e } {
                params.insert("workspaceMode".into(), json!(v));
            }
            if let Some(v) = match opt_enum(name, args, "completion_mode", COMPLETION_CHOICES) { Ok(v) => v, Err(e) => return e } {
                params.insert("completionMode".into(), json!(v));
            }
            if let Some(v) = match opt_enum(name, args, "session_sharing", SESSION_SHARE_CHOICES) { Ok(v) => v, Err(e) => return e } {
                params.insert("sessionSharing".into(), json!(v));
            }
            if let Some(v) = match opt_enum(name, args, "auto_compact", &["inherit", "on", "off"]) { Ok(v) => v, Err(e) => return e } {
                params.insert("autoCompact".into(), json!(v));
            }
            if let Some(raw_obj) = args.get("objective") {
                match raw_obj {
                    Value::Null => {
                        params.insert("objective".into(), Value::Null);
                    }
                    Value::String(s) if ["economy", "balanced", "velocity", "quality", "inherit"].contains(&s.as_str()) => {
                        params.insert("objective".into(), json!(s));
                    }
                    _ => return invalid_args(name, "invalid value for `objective`"),
                }
            }
            insert_nullable_str(&mut params, "handoff", match opt_nullable_str(name, args, "handoff") { Ok(v) => v, Err(e) => return e });
            if let Some(v) = match opt_str(name, args, "message") { Ok(v) => v, Err(e) => return e } {
                params.insert("message".into(), json!(v));
            }
            insert_nullable_str(&mut params, "worker", match opt_nullable_str(name, args, "worker") { Ok(v) => v, Err(e) => return e });
            insert_nullable_str(&mut params, "model", match opt_nullable_str(name, args, "model") { Ok(v) => v, Err(e) => return e });
            insert_nullable_str(&mut params, "effort", match opt_nullable_str(name, args, "effort") { Ok(v) => v, Err(e) => return e });
            match match opt_nullable_str_vec(name, args, "tags") { Ok(v) => v, Err(e) => return e } {
                None => {}
                Some(None) => {
                    params.insert("tags".into(), Value::Null);
                }
                Some(Some(v)) => {
                    params.insert("tags".into(), json!(v));
                }
            }
            if let Some(v) = match opt_str_vec(name, args, "add_depends_on") { Ok(v) => v, Err(e) => return e } {
                params.insert("addDependsOn".into(), json!(v));
            }
            if let Some(v) = match opt_str_vec(name, args, "remove_depends_on") { Ok(v) => v, Err(e) => return e } {
                params.insert("removeDependsOn".into(), json!(v));
            }
            match ctx.rpc_call("agent.taskModify", Value::Object(params)) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "project_settings" => {
            let project = match opt_str(name, args, "project") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            insert_if_non_empty(&mut params, "project", project);
            match ctx.rpc_call("agent.projectSettings", Value::Object(params)) {
                Ok(res) if res.is_null() || res == Value::Bool(false) => {
                    ToolResult::failed("This session is not working on a task in a project.")
                }
                Ok(res) => ToolResult::from_value(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "project_add" => {
            let root = match req_str(name, args, "root") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let policy = match build_policy_patch(name, args) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            params.insert("root".into(), json!(root));
            match opt_str(name, args, "name") {
                Ok(v) => insert_if_some_str(&mut params, "name", v),
                Err(e) => return e,
            }
            match opt_bool(name, args, "create_directory") {
                Ok(Some(v)) => {
                    params.insert("createDirectory".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            match opt_enum(name, args, "init_vcs", INIT_VCS_CHOICES) {
                Ok(v) => insert_if_some_str(&mut params, "initVcs", v),
                Err(e) => return e,
            }
            match opt_enum(name, args, "scaffolding_git", SCAFFOLDING_GIT_CHOICES) {
                Ok(v) => insert_if_some_str(&mut params, "scaffoldingGit", v),
                Err(e) => return e,
            }
            match opt_enum(name, args, "workspace_location", WORKSPACE_LOCATION_CHOICES) {
                Ok(v) => insert_if_some_str(&mut params, "workspaceLocation", v),
                Err(e) => return e,
            }
            match opt_str(name, args, "workspace_root") {
                Ok(v) => insert_if_some_str(&mut params, "workspaceRoot", v),
                Err(e) => return e,
            }
            match opt_str_vec(name, args, "checks") {
                Ok(Some(v)) => {
                    params.insert("checks".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            match opt_str_vec(name, args, "post_landing") {
                Ok(Some(v)) => {
                    params.insert("postLanding".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            if !policy.is_empty() {
                params.insert("policy".into(), Value::Object(policy));
            }
            match opt_bool(name, args, "grant_directory") {
                Ok(Some(v)) => {
                    params.insert("grantDirectory".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            match opt_bool(name, args, "restart") {
                Ok(Some(v)) => {
                    params.insert("restart".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            match ctx.rpc_call("agent.projectAdd", Value::Object(params)) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "project_settings_update" => {
            let mut policy = match build_policy_patch(name, args) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let check_groups = policy.remove("checkGroups");
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            match opt_str(name, args, "project") {
                Ok(v) => insert_if_non_empty(&mut params, "project", v),
                Err(e) => return e,
            }
            match opt_str(name, args, "name") {
                Ok(v) => insert_if_some_str(&mut params, "name", v),
                Err(e) => return e,
            }
            match opt_checks_param(name, args) {
                Ok(Some(v)) => {
                    params.insert("checks".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            if let Some(cg) = check_groups {
                params.insert("checkGroups".into(), cg);
            }
            match opt_str_vec(name, args, "post_landing") {
                Ok(Some(v)) => {
                    params.insert("postLanding".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            if !policy.is_empty() {
                params.insert("policy".into(), Value::Object(policy));
            }
            match ctx.rpc_call("agent.projectUpdateSettings", Value::Object(params)) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "ask_human" => handle_ask_human(ctx, name, args),
        "checkpoint" => {
            let phase = match req_str(name, args, "phase") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let done = match req_str(name, args, "done") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let next = match req_str(name, args, "next") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let params = json!({
                "sessionId": ctx.session_id,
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
            match ctx.held_call("question.ask", params) {
                Ok(res) => ToolResult::text(
                    res.get("reply")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ),
                Err(err) => ToolResult::failed(format!("Could not reach the operator: {err}")),
            }
        }
        "task_complete" => {
            let summary = match req_str(name, args, "summary") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let pr_title = match opt_str(name, args, "pr_title") {
                Ok(Some(v)) => Some(v),
                Ok(None) => match opt_str(name, args, "prTitle") {
                    Ok(v) => v,
                    Err(e) => return e,
                },
                Err(e) => return e,
            };
            let pr_body = match opt_str(name, args, "pr_body") {
                Ok(Some(v)) => Some(v),
                Ok(None) => match opt_str(name, args, "prBody") {
                    Ok(v) => v,
                    Err(e) => return e,
                },
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            params.insert("summary".into(), json!(summary));
            insert_if_non_empty(&mut params, "prTitle", pr_title);
            insert_if_non_empty(&mut params, "prBody", pr_body);
            match ctx.held_call("agent.complete", Value::Object(params)) {
                Ok(result)
                    if matches!(result["status"].as_str(), Some("idle" | "waiting_workers")) =>
                {
                    reply_from_rpc(&result)
                }
                Ok(_) => ToolResult::text("Recorded. The controller is landing the work."),
                Err(err) => ToolResult::failed(format!("Could not report completion: {err}")),
            }
        }
        "turn_complete" => {
            let summary = match opt_str(name, args, "summary") {
                Ok(value) => value,
                Err(error) => return error,
            };
            match ctx.held_call(
                "agent.turnComplete",
                json!({ "sessionId": ctx.session_id, "reason": summary }),
            ) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "wait_workers" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            if let Err(error) = insert_watch_args(name, args, &mut params) {
                return error;
            }
            match ctx.held_call("agent.waitWorkers", Value::Object(params)) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "await_human" => {
            let reason = match req_str(name, args, "reason") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let state = match opt_str(name, args, "state") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            params.insert("reason".into(), json!(reason));
            insert_if_non_empty(&mut params, "state", state);
            match ctx.held_call("agent.awaitHuman", Value::Object(params)) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(format!("Could not hand this over: {err}")),
            }
        }
        "directory_add" => {
            let path = match req_str(name, args, "path") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            params.insert("path".into(), json!(path));
            match opt_bool(name, args, "create") {
                Ok(Some(v)) => {
                    params.insert("create".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            match opt_str(name, args, "reason") {
                Ok(v) => insert_if_non_empty(&mut params, "reason", v),
                Err(e) => return e,
            }
            match opt_str(name, args, "state") {
                Ok(v) => insert_if_non_empty(&mut params, "state", v),
                Err(e) => return e,
            }
            match opt_bool(name, args, "restart") {
                Ok(Some(v)) => {
                    params.insert("restart".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            match ctx.held_call("agent.addDirectory", Value::Object(params)) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "request_directory" => {
            let path = match req_str(name, args, "path") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let reason = match req_str(name, args, "reason") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let state = match opt_str(name, args, "state") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            params.insert("path".into(), json!(path));
            params.insert("reason".into(), json!(reason));
            insert_if_non_empty(&mut params, "state", state);
            match ctx.held_call("agent.requestDirectory", Value::Object(params)) {
                // Never `isError` for a daemon refusal: it is an answer the agent acts on.
                Ok(res) => ToolResult::text(
                    res.get("reply")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ),
                Err(err) => ToolResult::failed(format!("Could not reach the operator: {err}")),
            }
        }
        "land_work" => {
            let summary = match opt_str(name, args, "summary") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let finish_policy = match opt_enum(name, args, "finishPolicy", LAND_POLICY_CHOICES) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let pr_title = match opt_str(name, args, "pr_title") {
                Ok(Some(v)) => Some(v),
                Ok(None) => match opt_str(name, args, "prTitle") {
                    Ok(v) => v,
                    Err(e) => return e,
                },
                Err(e) => return e,
            };
            let pr_body = match opt_str(name, args, "pr_body") {
                Ok(Some(v)) => Some(v),
                Ok(None) => match opt_str(name, args, "prBody") {
                    Ok(v) => v,
                    Err(e) => return e,
                },
                Err(e) => return e,
            };
            let set_aside = match opt_i64_vec(name, args, "set_aside") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            insert_if_non_empty(&mut params, "summary", summary);
            insert_if_non_empty(&mut params, "finishPolicy", finish_policy);
            insert_if_non_empty(&mut params, "prTitle", pr_title);
            insert_if_non_empty(&mut params, "prBody", pr_body);
            if let Some(sa) = set_aside {
                if !sa.is_empty() {
                    params.insert("setAside".into(), json!(sa));
                }
            }
            match ctx.held_call("agent.land", Value::Object(params)) {
                Ok(res) => {
                    if res.get("ok").and_then(Value::as_bool) != Some(true) {
                        let reason = res.get("reason").and_then(Value::as_str).unwrap_or("");
                        return ToolResult::failed(format!("Nothing was landed: {reason}"));
                    }
                    let next_branch = res
                        .get("nextBranch")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let branch = res
                        .get("branch")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let target = res.get("target").and_then(Value::as_str).unwrap_or("unknown");
                    if let (Some(nb), Some(br)) = (next_branch, branch) {
                        let sha = res
                            .get("landedSha")
                            .and_then(Value::as_str)
                            .map(|s| truncate_chars(s, 8))
                            .unwrap_or("unknown");
                        ToolResult::text(conversation_landing_result_text(sha, br, target, nb))
                    } else {
                        ToolResult::text(format!(
                            "This conversation continues in the trunk on {target} \u{2014} no branch to switch to. The task is not finished; carry on."
                        ))
                    }
                }
                Err(err) => ToolResult::failed(format!("Could not land: {err}")),
            }
        }
        "project_list" => match ctx.rpc_call("agent.projectList", json!({ "sessionId": ctx.session_id })) {
            Ok(res) => ToolResult::from_value(&res),
            Err(err) => ToolResult::failed(err),
        },
        "task_create" => {
            let title = match req_str(name, args, "title") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let prompt = match opt_str(name, args, "prompt") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let project = match opt_str(name, args, "project") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let kind = match opt_enum(name, args, "kind", TASK_KIND_CHOICES) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let priority = match opt_enum(name, args, "priority", PRIORITY_CHOICES) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let assignee_hint = match opt_enum(name, args, "assignee_hint", ASSIGNEE_HINT_CHOICES) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let aggregate = match opt_bool(name, args, "aggregate") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let not_before = match args.get("not_before") {
                None | Some(Value::Null) => None,
                Some(val) => match parse_schedule_value(val, now_epoch_ms()) {
                    Ok(ms) => Some(ms),
                    Err(reason) => return ToolResult::text(format!("Not filed: {reason}")),
                },
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            params.insert("title".into(), json!(title));
            insert_if_non_empty(&mut params, "prompt", prompt);
            insert_if_non_empty(&mut params, "project", project);
            insert_if_non_empty(&mut params, "kind", kind);
            insert_if_non_empty(&mut params, "priority", priority);
            if let Some(ms) = not_before {
                params.insert("notBefore".into(), json!(ms));
            }
            insert_if_non_empty(&mut params, "assigneeHint", assignee_hint);
            if aggregate == Some(true) {
                params.insert("aggregate".into(), json!(true));
            }
            match ctx.rpc_call("agent.createTask", Value::Object(params)) {
                Ok(res) => {
                    if res.get("ok").and_then(Value::as_bool) != Some(true) {
                        let reason = res.get("reason").and_then(Value::as_str).unwrap_or("");
                        return ToolResult::text(format!("Not filed: {reason}"));
                    }
                    let seq = res.get("seq").and_then(Value::as_i64).unwrap_or(0);
                    let where_part = res
                        .get("projectName")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|n| format!(" in {n}"))
                        .unwrap_or_default();
                    let status = res.get("status").and_then(Value::as_str);
                    let nb = res.get("notBefore").and_then(Value::as_i64);
                    let state = match (status, nb) {
                        (Some("scheduled"), Some(ms)) if ms != 0 => {
                            format!(" (scheduled for {})", format_iso_utc_ms(ms))
                        }
                        (Some(st), _) if !st.is_empty() => format!(" ({st})"),
                        _ => String::new(),
                    };
                    let landing = res
                        .get("landingTarget")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|t| format!(" Landing into {t}."))
                        .unwrap_or_default();
                    ToolResult::text(format!("Filed as t{seq}{where_part}{state}.{landing}"))
                }
                Err(err) => ToolResult::failed(err),
            }
        }
        "task_split" => handle_task_split(ctx, name, args),
        "delegation_status" => {
            match ctx.rpc_call("agent.delegationStatus", json!({ "sessionId": ctx.session_id })) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "subtask_brief" => {
            let include_closed = match opt_bool(name, args, "include_closed") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            if let Some(ic) = include_closed {
                params.insert("includeClosed".into(), json!(ic));
            }
            match ctx.rpc_call("agent.subtaskBrief", Value::Object(params)) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "subtask_brief_alarm" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            match opt_bool(name, args, "enabled") {
                Ok(Some(v)) => {
                    params.insert("enabled".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            match opt_num(name, args, "interval_minutes") {
                Ok(Some(v)) => {
                    params.insert("intervalMinutes".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            match opt_bool(name, args, "early_on_settle") {
                Ok(Some(v)) => {
                    params.insert("earlyOnSettle".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            match ctx.rpc_call("agent.subtaskBriefAlarm", Value::Object(params)) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "debate_round" => {
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            match opt_bool(name, args, "continue") {
                Ok(Some(v)) => {
                    params.insert("continue".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            if let Some(briefs_val) = args.get("briefs") {
                if !briefs_val.is_null() {
                    let Some(arr) = briefs_val.as_array() else {
                        return invalid_args(name, "expected array for `briefs`");
                    };
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let Some(obj) = item.as_object() else {
                            return invalid_args(name, "expected object entries in `briefs`");
                        };
                        let seat = match req_i64(name, obj, "seat") {
                            Ok(s) => s,
                            Err(e) => return e,
                        };
                        let text = match req_str(name, obj, "text") {
                            Ok(t) => t,
                            Err(e) => return e,
                        };
                        out.push(json!({ "seat": seat, "text": text }));
                    }
                    params.insert("briefs".into(), Value::Array(out));
                }
            }
            match opt_bool(name, args, "converged") {
                Ok(Some(v)) => {
                    params.insert("converged".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            for field in ["agreement", "dissent", "confidence", "unresolved"] {
                match opt_str(name, args, field) {
                    Ok(v) => insert_if_non_empty(&mut params, field, v),
                    Err(e) => return e,
                }
            }
            match ctx.held_call("agent.debateRound", Value::Object(params)) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "task_depend" => {
            let task = match req_i64(name, args, "task") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let depends_on = match req_i64(name, args, "depends_on") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let params = json!({
                "sessionId": ctx.session_id,
                "taskSeq": task,
                "dependsOnSeq": depends_on
            });
            match ctx.rpc_call("agent.depend", params) {
                Ok(res) => {
                    if res.get("ok").and_then(Value::as_bool) == Some(true) {
                        ToolResult::text(format!("t{task} now waits for t{depends_on}."))
                    } else {
                        let reason = res.get("reason").and_then(Value::as_str).unwrap_or("");
                        ToolResult::failed(format!("Not added: {reason}"))
                    }
                }
                Err(err) => ToolResult::failed(err),
            }
        }
        "handoff" => {
            let note = match req_str(name, args, "note") {
                Ok(v) => v,
                Err(e) => return e,
            };
            match ctx.rpc_call("agent.handoff", json!({ "sessionId": ctx.session_id, "note": note })) {
                Ok(_) => ToolResult::text("Handoff recorded."),
                Err(err) => ToolResult::failed(err),
            }
        }
        "recurring_list" => {
            let project = match opt_str(name, args, "project") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let include_disabled = match opt_bool(name, args, "include_disabled") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            insert_if_non_empty(&mut params, "project", project);
            if let Some(inc) = include_disabled {
                params.insert("includeDisabled".into(), json!(inc));
            }
            match ctx.rpc_call("agent.recurringList", Value::Object(params)) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "recurring_create" => {
            let title = match req_str(name, args, "title") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let Some(schedule) = args.get("schedule") else {
                return invalid_args(name, "expected `schedule`");
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            params.insert("title".into(), json!(title));
            params.insert("schedule".into(), schedule.clone());
            for (from, to) in [
                ("prompt", "prompt"),
                ("timezone", "timezone"),
                ("project", "project"),
                ("priority", "priority"),
                ("finish_policy", "finishPolicy"),
                ("workspace_mode", "workspaceMode"),
                ("overlap_policy", "overlapPolicy"),
                ("missed_policy", "missedPolicy"),
            ] {
                match opt_str(name, args, from) {
                    Ok(v) => insert_if_non_empty(&mut params, to, v),
                    Err(e) => return e,
                }
            }
            match opt_i64(name, args, "max_runs") {
                Ok(Some(v)) => {
                    params.insert("maxRuns".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            match opt_bool(name, args, "enabled") {
                Ok(Some(v)) => {
                    params.insert("enabled".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            match ctx.rpc_call("agent.recurringCreate", Value::Object(params)) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "recurring_update" => {
            let id = match req_str(name, args, "id") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("sessionId".into(), json!(ctx.session_id));
            params.insert("id".into(), json!(id));
            if let Some(schedule) = args.get("schedule") {
                params.insert("schedule".into(), schedule.clone());
            }
            for (from, to) in [
                ("title", "title"),
                ("prompt", "prompt"),
                ("timezone", "timezone"),
                ("priority", "priority"),
                ("finish_policy", "finishPolicy"),
                ("workspace_mode", "workspaceMode"),
                ("overlap_policy", "overlapPolicy"),
                ("missed_policy", "missedPolicy"),
            ] {
                match opt_str(name, args, from) {
                    Ok(v) => insert_if_non_empty(&mut params, to, v),
                    Err(e) => return e,
                }
            }
            if let Some(v) = args.get("max_runs") {
                params.insert("maxRuns".into(), v.clone());
            }
            match opt_bool(name, args, "enabled") {
                Ok(Some(v)) => {
                    params.insert("enabled".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            match ctx.rpc_call("agent.recurringUpdate", Value::Object(params)) {
                Ok(res) => reply_from_rpc(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        _ => ToolResult::failed(format!("Tool {name} not found")),
    }
}

fn handle_ask_human(ctx: &ToolContext<'_>, tool: &str, args: &Map<String, Value>) -> ToolResult {
    let question = match req_str(tool, args, "question") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let header = match opt_str(tool, args, "header") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let raw_options: Vec<QuestionOption> = match args.get("options") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) => parse_option_list(s),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for (index, entry) in arr.iter().enumerate() {
                match entry {
                    Value::String(s) => out.push(QuestionOption {
                        id: format!("opt{}", index + 1),
                        label: s.clone(),
                        detail: None,
                    }),
                    Value::Object(obj) => {
                        let label = match req_str(tool, obj, "label") {
                            Ok(l) => l,
                            Err(e) => return e,
                        };
                        let detail = match opt_str(tool, obj, "detail") {
                            Ok(d) => d.filter(|s| !s.is_empty()).map(ToString::to_string),
                            Err(e) => return e,
                        };
                        out.push(QuestionOption {
                            id: format!("opt{}", index + 1),
                            label: label.to_string(),
                            detail,
                        });
                    }
                    _ => return invalid_args(tool, "expected string or object in `options`"),
                }
            }
            out
        }
        Some(_) => return invalid_args(tool, "expected array or string for `options`"),
    };

    let explicit_multi = opt_bool(tool, args, "multi_select").ok().flatten() == Some(true)
        || opt_bool(tool, args, "multiSelect").ok().flatten() == Some(true)
        || opt_bool(tool, args, "is_multi_select").ok().flatten() == Some(true)
        || opt_bool(tool, args, "multiple").ok().flatten() == Some(true);

    let initial_kind = if explicit_multi {
        QuestionKind::Multi
    } else if !raw_options.is_empty() {
        QuestionKind::Choice
    } else {
        QuestionKind::Text
    };
    let asked = normalise_ask(question, header, initial_kind, raw_options);

    let mut params = Map::new();
    params.insert("sessionId".into(), json!(ctx.session_id));
    params.insert("origin".into(), json!("ask_human"));
    params.insert("kind".into(), json!(asked.kind.as_str()));
    params.insert("question".into(), json!(asked.question));
    if let Some(h) = asked.header {
        params.insert("header".into(), json!(h));
    }
    if !asked.options.is_empty() {
        params.insert("options".into(), json!(asked.options));
    }

    match ctx.held_call("question.ask", Value::Object(params)) {
        Ok(res) => ToolResult::text(
            res.get("reply")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        Err(err) => ToolResult::failed(format!("Could not reach the operator: {err}")),
    }
}

fn insert_watch_args(
    tool: &str,
    args: &Map<String, Value>,
    params: &mut Map<String, Value>,
) -> Result<(), ToolResult> {
    let mode = opt_enum(tool, args, "watch_mode", &["progressive", "batch"])?;
    insert_if_non_empty(params, "watchMode", mode);
    if let Some(interval) = opt_i64(tool, args, "interval_minutes")? {
        params.insert("intervalMinutes".into(), json!(interval));
    }
    Ok(())
}

fn handle_task_split(ctx: &ToolContext<'_>, tool: &str, args: &Map<String, Value>) -> ToolResult {
    let approval = match opt_str(tool, args, "approval") {
        Ok(v) => v,
        Err(e) => return e,
    };
    let token = match opt_str(tool, args, "token") {
        Ok(v) => v,
        Err(e) => return e,
    };

    let mut pieces_out = Vec::new();
    if let Some(pieces_val) = args.get("pieces") {
        if !pieces_val.is_null() {
            let Some(arr) = pieces_val.as_array() else {
                return invalid_args(tool, "expected array for `pieces`");
            };
            for item in arr {
                let Some(obj) = item.as_object() else {
                    return invalid_args(tool, "expected object entries in `pieces`");
                };
                let instruction = match req_str(tool, obj, "instruction") {
                    Ok(v) => v,
                    Err(e) => return e,
                };
                let mut piece = Map::new();
                piece.insert("title".into(), json!(instruction));
                match opt_str(tool, obj, "summary") {
                    Ok(v) => insert_if_non_empty(&mut piece, "summary", v),
                    Err(e) => return e,
                }
                match opt_str_vec(tool, obj, "tags") {
                    Ok(Some(tags)) if !tags.is_empty() => {
                        piece.insert("modelTags".into(), json!(tags));
                    }
                    Ok(_) => {}
                    Err(e) => return e,
                }
                match opt_enum(tool, obj, "class", MODEL_CLASS_CHOICES) {
                    Ok(v) => insert_if_non_empty(&mut piece, "modelClass", v),
                    Err(e) => return e,
                }
                for key in ["adapter", "worker", "model", "effort"] {
                    match opt_str(tool, obj, key) {
                        Ok(v) => insert_if_non_empty(&mut piece, key, v),
                        Err(e) => return e,
                    }
                }
                let deps = match opt_i64_vec(tool, obj, "depends_on") {
                    Ok(Some(v)) => v,
                    Ok(None) => Vec::new(),
                    Err(e) => return e,
                };
                piece.insert("dependsOn".into(), json!(deps));
                pieces_out.push(Value::Object(piece));
            }
        }
    }

    let mut params = Map::new();
    params.insert("sessionId".into(), json!(ctx.session_id));
    insert_if_non_empty(&mut params, "approval", approval);
    insert_if_non_empty(&mut params, "token", token);
    params.insert("pieces".into(), Value::Array(pieces_out));

    if let Err(error) = insert_watch_args(tool, args, &mut params) {
        return error;
    }
    match ctx.held_call("agent.split", Value::Object(params)) {
        Ok(res) => reply_from_rpc(&res),
        Err(err) => ToolResult::failed(err),
    }
}

// ============================================================================ controller tier

fn controller_tool_defs() -> Vec<ToolDef> {
    vec![
        def(
            "fleet_status",
            "What the fleet is doing",
            "Every worker, its quota reading with the age of that reading, and its live sessions. A quota percentage is never current \u{2014} check sampledAt before you reason about it.",
            obj_schema(json!({}), &[]),
        ),
        def(
            "task_list",
            "List tasks",
            "Every task on the board, with status, origin, lineage and spend.",
            obj_schema(
                json!({
                    "project_id": { "type": "string" }
                }),
                &[],
            ),
        ),
        def(
            "task_get",
            "Read one task",
            "The task, its whole thread, and every run against it.",
            obj_schema(
                json!({
                    "id": { "type": "string" }
                }),
                &["id"],
            ),
        ),
        def(
            "task_create",
            "File a task",
            "File work into the queue. It is visible on the board immediately and dispatches once admitted (or waits on `depends_on` / `not_before` if provided).",
            obj_schema(
                json!({
                    "title": { "type": "string" },
                    "prompt": { "type": "string" },
                    "project_id": { "type": "string" },
                    "priority": { "type": "string", "enum": PRIORITY_CHOICES },
                    "depends_on": { "type": "array", "items": { "type": "string" } },
                    "not_before": {
                        "anyOf": [{ "type": "string" }, { "type": "number" }],
                        "description": "Schedule the task to start no earlier than this time (holds it in `scheduled` until due): ISO-8601 timestamp (e.g. \"2026-12-27T10:00:00-08:00\" or \"2026-12-27T18:00:00Z\"), relative delay (e.g. \"+2h\", \"30m\", \"+2d\"), or Unix epoch milliseconds. Omit to queue immediately."
                    }
                }),
                &["title"],
            ),
        ),
        def(
            "task_update",
            "Change a task",
            "Retitle, reprioritise, set an estimate, or schedule/reschedule (`not_before`). Does not change status directly.",
            obj_schema(
                json!({
                    "id": { "type": "string" },
                    "title": { "type": "string" },
                    "priority": { "type": "string", "enum": PRIORITY_CHOICES },
                    "est_tokens": { "type": "number" },
                    "not_before": {
                        "anyOf": [{ "type": "string" }, { "type": "number" }, { "type": "null" }],
                        "description": "Schedule or reschedule the task (ISO-8601 timestamp, relative delay like \"+2h\", or Unix epoch ms), or `null` to clear an existing schedule."
                    }
                }),
                &["id"],
            ),
        ),
        def(
            "task_cancel",
            "Stop work on a task",
            "Cancel is not delete. The work winds down and the task comes to rest in a state you choose; nothing is destroyed and no run is lost. There is deliberately no delete in this tier.",
            obj_schema(
                json!({
                    "id": { "type": "string" },
                    "resting_state": { "type": "string", "enum": RESTING_STATE_CHOICES },
                    "reason": { "type": "string" }
                }),
                &["id"],
            ),
        ),
        def(
            "estimate",
            "What work like this has cost",
            "The median of completed runs, with its confidence and basis. Read the basis: with no history it is a deliberately pessimistic guess, not a measurement.",
            obj_schema(
                json!({
                    "id": { "type": "string" }
                }),
                &["id"],
            ),
        ),
        def(
            "approval_list",
            "Approvals waiting on an answer",
            "Each carries the blocked session cache expiry. Waiting is priced, which is why these are not notifications.",
            obj_schema(json!({}), &[]),
        ),
        def(
            "approval_answer",
            "Answer one approval",
            "Unblock a session. allow_always remembers the answer as a project rule, so the same question is answered in 30ms next time and never reaches anyone.",
            obj_schema(
                json!({
                    "id": { "type": "string" },
                    "decision": { "type": "string", "enum": APPROVAL_DECISION_CHOICES }
                }),
                &["id", "decision"],
            ),
        ),
        def(
            "resource_status",
            "What is contended for",
            "Workspaces, exclusive locks and rate-limited services, with who holds what.",
            obj_schema(json!({}), &[]),
        ),
        def(
            "project_list",
            "List projects",
            "Active Warmstart projects with ids, roots, VCS, and configs.",
            obj_schema(json!({}), &[]),
        ),
        def(
            "project_add",
            "Create or register a project",
            "Create/register a project directory (optionally initializing git/jj, checks, and policy).",
            obj_schema(
                json!({
                    "root": { "type": "string" },
                    "name": { "type": "string" },
                    "create_directory": { "type": "boolean" },
                    "init_vcs": { "type": "string", "enum": INIT_VCS_CHOICES },
                    "scaffolding_git": { "type": "string", "enum": SCAFFOLDING_GIT_CHOICES },
                    "workspace_location": { "type": "string", "enum": WORKSPACE_LOCATION_CHOICES },
                    "workspace_root": { "type": "string" },
                    "checks": { "type": "array", "items": { "type": "string" } },
                    "post_landing": { "type": "array", "items": { "type": "string" } },
                    "finish": { "type": "string", "enum": FINISH_POLICY_CHOICES },
                    "landing_target": { "type": "string" },
                    "workspace_mode": { "type": "string", "enum": WORKSPACE_MODE_CHOICES },
                    "pool_size": { "type": "integer" },
                    "loomfs": {}
                }),
                &["root"],
            ),
        ),
        def(
            "project_settings_update",
            "Update project settings",
            "Update a project\u{2019}s name, landing verify checks (saved to `.warmstart/project.json` under `check` / `checkGroups`), post-landing commands, or policy by project id.",
            obj_schema(
                json!({
                    "id": { "type": "string" },
                    "name": { "type": "string" },
                    "checks": { "type": "array", "items": { "type": "string" }, "description": "Landing verify check commands written to `.warmstart/project.json` under `check`" },
                    "check": { "type": "array", "items": { "type": "string" }, "description": "Alias for `checks` (landing verify commands under `check`)" },
                    "check_groups": { "type": ["array", "null"], "items": { "type": "array", "items": { "type": "string" } }, "description": "Optional staged landing verify checks (`checkGroups`) or null to clear" },
                    "post_landing": { "type": "array", "items": { "type": "string" } },
                    "finish": { "type": "string", "enum": FINISH_POLICY_CHOICES },
                    "landing_target": { "type": "string" },
                    "push_remote": { "type": ["string", "null"] },
                    "upstream_remote": { "type": ["string", "null"] },
                    "fork_only": { "type": ["array", "null"], "items": { "type": "string" } },
                    "finish_instruction": { "type": ["string", "null"] },
                    "session_share": { "type": "string", "enum": SESSION_SHARE_CHOICES },
                    "completion": { "type": "string", "enum": COMPLETION_CHOICES },
                    "epoch": { "description": "Context rollout (Epochs) policy object (`session.epoch`) or null" },
                    "workspace_mode": { "type": "string", "enum": WORKSPACE_MODE_CHOICES },
                    "pool_size": { "type": "integer" },
                    "workspace_root": { "type": "string" },
                    "workspace_location": { "type": "string", "enum": WORKSPACE_LOCATION_CHOICES },
                    "prune_on_release": { "type": ["array", "null"], "items": { "type": "string" } },
                    "prepare": { "type": "array", "items": { "type": "string" } },
                    "quota_auto_resume": { "type": "boolean" },
                    "prompt_orientation": { "type": "string", "enum": ORIENTATION_CHOICES },
                    "prompt_seed": { "type": ["string", "null"] },
                    "dependency_store": {},
                    "cow": {},
                    "loomfs": {}
                }),
                &["id"],
            ),
        ),
        def(
            "recurring_list",
            "List recurring task schedules",
            "List recurring tasks across all projects or filtered by `project_id`.",
            obj_schema(
                json!({
                    "project_id": { "type": "string" },
                    "include_disabled": { "type": "boolean" }
                }),
                &[],
            ),
        ),
        def(
            "recurring_create",
            "Schedule a recurring task",
            "Create a recurring task schedule (daily, weekly, monthly, interval, or 5-field cron). Accepts shorthand string or structured schedule object.",
            obj_schema(
                json!({
                    "title": { "type": "string" },
                    "prompt": { "type": "string" },
                    "project_id": { "type": "string" },
                    "schedule": { "description": "e.g. \"daily 09:00\", \"weekdays 09:00\", \"weekly mon,fri 10:00\", \"every 2h\", \"0 9 * * 1-5\" or structured object." },
                    "timezone": { "type": "string" },
                    "priority": { "type": "string", "enum": PRIORITY_CHOICES },
                    "finish_policy": { "type": "string", "enum": FINISH_POLICY_CHOICES },
                    "workspace_mode": { "type": "string", "enum": WORKSPACE_MODE_CHOICES },
                    "overlap_policy": { "type": "string", "enum": ["allow", "skip_if_active"] },
                    "missed_policy": { "type": "string", "enum": ["run_once", "skip"] },
                    "max_runs": { "type": "integer" },
                    "enabled": { "type": "boolean" }
                }),
                &["title", "schedule"],
            ),
        ),
        def(
            "recurring_update",
            "Update, pause, or resume a recurring task",
            "Modify an existing recurring task by `r<seq>` or UUID (`enabled: false` pauses; `enabled: true` resumes).",
            obj_schema(
                json!({
                    "id": { "type": "string" },
                    "title": { "type": "string" },
                    "prompt": { "type": "string" },
                    "project_id": { "type": ["string", "null"] },
                    "schedule": {},
                    "timezone": { "type": "string" },
                    "priority": { "type": "string", "enum": PRIORITY_CHOICES },
                    "finish_policy": { "type": "string", "enum": FINISH_POLICY_CHOICES },
                    "workspace_mode": { "type": "string", "enum": WORKSPACE_MODE_CHOICES },
                    "overlap_policy": { "type": "string", "enum": ["allow", "skip_if_active"] },
                    "missed_policy": { "type": "string", "enum": ["run_once", "skip"] },
                    "max_runs": { "type": ["integer", "null"] },
                    "enabled": { "type": "boolean" }
                }),
                &["id"],
            ),
        ),
    ]
}

fn dispatch_controller(ctx: &ToolContext<'_>, name: &str, args: &Map<String, Value>) -> ToolResult {
    match name {
        "fleet_status" => match ctx.rpc_call_empty("fleet.list") {
            Ok(res) => ToolResult::from_value(&res),
            Err(err) => ToolResult::failed(err),
        },
        "task_list" => {
            let project_id = match opt_str(name, args, "project_id") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            insert_if_non_empty(&mut params, "projectId", project_id);
            match ctx.rpc_call("task.list", Value::Object(params)) {
                Ok(res) => ToolResult::from_value(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "task_get" => {
            let id = match req_str(name, args, "id") {
                Ok(v) => v,
                Err(e) => return e,
            };
            match ctx.rpc_call("task.get", json!({ "id": id })) {
                Ok(res) => ToolResult::from_value(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "task_create" => {
            let title = match req_str(name, args, "title") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let prompt = match opt_str(name, args, "prompt") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let project_id = match opt_str(name, args, "project_id") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let priority = match opt_enum(name, args, "priority", PRIORITY_CHOICES) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let depends_on = match opt_str_vec(name, args, "depends_on") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let not_before = match args.get("not_before") {
                None => None,
                Some(val) => {
                    let now = now_epoch_ms();
                    let ms = match parse_schedule_value(val, now) {
                        Ok(ms) => ms,
                        Err(reason) => return ToolResult::text(format!("Not filed: {reason}")),
                    };
                    if ms <= now {
                        return ToolResult::text(format!(
                            "Not filed: not_before must be in the future (got {}; current time is {})",
                            format_iso_utc_ms(ms),
                            format_iso_utc_ms(now)
                        ));
                    }
                    Some(ms)
                }
            };
            let mut params = Map::new();
            params.insert("title".into(), json!(title));
            insert_if_non_empty(&mut params, "prompt", prompt);
            insert_if_non_empty(&mut params, "projectId", project_id);
            insert_if_non_empty(&mut params, "priority", priority);
            if let Some(deps) = depends_on {
                params.insert("dependsOn".into(), json!(deps));
            }
            if let Some(ms) = not_before {
                params.insert("notBefore".into(), json!(ms));
            }
            match ctx.rpc_call("task.create", Value::Object(params)) {
                Ok(task) => {
                    let seq = task.get("seq").and_then(Value::as_i64).unwrap_or(0);
                    let status = task.get("status").and_then(Value::as_str).unwrap_or("");
                    let nb = task.get("notBefore").and_then(Value::as_i64);
                    let state = match (status, nb) {
                        ("scheduled", Some(ms)) if ms != 0 => {
                            format!("scheduled for {}", format_iso_utc_ms(ms))
                        }
                        _ => status.to_string(),
                    };
                    ToolResult::text(format!("Filed as t{seq} ({state})."))
                }
                Err(err) => ToolResult::failed(err),
            }
        }
        "task_update" => {
            let id = match req_str(name, args, "id") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let title = match opt_str(name, args, "title") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let priority = match opt_enum(name, args, "priority", PRIORITY_CHOICES) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let est_tokens = match opt_num(name, args, "est_tokens") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let not_before: Option<Option<i64>> = match args.get("not_before") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(val) => {
                    let now = now_epoch_ms();
                    let ms = match parse_schedule_value(val, now) {
                        Ok(ms) => ms,
                        Err(reason) => return ToolResult::text(format!("Not updated: {reason}")),
                    };
                    if ms <= now {
                        return ToolResult::text(format!(
                            "Not updated: not_before must be in the future (got {}; current time is {})",
                            format_iso_utc_ms(ms),
                            format_iso_utc_ms(now)
                        ));
                    }
                    Some(Some(ms))
                }
            };
            let mut params = Map::new();
            params.insert("id".into(), json!(id));
            insert_if_non_empty(&mut params, "title", title);
            insert_if_non_empty(&mut params, "priority", priority);
            if let Some(et) = est_tokens {
                params.insert("estTokens".into(), json!(et));
            }
            match not_before {
                None => {}
                Some(None) => {
                    params.insert("notBefore".into(), Value::Null);
                }
                Some(Some(ms)) => {
                    params.insert("notBefore".into(), json!(ms));
                }
            }
            match ctx.rpc_call("task.update", Value::Object(params)) {
                Ok(res) => ToolResult::from_value(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "task_cancel" => {
            let id = match req_str(name, args, "id") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let resting_state = match opt_enum(name, args, "resting_state", RESTING_STATE_CHOICES) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let reason = match opt_str(name, args, "reason") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("id".into(), json!(id));
            insert_if_non_empty(&mut params, "restingState", resting_state);
            insert_if_non_empty(&mut params, "reason", reason);
            match ctx.rpc_call("task.cancel", Value::Object(params)) {
                Ok(task) => {
                    let seq = task.get("seq").and_then(Value::as_i64).unwrap_or(0);
                    let status = task.get("status").and_then(Value::as_str).unwrap_or("");
                    ToolResult::text(format!("t{seq} is {status}."))
                }
                Err(err) => ToolResult::failed(err),
            }
        }
        "estimate" => {
            let id = match req_str(name, args, "id") {
                Ok(v) => v,
                Err(e) => return e,
            };
            match ctx.rpc_call("task.estimate", json!({ "id": id })) {
                Ok(res) => ToolResult::from_value(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "approval_list" => match ctx.rpc_call_empty("approval.list") {
            Ok(res) => ToolResult::from_value(&res),
            Err(err) => ToolResult::failed(err),
        },
        "approval_answer" => {
            let id = match req_str(name, args, "id") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let decision = match req_enum(name, args, "decision", APPROVAL_DECISION_CHOICES) {
                Ok(v) => v,
                Err(e) => return e,
            };
            match ctx.rpc_call("approval.answer", json!({ "id": id, "decision": decision })) {
                Ok(res) => ToolResult::from_value(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "resource_status" => match ctx.rpc_call_empty("resource.list") {
            Ok(res) => ToolResult::from_value(&res),
            Err(err) => ToolResult::failed(err),
        },
        "project_list" => match ctx.rpc_call_empty("project.list") {
            Ok(res) => ToolResult::from_value(&res),
            Err(err) => ToolResult::failed(err),
        },
        "project_add" => {
            let root = match req_str(name, args, "root") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let policy = match build_policy_patch(name, args) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let create_dir = match opt_bool(name, args, "create_directory") {
                Ok(v) => v.unwrap_or(true),
                Err(e) => return e,
            };
            let post_landing = match opt_str_vec(name, args, "post_landing") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("root".into(), json!(root));
            params.insert("createDirectory".into(), json!(create_dir));
            match opt_str(name, args, "name") {
                Ok(v) => insert_if_some_str(&mut params, "name", v),
                Err(e) => return e,
            }
            match opt_enum(name, args, "init_vcs", INIT_VCS_CHOICES) {
                Ok(v) => insert_if_some_str(&mut params, "initVcs", v),
                Err(e) => return e,
            }
            match opt_enum(name, args, "scaffolding_git", SCAFFOLDING_GIT_CHOICES) {
                Ok(v) => insert_if_some_str(&mut params, "scaffoldingGit", v),
                Err(e) => return e,
            }
            match opt_enum(name, args, "workspace_location", WORKSPACE_LOCATION_CHOICES) {
                Ok(v) => insert_if_some_str(&mut params, "workspaceLocation", v),
                Err(e) => return e,
            }
            match opt_str(name, args, "workspace_root") {
                Ok(v) => insert_if_some_str(&mut params, "workspaceRoot", v),
                Err(e) => return e,
            }
            match opt_str_vec(name, args, "checks") {
                Ok(Some(v)) => {
                    params.insert("checks".into(), json!(v));
                }
                Ok(None) => {}
                Err(e) => return e,
            }
            if !policy.is_empty() {
                params.insert("policy".into(), Value::Object(policy));
            }
            match ctx.rpc_call("project.create", Value::Object(params)) {
                Ok(created) => {
                    let project = if let Some(commands) = post_landing {
                        let pid = created
                            .get("project")
                            .and_then(|p| p.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        match ctx.rpc_call(
                            "project.setPostLanding",
                            json!({ "id": pid, "commands": commands }),
                        ) {
                            Ok(updated) => updated,
                            Err(err) => return ToolResult::failed(err),
                        }
                    } else {
                        created.get("project").cloned().unwrap_or(Value::Null)
                    };
                    let mut combined = created.as_object().cloned().unwrap_or_default();
                    combined.insert("project".into(), project);
                    ToolResult::from_value(&Value::Object(combined))
                }
                Err(err) => ToolResult::failed(err),
            }
        }
        "project_settings_update" => {
            let id = match req_str(name, args, "id") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let policy = match build_policy_patch(name, args) {
                Ok(p) => p,
                Err(e) => return e,
            };
            let name_opt = match opt_str(name, args, "name") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let checks = match opt_checks_param(name, args) {
                Ok(v) => v,
                Err(e) => return e,
            };
            let post_landing = match opt_str_vec(name, args, "post_landing") {
                Ok(v) => v,
                Err(e) => return e,
            };

            let mut project: Option<Value> = None;
            if let Some(n) = name_opt {
                match ctx.rpc_call("project.rename", json!({ "id": id, "name": n })) {
                    Ok(v) => project = Some(v),
                    Err(err) => return ToolResult::failed(err),
                }
            }
            if let Some(c) = checks {
                match ctx.rpc_call("project.setChecks", json!({ "id": id, "checks": c })) {
                    Ok(v) => project = Some(v),
                    Err(err) => return ToolResult::failed(err),
                }
            }
            if let Some(pl) = post_landing {
                match ctx.rpc_call("project.setPostLanding", json!({ "id": id, "commands": pl })) {
                    Ok(v) => project = Some(v),
                    Err(err) => return ToolResult::failed(err),
                }
            }
            if !policy.is_empty() {
                let mut policy_params = policy;
                policy_params.insert("id".into(), json!(id));
                match ctx.rpc_call("project.setPolicy", Value::Object(policy_params)) {
                    Ok(v) => project = Some(v),
                    Err(err) => return ToolResult::failed(err),
                }
            }
            match project {
                Some(v) => ToolResult::from_value(&v),
                None => ToolResult::failed("no settings provided to update"),
            }
        }
        "recurring_list" => {
            let mut params = Map::new();
            if let Ok(v) = opt_str(name, args, "project_id") {
                insert_if_non_empty(&mut params, "projectId", v);
            }
            if let Ok(Some(inc)) = opt_bool(name, args, "include_disabled") {
                params.insert("includeDisabled".into(), json!(inc));
            }
            match ctx.rpc_call("recurring.list", Value::Object(params)) {
                Ok(res) => ToolResult::from_value(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "recurring_create" => {
            let title = match req_str(name, args, "title") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let Some(schedule) = args.get("schedule") else {
                return invalid_args(name, "expected `schedule`");
            };
            let mut params = Map::new();
            params.insert("title".into(), json!(title));
            params.insert("schedule".into(), schedule.clone());
            for (from, to) in [
                ("prompt", "prompt"),
                ("project_id", "projectId"),
                ("timezone", "timezone"),
                ("priority", "priority"),
                ("finish_policy", "finishPolicy"),
                ("workspace_mode", "workspaceMode"),
                ("overlap_policy", "overlapPolicy"),
                ("missed_policy", "missedPolicy"),
            ] {
                match opt_str(name, args, from) {
                    Ok(v) => insert_if_non_empty(&mut params, to, v),
                    Err(e) => return e,
                }
            }
            if let Ok(Some(v)) = opt_i64(name, args, "max_runs") {
                params.insert("maxRuns".into(), json!(v));
            }
            if let Ok(Some(v)) = opt_bool(name, args, "enabled") {
                params.insert("enabled".into(), json!(v));
            }
            params.insert("createdBy".into(), json!({ "kind": "controller" }));
            match ctx.rpc_call("recurring.create", Value::Object(params)) {
                Ok(res) => ToolResult::from_value(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        "recurring_update" => {
            let id = match req_str(name, args, "id") {
                Ok(v) => v,
                Err(e) => return e,
            };
            let mut params = Map::new();
            params.insert("id".into(), json!(id));
            if let Some(schedule) = args.get("schedule") {
                params.insert("schedule".into(), schedule.clone());
            }
            for (from, to) in [
                ("title", "title"),
                ("prompt", "prompt"),
                ("timezone", "timezone"),
                ("priority", "priority"),
                ("finish_policy", "finishPolicy"),
                ("workspace_mode", "workspaceMode"),
                ("overlap_policy", "overlapPolicy"),
                ("missed_policy", "missedPolicy"),
            ] {
                match opt_str(name, args, from) {
                    Ok(v) => insert_if_non_empty(&mut params, to, v),
                    Err(e) => return e,
                }
            }
            if let Some(v) = args.get("project_id") {
                params.insert("projectId".into(), v.clone());
            }
            if let Some(v) = args.get("max_runs") {
                params.insert("maxRuns".into(), v.clone());
            }
            if let Ok(Some(v)) = opt_bool(name, args, "enabled") {
                params.insert("enabled".into(), json!(v));
            }
            match ctx.rpc_call("recurring.update", Value::Object(params)) {
                Ok(res) => ToolResult::from_value(&res),
                Err(err) => ToolResult::failed(err),
            }
        }
        _ => ToolResult::failed(format!("Tool {name} not found")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct RecordingRpc {
        calls: Mutex<Vec<(String, Option<Value>)>>,
        reply: Value,
    }

    impl RecordingRpc {
        fn new(reply: Value) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                reply,
            })
        }
    }

    impl RpcClient for RecordingRpc {
        fn call(&self, method: &str, params: Option<Value>) -> Result<Value, String> {
            self.calls.lock().unwrap().push((method.to_string(), params));
            Ok(self.reply.clone())
        }
    }

    #[test]
    fn tier_tool_lists_match_baseline_and_never_expose_task_delete() {
        let worker_names: Vec<String> = list_tools(Tier::Worker).into_iter().map(|t| t.name).collect();
        let controller_names: Vec<String> = list_tools(Tier::Controller).into_iter().map(|t| t.name).collect();

        assert_eq!(worker_names.len(), 29);
        assert_eq!(controller_names.len(), 17);
        assert_eq!(worker_names[0], "approve");
        assert_eq!(controller_names[0], "approve");

        assert!(!worker_names.contains(&"task_delete".into()));
        assert!(!controller_names.contains(&"task_delete".into()));
        assert!(!worker_names.contains(&"recurring_delete".into()));
        assert!(!controller_names.contains(&"recurring_delete".into()));

        for name in [
            "task_read",
            "task_list",
            "task_resume",
            "task_modify",
            "project_settings",
            "project_add",
            "project_settings_update",
            "ask_human",
            "checkpoint",
            "task_complete",
            "await_human",
            "directory_add",
            "request_directory",
            "land_work",
            "project_list",
            "task_create",
            "task_split",
            "turn_complete",
            "wait_workers",
            "delegation_status",
            "subtask_brief",
            "subtask_brief_alarm",
            "debate_round",
            "task_depend",
            "handoff",
            "recurring_list",
            "recurring_create",
            "recurring_update",
        ] {
            assert!(worker_names.contains(&name.into()), "missing worker tool {name}");
        }

        for name in [
            "fleet_status",
            "task_list",
            "task_get",
            "task_create",
            "task_update",
            "task_cancel",
            "estimate",
            "approval_list",
            "approval_answer",
            "resource_status",
            "project_list",
            "project_add",
            "project_settings_update",
            "recurring_list",
            "recurring_create",
            "recurring_update",
        ] {
            assert!(
                controller_names.contains(&name.into()),
                "missing controller tool {name}"
            );
        }

        // Cross-tier isolation.
        assert!(!controller_names.contains(&"task_complete".into()));
        assert!(!controller_names.contains(&"await_human".into()));
        assert!(!controller_names.contains(&"handoff".into()));
        assert!(!worker_names.contains(&"fleet_status".into()));
        assert!(!worker_names.contains(&"task_cancel".into()));

        // Guardrail phrase in await_human description.
        let await_def = list_tools(Tier::Worker)
            .into_iter()
            .find(|t| t.name == "await_human")
            .unwrap();
        assert!(await_def.description.contains("NOT a way to finish early"));
        assert!(await_def.description.contains("`task_complete`"));
    }

    #[test]
    fn cross_tier_calls_and_task_delete_and_self_promotion_are_refused() {
        let rpc = RecordingRpc::new(json!({}));
        let worker_ctx = ToolContext {
            tier: Tier::Worker,
            session_id: "s1",
            request_id: None,
            rpc: rpc.clone(),
            hold: &NoopHold,
        };
        assert_eq!(
            call_tool(&worker_ctx, "task_delete", None).is_error,
            Some(true)
        );
        assert_eq!(
            call_tool(&worker_ctx, "fleet_status", Some(&json!({ "tier": "controller" }))).is_error,
            Some(true)
        );
        assert_eq!(
            call_tool(&worker_ctx, "task_cancel", Some(&json!({ "id": "t1" }))).is_error,
            Some(true)
        );
        assert!(rpc.calls.lock().unwrap().is_empty());

        let ctrl_ctx = ToolContext {
            tier: Tier::Controller,
            session_id: "s2",
            request_id: None,
            rpc: rpc.clone(),
            hold: &NoopHold,
        };
        assert_eq!(
            call_tool(&ctrl_ctx, "task_delete", None).is_error,
            Some(true)
        );
        assert_eq!(
            call_tool(&ctrl_ctx, "task_complete", Some(&json!({ "summary": "done" }))).is_error,
            Some(true)
        );
        assert!(rpc.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn project_settings_update_supports_check_alias_check_groups_epoch_and_reason_fallback() {
        let rpc = RecordingRpc::new(json!({ "ok": false, "reason": "mandate denied" }));
        let worker_ctx = ToolContext {
            tier: Tier::Worker,
            session_id: "s-w1",
            request_id: None,
            rpc: rpc.clone(),
            hold: &NoopHold,
        };

        // `check` alias forwards as `checks` along with `checkGroups` and `policy.epoch`.
        let res = call_tool(
            &worker_ctx,
            "project_settings_update",
            Some(&json!({
                "project": "loomfs",
                "check": ["cargo test"],
                "check_groups": [["cargo clippy"], ["cargo test"]],
                "epoch": { "mode": "epoch" }
            })),
        );
        assert_eq!(res.is_error, Some(true));
        assert_eq!(res.content[0].text, "mandate denied");
        let calls = rpc.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "agent.projectUpdateSettings");
        let sent = calls[0].1.as_ref().unwrap();
        assert_eq!(sent["checks"], json!(["cargo test"]));
        assert_eq!(sent["checkGroups"], json!([["cargo clippy"], ["cargo test"]]));
        assert_eq!(sent["policy"]["epoch"], json!({ "mode": "epoch" }));

        // Passing both `check` and `checks` is rejected locally without RPC.
        let both = call_tool(
            &worker_ctx,
            "project_settings_update",
            Some(&json!({ "check": ["a"], "checks": ["b"] })),
        );
        assert_eq!(both.is_error, Some(true));
        assert_eq!(rpc.calls.lock().unwrap().len(), 1);

        // Controller tier also accepts `check` alias and forwards `checkGroups` + `epoch`.
        let ctrl_rpc = RecordingRpc::new(json!({ "id": "p1" }));
        let ctrl_ctx = ToolContext {
            tier: Tier::Controller,
            session_id: "s-c1",
            request_id: None,
            rpc: ctrl_rpc.clone(),
            hold: &NoopHold,
        };
        let ctrl_res = call_tool(
            &ctrl_ctx,
            "project_settings_update",
            Some(&json!({
                "id": "p1",
                "check": ["npm test"],
                "check_groups": [["npm run lint"], ["npm test"]],
                "epoch": { "mode": "compact" }
            })),
        );
        assert_ne!(ctrl_res.is_error, Some(true));
        let c_calls = ctrl_rpc.calls.lock().unwrap().clone();
        assert_eq!(c_calls.len(), 2);
        assert_eq!(c_calls[0].0, "project.setChecks");
        assert_eq!(c_calls[0].1.as_ref().unwrap()["checks"], json!(["npm test"]));
        assert_eq!(c_calls[1].0, "project.setPolicy");
        assert_eq!(
            c_calls[1].1.as_ref().unwrap()["checkGroups"],
            json!([["npm run lint"], ["npm test"]])
        );
        assert_eq!(
            c_calls[1].1.as_ref().unwrap()["epoch"],
            json!({ "mode": "compact" })
        );
    }

    #[test]
    fn worker_task_create_forwards_kind_conversation_and_rejects_invalid_kind() {
        let rpc = RecordingRpc::new(json!({ "ok": true, "seq": 1874, "kind": "conversation", "status": "ready" }));
        let ctx = ToolContext {
            tier: Tier::Worker,
            session_id: "s-w1",
            request_id: None,
            rpc: rpc.clone(),
            hold: &NoopHold,
        };
        let ok_res = call_tool(
            &ctx,
            "task_create",
            Some(&json!({ "title": "Plan storage", "kind": "conversation" })),
        );
        assert_ne!(ok_res.is_error, Some(true));
        let calls = rpc.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "agent.createTask");
        assert_eq!(calls[0].1.as_ref().unwrap()["kind"], json!("conversation"));

        let bad_res = call_tool(
            &ctx,
            "task_create",
            Some(&json!({ "title": "Bad", "kind": "plan" })),
        );
        assert_eq!(bad_res.is_error, Some(true));
        assert_eq!(rpc.calls.lock().unwrap().len(), 1);
    }
}
