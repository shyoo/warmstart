//! `antigravity-cli` — Google's Antigravity CLI (`agy`). Mirrors `src/daemon/adapters/antigravity-cli.ts`.

use serde_json::{json, Map, Value};

use super::{s, strings};
use crate::capabilities::*;
use crate::registry::Adapter;
use crate::spawn::{finish_plan, path_arg, InlineImage, PlanContext, SpawnPlan, SpawnRequest};
use crate::spec::{AdapterInfo, AdapterLogin, AdapterPolicy, HeadlessAuthority, WrapUpProtocol};
use crate::stream::*;
use crate::AdapterError;

const M: &str = "2026-08-27";
const NOTE: &str = "agy 1.1.21 on Windows";

pub struct AntigravityCli {
    info: AdapterInfo,
}

impl AntigravityCli {
    pub fn new() -> Self {
        let capabilities = AdapterCapabilities {
            transports: Verified::measured(vec![Transport::Pty, Transport::Stream], M, NOTE),
            permission_modes: Verified::measured(
                strings(&["default", "accept-edits", "plan", "dangerously-skip-permissions"]),
                M,
                "agy --help: --mode accept-edits|plan; --dangerously-skip-permissions",
            ),
            read_only_permission_mode: Verified::measured(Some("plan".into()), M, NOTE),
            classifier_backed_auto: Verified::measured(false, M, "no classifier-backed auto mode"),
            approval_channel: Verified::measured(ApprovalChannel::SettingsRules, M, NOTE),
            manual_compact: Verified::measured(true, "2026-11-23", "agy 1.5.10: --print=/compact checkpoints in place"),
            compact_transport: Verified::measured(
                CompactTransport::Print,
                "2026-11-23",
                "stream-json stdin sends /compact to the model as text; --print=/compact with stream-json input exits 2",
            ),
            resume_session: Verified::measured(true, M, "--conversation <uuid>; --continue picks the latest and is never used"),
            fork_session: Verified::unverified(false, "no fork flag measured"),
            native_worktree: Verified::measured(false, M, NOTE),
            image_input: Verified::measured(
                ImageInput::None,
                "2026-08-31",
                "agy 1.1.22 fails the whole turn on an image block",
            ),
            mcp: Verified::measured(false, M, "agy mcp add is global; a per-session identity cannot be passed"),
            agent_cli: Verified::measured(true, "2026-10-17", "agy 1.4.0: shim on parent PATH, env and loopback HTTP reached"),
            selectable_effort: Verified::measured(true, "2026-11-12", "agy 1.5.7: --effort low|medium|high|xhigh|max"),
            custom_orchestrator: Verified::measured(
                true,
                "2026-11-26",
                "agy 1.5.18: --model gemini-pro-orchestrator --settings '{\"orchestrator\":{...}}'",
            ),
            quota_probe: Verified::measured(QuotaProbe::Cli, M, "/usage in the TUI is free"),
            spend_probe: Verified::measured(SpendProbe::None, "2026-09-04", "/credits reports no numeric balance"),
            stream_prompts: Verified::measured(StreamPrompts::Conversation, M, NOTE),
            prompt_during_turn: Verified::measured(PromptDuringTurn::Queued, "2026-10-10", "agy 1.3.3 (t1039)"),
            output_framing: Verified::measured(OutputFraming::Delta, M, "step_update text_delta fragments"),
            streams_partial_output: Verified::measured(false, M, "already a delta stream; nothing to turn on"),
            mints_session_id: Verified::measured(false, M, "no --session-id flag"),
            metering: Verified::measured(Metering::Stream, "2026-08-25", "usage in step_update and result"),
            max_accounts: Verified::measured(Some(1), M, "credential in the OS keyring; no isolation variable"),
        };
        let policy = AdapterPolicy {
            // Headless print mode has no prompt: accept-edits auto-denies and cancels turns.
            default_permission_mode: "dangerously-skip-permissions".into(),
            headless_permission_mode: None,
            bypass_permission_mode: None,
            headless_authority: HeadlessAuthority::FullUser,
            interrupt_sequence: "\x1b".into(),
            cost_model_id: "google.antigravity.2026-08".into(),
            wrap_up_protocol: WrapUpProtocol::Handoff,
            needs_explicit_budget: true,
            default_model: Some("gemini-4-hydrogen".into()),
            default_effort: Some("high".into()),
        };
        Self {
            info: AdapterInfo {
                id: "antigravity-cli".into(),
                label: "Antigravity CLI".into(),
                command: "agy".into(),
                isolation_env_var: None,
                capabilities,
                policy,
                verification: Verification::measured(
                    M,
                    "agy 1.1.21 on Windows. ⛔ `-p` takes the prompt as its value (a string flag), so a bare `-p` \
                     swallowed the next token and every dispatch exited 2; print mode is `--print=`.",
                ),
                login: AdapterLogin::External {
                    reason: "Antigravity has no CLI login. Sign in once with the Antigravity app on this machine; \
                             the credential goes to the OS keyring and `agy` reads it from there. That is also why \
                             one machine holds one account.".into(),
                },
                trust_prompt_markers: strings(&["do you trust the contents of this project", "yes, i trust this folder"]),
                headless_markers: strings(&["-p", "--print=", "--prompt="]),
            },
        }
    }
}

impl Default for AntigravityCli {
    fn default() -> Self {
        Self::new()
    }
}

fn json_str(v: &str) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| format!("\"{v}\""))
}

/// True when `id` names a custom orchestrator preset (`orchestrator:<slug>`) or built-in
/// orchestrator slug (`gemini-pro-orchestrator*`). Mirrors `warmstart_core::orchestrator`.
fn is_orchestrator_model_id(id: Option<&str>) -> bool {
    let Some(s) = id else {
        return false;
    };
    if s.starts_with("orchestrator:") && s.len() > "orchestrator:".len() {
        return true;
    }
    let lower = s.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let needle = b"orchestrator";
    let mut start = 0;
    while let Some(pos) = lower[start..].find("orchestrator") {
        let idx = start + pos;
        let left_ok = idx == 0 || bytes[idx - 1] == b'-';
        let end = idx + needle.len();
        let right_ok = end == bytes.len() || bytes[end] == b'-';
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

impl Adapter for AntigravityCli {
    fn info(&self) -> &AdapterInfo {
        &self.info
    }

    fn build_plan(&self, req: &SpawnRequest, ctx: &PlanContext) -> Result<SpawnPlan, AdapterError> {
        let launch = ctx.launchable(&self.info.command)?;
        let mut env = ctx.scrubbed_env();
        for k in ["GEMINI_API_KEY", "GOOGLE_API_KEY", "GOOGLE_GEMINI_BASE_URL"] {
            env.remove(k);
        }
        // ⚠️ `true`, not `1`: measured 2026-11-16, `1` is not accepted and the updater still ran.
        env.insert("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "true".into());

        if let Some(argv) = &req.argv {
            return Ok(finish_plan(launch, argv.clone(), env, req.transport));
        }
        if req.compact && req.resume_from.is_none() {
            return Err(AdapterError::Message(
                "antigravity-cli compact spawn requires a vendor conversation id to resume".into(),
            ));
        }

        let mut args: Vec<String> = Vec::new();
        // ⛔ Bind the workspace on every spawn, resume included: cwd is not a boundary to this CLI.
        args.extend([s("--add-dir"), path_arg(&req.cwd)]);
        for d in req.granted_dirs() {
            args.extend([s("--add-dir"), path_arg(&d)]);
        }
        if let Some(id) = &req.resume_from {
            args.extend([s("--conversation"), id.clone()]);
        }
        if let Some(p) = &req.orchestrator_preset {
            let role = |model: &str, effort: &Option<String>| match effort {
                Some(e) => format!("{model}-{e}"),
                None => model.to_string(),
            };
            let planner = role(&p.planner_model, &p.planner_effort);
            let executor = role(&p.executor_model, &p.executor_effort);
            // Key order matters to a reader comparing against the measured argv: planner first.
            let settings = format!("{{\"orchestrator\":{{\"planner\":{},\"executor\":{}}}}}", json_str(&planner), json_str(&executor));
            args.extend([s("--model"), s("gemini-pro-orchestrator"), s("--settings"), settings]);
        } else {
            if let Some(model) = &req.model {
                args.extend([s("--model"), model.clone()]);
            }
            if let Some(effort) = &req.effort {
                if !is_orchestrator_model_id(req.model.as_deref()) {
                    args.extend([s("--effort"), effort.clone()]);
                }
            }
        }
        let mode = req
            .permission_mode
            .clone()
            .unwrap_or_else(|| self.info.policy.default_permission_mode.clone());
        match mode.as_str() {
            "dangerously-skip-permissions" => args.push(s("--dangerously-skip-permissions")),
            "accept-edits" | "plan" => args.extend([s("--mode"), mode.clone()]),
            _ => {}
        }
        // `mcp_config` is deliberately ignored: registration is global (`mcp: false`).
        if req.compact {
            args.extend(strings(&["--print-timeout", "24h", "--print=/compact", "--output-format", "stream-json"]));
        } else if req.transport == Transport::Stream {
            // ⛔ `--print=` as one token: `-p` is a string flag here, and an empty argv entry can vanish
            // in quoting. The default 5m print timeout aborts long work, hence 24h.
            args.extend(strings(&[
                "--print-timeout",
                "24h",
                "--print=",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
            ]));
        }
        let transport = if req.compact { Transport::Stream } else { req.transport };
        Ok(finish_plan(launch, args, env, transport))
    }

    fn stream_decoder(&self, _opts: DecodeOptions) -> Box<dyn StreamDecoder> {
        Box::new(AgyDecoder::default())
    }

    /// `{"event":"user",...}` — not Claude Code's `type` key. Images are never sent (`imageInput: none`).
    fn encode_stream_prompt(&self, text: &str, _images: &[InlineImage]) -> String {
        json!({ "event": "user", "message": { "role": "user", "content": [{ "type": "text", "text": text }] } }).to_string()
    }
}

#[derive(Default)]
struct AgyDecoder {
    /// Did this turn end with a completed `agent_response`/`finish` step? (t1349 ← t1338)
    last_step_completed_response: bool,
}

fn read_usage(u: &Map<String, Value>) -> StreamUsage {
    StreamUsage {
        input: num(u.get("input_tokens")),
        output: num(u.get("output_tokens")),
        thinking: num(u.get("thinking_tokens")),
        cache_read: num(u.get("cache_read_tokens")),
        // Not reported by this CLI; zero means "not measured".
        cache_write: 0,
    }
}

fn format_tool_activity(step: &Map<String, Value>) -> Option<String> {
    let tool_name = str_of(step, "tool_name").unwrap_or("");
    let params = obj(step, "tool_info")
        .and_then(|i| obj(i, "parameters"))
        .or_else(|| obj(step, "parameters"))
        .or_else(|| obj(step, "tool_input"))
        .or_else(|| obj(step, "args"));
    let named = |fallback: &str| if tool_name.is_empty() { fallback.to_string() } else { tool_name.to_string() };
    let summary = params.and_then(|p| {
        if let Some(action) = nonblank(p, "toolAction") {
            let extra = nonblank(p, "toolSummary").map(|s| format!(" \u{2014} {s}")).unwrap_or_default();
            return Some(format!("[Tool: {action}{extra}]"));
        }
        if let Some(c) = nonblank(p, "CommandLine").or_else(|| nonblank(p, "command")) {
            return Some(format!("[run: {c}]"));
        }
        if let Some(f) = nonblank(p, "TargetFile").or_else(|| nonblank(p, "AbsolutePath")).or_else(|| nonblank(p, "path")) {
            return Some(format!("[{}: {f}]", named("file")));
        }
        if let Some(q) = nonblank(p, "Query") {
            return Some(format!("[search: \"{q}\"]"));
        }
        if let Some(q) = nonblank(p, "Pattern") {
            return Some(format!("[find: \"{q}\"]"));
        }
        if let Some(d) = nonblank(p, "DirectoryPath") {
            return Some(format!("[list: {d}]"));
        }
        if let Some(u) = nonblank(p, "Url") {
            return Some(format!("[fetch: {u}]"));
        }
        nonblank(p, "Description").map(|d| format!("[{}: {d}]", named("tool")))
    });
    summary.or_else(|| (!tool_name.is_empty()).then(|| format!("[Tool: {tool_name}]")))
}

impl StreamDecoder for AgyDecoder {
    fn decode(&mut self, r: &Map<String, Value>) -> Vec<StreamEvent> {
        let event = str_of(r, "event").unwrap_or("");
        match event {
            "init" => {
                self.last_step_completed_response = false;
                vec![StreamEvent::Init {
                    session_id: str_of(r, "conversation_id").map(Into::into),
                    model: None,
                    permission_mode: obj(r, "init").and_then(|i| str_of(i, "permission_mode")).map(Into::into),
                }]
            }
            "step_update" => {
                let Some(step) = obj(r, "step_update") else { return vec![StreamEvent::other("step_update")] };
                let step_type = str_of(step, "step_type").unwrap_or("");
                let state = str_of(step, "state").unwrap_or("");
                if matches!(step_type, "agent_response" | "finish") && state == "DONE" {
                    self.last_step_completed_response = true;
                } else if matches!(step_type, "agent_response" | "finish" | "tool" | "subagent" | "error_message")
                    || state == "ERROR"
                {
                    self.last_step_completed_response = false;
                }
                let mut events = Vec::new();
                let text = ["text_delta", "text", "thought_delta", "thought"]
                    .iter()
                    .find_map(|k| str_of(step, k).filter(|t| !t.is_empty()));
                if let Some(t) = text {
                    events.push(StreamEvent::text(t));
                } else if step_type == "tool" && state == "ACTIVE" {
                    if let Some(summary) = format_tool_activity(step) {
                        events.push(StreamEvent::ToolUse { name: str_of(step, "tool_name").unwrap_or("").into(), summary, detail: None });
                    }
                }
                let usage = obj(step, "usage").map(read_usage);
                if let Some(u) = usage {
                    events.push(StreamEvent::Usage { usage: u, r#final: false });
                }
                if step_type == "checkpoint" && state == "DONE" {
                    let duration_ms = step
                        .get("duration_seconds")
                        .and_then(Value::as_f64)
                        .filter(|f| f.is_finite())
                        .map(|f| (f * 1000.0).round() as u64);
                    let pre = usage.map(|u| u.input + u.cache_read).unwrap_or(0);
                    events.push(StreamEvent::Compact { pre_tokens: (pre > 0).then_some(pre), duration_ms, trigger: None });
                }
                one_or_many(events, "step_update")
            }
            "result" => {
                let empty = Map::new();
                let result = obj(r, "result").unwrap_or(&empty);
                let raw_status = str_of(result, "status").or_else(|| str_of(r, "status")).unwrap_or("UNKNOWN");
                // ⛔ A historical trajectory error poisons later results; a turn that finished with a
                // completed response this turn is a success whatever the stale status says.
                let completed_this_turn = self.last_step_completed_response && nonblank(result, "response").is_some();
                self.last_step_completed_response = false;
                let status = if raw_status == "ERROR" && completed_this_turn { "SUCCESS" } else { raw_status };
                let success = status == "SUCCESS";
                let text = if !success && nonblank(result, "error").is_some() {
                    // On a failed turn the error outranks the narrated response (t527).
                    str_of(result, "error")
                } else {
                    ["response", "text", "summary", "content", "output", "error"]
                        .iter()
                        .find_map(|k| str_of(result, k).filter(|v| !v.trim().is_empty()))
                        .or_else(|| {
                            ["response", "result", "error"].iter().find_map(|k| str_of(r, k).filter(|v| !v.trim().is_empty()))
                        })
                };
                let finished = StreamEvent::Result {
                    text: text.map(Into::into),
                    cost_usd: None,
                    is_error: !success,
                    terminal_reason: Some(status.to_string()),
                };
                // ⚠️ Cumulative over the conversation, emitted verbatim; streamusage sums the turn.
                match obj(result, "usage").or_else(|| obj(r, "usage")) {
                    Some(u) => vec![StreamEvent::Usage { usage: read_usage(u), r#final: true }, finished],
                    None => vec![finished],
                }
            }
            "" => Vec::new(),
            other => vec![StreamEvent::other(other)],
        }
    }
}
