//! `claude-code` — Anthropic's Claude Code CLI. Mirrors `src/daemon/adapters/claude-code.ts`.

use serde_json::{json, Map, Value};
use warmstart_protocol::QuotaWindow;

use crate::capabilities::*;
use super::{s, strings};
use crate::registry::Adapter;
use crate::spawn::{base64_encode, finish_plan, path_arg, push_unique, InlineImage, PlanContext, SpawnPlan, SpawnRequest};
use crate::spec::{AdapterInfo, AdapterLogin, AdapterPolicy, HeadlessAuthority, UsageRefresh, WrapUpProtocol};
use crate::stream::*;
use crate::AdapterError;

const M: &str = "2026-08-25";
const BASE_NOTE: &str = "Claude Code 2.1.223, M1-M4";

pub struct ClaudeCode {
    info: AdapterInfo,
}

impl ClaudeCode {
    pub fn new() -> Self {
        let capabilities = AdapterCapabilities {
            transports: Verified::measured(vec![Transport::Pty, Transport::Stream], M, BASE_NOTE),
            permission_modes: Verified::measured(
                strings(&["default", "manual", "acceptEdits", "plan", "auto", "dontAsk", "bypassPermissions"]),
                M,
                BASE_NOTE,
            ),
            read_only_permission_mode: Verified::measured(Some("plan".into()), M, BASE_NOTE),
            classifier_backed_auto: Verified::measured(true, M, "auto mode's classifier, interactive sessions only"),
            approval_channel: Verified::measured(
                ApprovalChannel::PermissionPromptTool,
                M,
                "--permission-prompt-tool on the stream transport",
            ),
            manual_compact: Verified::measured(true, M, "/compact down stream-json stdin"),
            compact_transport: Verified::measured(CompactTransport::Stream, M, BASE_NOTE),
            autocompact_ceiling: Verified::documented(
                true,
                "2026-12-28",
                "claude --help documents --autocompact <auto|tokens> (100k-1M)",
            ),
            resume_session: Verified::measured(true, M, "--resume <id> reuses the original session id"),
            fork_session: Verified::measured(
                true,
                "2026-09-13",
                "2.1.270: --resume <old> --fork-session --session-id <new> honoured the minted id",
            ),
            native_worktree: Verified::measured(true, M, BASE_NOTE),
            image_input: Verified::measured(ImageInput::Inline, "2026-08-31", "2.1.251: base64 image block, read back in order"),
            mcp: Verified::measured(true, M, "--mcp-config per session"),
            agent_cli: Verified::measured(false, M, "not needed: the same tools arrive over MCP"),
            selectable_effort: Verified::measured(
                true,
                "2026-08-29",
                "2.1.250: --effort low came back as effort:\"low\" on the transcript",
            ),
            custom_orchestrator: Verified::unverified(false, "no such feature"),
            quota_probe: Verified::measured(QuotaProbe::Cli, "2026-08-27", "/usage in a PTY refreshes .claude.json for free"),
            spend_probe: Verified::measured(SpendProbe::ConfigCache, "2026-09-07", "cachedUsageUtilization.utilization.spend"),
            stream_prompts: Verified::measured(StreamPrompts::Conversation, M, BASE_NOTE),
            prompt_during_turn: Verified::unverified(PromptDuringTurn::Unmeasured, "nobody has watched"),
            output_framing: Verified::measured(OutputFraming::Message, M, "one assistant record per message"),
            streams_partial_output: Verified::measured(
                true,
                "2026-09-13",
                "2.1.270: --include-partial-messages yields content_block_delta text_delta",
            ),
            mints_session_id: Verified::measured(true, M, "--session-id takes a uuid we choose"),
            metering: Verified::measured(Metering::Transcript, M, "JSONL transcript, usage.iterations[]"),
            max_accounts: Verified::measured(None, M, "CLAUDE_CONFIG_DIR per account"),
        };
        let policy = AdapterPolicy {
            default_permission_mode: "auto".into(),
            // Measured 2026-09-06 on 2.1.263: `auto` under -p silently runs `default`.
            headless_permission_mode: Some("bypassPermissions".into()),
            bypass_permission_mode: None,
            headless_authority: HeadlessAuthority::FullUser,
            interrupt_sequence: "\x1b".into(),
            cost_model_id: "anthropic.subscription.2026-08".into(),
            wrap_up_protocol: WrapUpProtocol::Compact,
            needs_explicit_budget: true,
            default_model: None,
            default_effort: None,
        };
        Self {
            info: AdapterInfo {
                id: "claude-code".into(),
                label: "Claude Code".into(),
                command: "claude".into(),
                isolation_env_var: Some("CLAUDE_CONFIG_DIR".into()),
                capabilities,
                policy,
                verification: Verification::measured(
                    M,
                    "Every capability here was exercised against Claude Code 2.1.223 during M1-M4. `claude -p \
                     /usage` spends a real turn, `--print` will not start under a PTY, and `auth status` exits 1 \
                     while printing valid JSON.",
                ),
                login: AdapterLogin::Cli {
                    argv: strings(&["auth", "login"]),
                },
                usage_refresh: Some(UsageRefresh {
                    command: "/usage".into(),
                    ready_ms: 12_000,
                    settle_ms: 16_000,
                    answer: None,
                    cols: None,
                    rows: None,
                    submit_delay_ms: None,
                }),
                trust_prompt_markers: strings(&[
                    "do you trust the files in this folder",
                    "yes, i trust this folder",
                    "is this a project you trust",
                ]),
                headless_markers: strings(&["-p", "--print"]),
            },
        }
    }
}

impl Default for ClaudeCode {
    fn default() -> Self {
        Self::new()
    }
}

impl Adapter for ClaudeCode {
    fn info(&self) -> &AdapterInfo {
        &self.info
    }

    fn install_hint(&self) -> Option<&'static str> {
        Some("Run: npm install -g @anthropic-ai/claude-code")
    }

    fn first_run(&self) -> Option<crate::spec::AdapterFirstRun> {
        Some(crate::spec::AdapterFirstRun {
            argv: Vec::new(),
            completed_key: "hasCompletedOnboarding".into(),
            reason: "This account is signed in, but the CLI has not finished its first-run \
                     questions in this worker's own directory: a theme, a login method, and \
                     whether it trusts the folder the session opened in. They only appear in a \
                     real terminal, only a person can answer them, and until they are answered the \
                     CLI swallows anything typed at it — which is why a quota probe reports \
                     nothing while scheduled work carries on fine."
                .into(),
        })
    }

    fn build_plan(&self, req: &SpawnRequest, ctx: &PlanContext) -> Result<SpawnPlan, AdapterError> {
        let launch = ctx.launchable(&self.info.command)?;
        let mut env = ctx.scrubbed_env();
        // The isolation root is the only credential honoured; key variables are already scrubbed
        // by prefix (`ANTHROPIC_*`, `CLAUDE*`), and removed again explicitly for clarity.
        for k in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN"] {
            env.remove(k);
        }
        env.insert("CLAUDE_CONFIG_DIR".into(), path_arg(&req.isolation_root));

        if let Some(argv) = &req.argv {
            return Ok(finish_plan(launch, argv.clone(), env, req.transport));
        }

        let mode = req
            .permission_mode
            .clone()
            .unwrap_or_else(|| self.info.policy.default_permission_mode.clone());
        let mut args: Vec<String> = Vec::new();
        if let Some(fork) = &req.fork_from {
            args.extend([s("--resume"), fork.clone(), s("--fork-session"), s("--session-id"), req.session_id.clone()]);
        } else if let Some(resume) = &req.resume_from {
            // ⚠️ --session-id beside --resume would ask for two ids at once.
            args.extend([s("--resume"), resume.clone()]);
        } else {
            args.extend([s("--session-id"), req.session_id.clone()]);
        }
        // ⛔ Passed explicitly every time: `auto` is the built-in start mode only in some terminals.
        args.extend([s("--permission-mode"), mode]);
        if let Some(model) = &req.model {
            args.extend([s("--model"), model.clone()]);
        }
        if let Some(effort) = &req.effort {
            args.extend([s("--effort"), effort.clone()]);
        }
        let mut granted = Vec::new();
        for d in req.workspace_grants.iter().cloned().chain(req.granted_dirs()) {
            push_unique(&mut granted, d);
        }
        for d in &granted {
            args.extend([s("--add-dir"), path_arg(d)]);
        }
        if let Some(mcp) = &req.mcp_config {
            args.extend([s("--mcp-config"), path_arg(mcp)]);
            if req.transport == Transport::Stream {
                if let Some(tool) = &req.approve_tool {
                    args.extend([s("--permission-prompt-tool"), tool.clone()]);
                }
            }
        }
        if req.transport == Transport::Stream {
            // `-p` is `--print` here (a boolean); on agy it is a string flag and on codex `--profile`.
            args.extend(strings(&["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"]));
            if req.partial_messages {
                args.push(s("--include-partial-messages"));
            }
            if let Some(tokens) = req.autocompact_ceiling_tokens {
                let clamped = tokens.clamp(100_000, 1_000_000);
                let val = if clamped >= 1_000_000 {
                    s("1M")
                } else {
                    format!("{}k", clamped / 1_000)
                };
                args.extend([s("--autocompact"), val]);
            }
        }
        Ok(finish_plan(launch, args, env, req.transport))
    }

    fn stream_decoder(&self, opts: DecodeOptions) -> Box<dyn StreamDecoder> {
        Box::new(ClaudeDecoder { opts })
    }

    fn encode_stream_prompt(&self, text: &str, images: &[InlineImage]) -> String {
        // Images before the text: the order measured and documented.
        let mut content: Vec<Value> = images
            .iter()
            .map(|img| {
                json!({
                    "type": "image",
                    "source": { "type": "base64", "media_type": img.media_type, "data": base64_encode(&img.bytes) }
                })
            })
            .collect();
        content.push(json!({ "type": "text", "text": text }));
        json!({ "type": "user", "message": { "role": "user", "content": content } }).to_string()
    }

    fn encode_stream_interrupt(&self, request_id: &str) -> Option<String> {
        Some(json!({ "type": "control_request", "request_id": request_id, "request": { "subtype": "interrupt" } }).to_string())
    }

    fn is_stream_interrupt_result(&self, terminal_reason: Option<&str>) -> bool {
        matches!(terminal_reason, Some("aborted_tools") | Some("aborted_streaming"))
    }
}

struct ClaudeDecoder {
    opts: DecodeOptions,
}

/// `{five_hour: {utilization: 0.12, resetsAt: <s>}}` → windows. `utilization` is a fraction.
fn unified_windows(v: Option<&Value>) -> Vec<QuotaWindow> {
    let Some(rec) = v.and_then(Value::as_object) else { return Vec::new() };
    let mut out = Vec::new();
    for (key, raw) in rec {
        let (id, label) = match key.as_str() {
            "five_hour" => ("session", "Claude 5h"),
            "seven_day" => ("weekly_all", "Claude 7d"),
            "seven_day_opus" => ("weekly_opus", "Claude 7d Opus"),
            _ => continue,
        };
        let Some(w) = raw.as_object() else { continue };
        let Some(u) = w.get("utilization").and_then(Value::as_f64) else { continue };
        out.push(QuotaWindow {
            id: id.into(),
            label: label.into(),
            percent: (u * 100.0).clamp(0.0, 100.0),
            resets_at: w.get("resetsAt").and_then(Value::as_f64).map(|s| (s * 1000.0) as i64),
            group: None,
            duration_ms: None,
        });
    }
    out
}

fn describe_tool(name: &str, input: &Map<String, Value>) -> StreamEvent {
    let tool = |summary: String, detail: Option<&str>| StreamEvent::ToolUse {
        name: name.to_string(),
        summary,
        detail: detail.map(str::to_string),
    };
    if let Some(cmd) = nonblank(input, "command") {
        return tool(tool_line("run", Some(cmd)), Some(cmd));
    }
    if let Some(path) = nonblank(input, "file_path").or_else(|| nonblank(input, "notebook_path")).or_else(|| nonblank(input, "path")) {
        return tool(tool_line("Tool", Some(&format!("{name} {path}"))), Some(path));
    }
    if let Some(pattern) = nonblank(input, "pattern") {
        return tool(tool_line("search", Some(pattern)), nonblank(input, "path"));
    }
    if let Some(url) = nonblank(input, "url") {
        return tool(tool_line("fetch", Some(url)), Some(url));
    }
    if let Some(q) = nonblank(input, "query") {
        return tool(tool_line("search", Some(q)), None);
    }
    let desc = nonblank(input, "description").or_else(|| nonblank(input, "prompt"));
    let label = match desc {
        Some(d) => format!("{name} \u{2014} {d}"),
        None => name.to_string(),
    };
    tool(tool_line("Tool", Some(&label)), desc)
}

impl StreamDecoder for ClaudeDecoder {
    fn decode(&mut self, r: &Map<String, Value>) -> Vec<StreamEvent> {
        let t = str_of(r, "type").unwrap_or("");
        let subtype = str_of(r, "subtype");
        match (t, subtype) {
            ("rate_limit_event", _) => {
                let Some(info) = obj(r, "rate_limit_info") else { return Vec::new() };
                let windows = unified_windows(info.get("unifiedWindows"));
                vec![StreamEvent::RateLimit {
                    info: RateLimitInfo {
                        status: str_of(info, "status").unwrap_or("unknown").into(),
                        resets_at: info.get("resetsAt").and_then(Value::as_f64).map(|s| (s * 1000.0) as i64),
                        rate_limit_type: str_of(info, "rateLimitType").unwrap_or("unknown").into(),
                        overage_status: str_of(info, "overageStatus").map(Into::into),
                        is_using_overage: info.get("isUsingOverage").and_then(Value::as_bool),
                        overage_resets_at: info.get("overageResetsAt").and_then(Value::as_f64).map(|s| (s * 1000.0) as i64),
                        windows: if windows.is_empty() { None } else { Some(windows) },
                    },
                }]
            }
            ("system", Some("thinking_tokens")) => {
                let tokens = num(r.get("estimated_tokens"));
                let delta = num(r.get("estimated_tokens_delta"));
                vec![StreamEvent::Thinking { tokens, start: tokens > 0 && tokens == delta }]
            }
            ("stream_event", _) => {
                let event = obj(r, "event");
                if event.and_then(|e| str_of(e, "type")) != Some("content_block_delta") {
                    return vec![StreamEvent::other(t)];
                }
                let delta = event.and_then(|e| obj(e, "delta"));
                match delta.and_then(|d| str_of(d, "type")) {
                    Some("text_delta") => match delta.and_then(|d| str_of(d, "text")).filter(|s| !s.is_empty()) {
                        Some(text) => vec![StreamEvent::AssistantDelta { text: text.into() }],
                        None => vec![StreamEvent::other(t)],
                    },
                    Some("thinking_delta") => vec![StreamEvent::Thinking {
                        tokens: num(delta.and_then(|d| d.get("estimated_tokens"))),
                        start: false,
                    }],
                    _ => vec![StreamEvent::other(t)],
                }
            }
            ("result", _) => vec![StreamEvent::Result {
                text: str_of(r, "result").map(Into::into),
                cost_usd: r.get("total_cost_usd").and_then(Value::as_f64),
                // ⛔ The vendor's own verdict. An errored turn carries vendor JSON where the answer goes.
                is_error: r.get("is_error").and_then(Value::as_bool) == Some(true),
                terminal_reason: str_of(r, "terminal_reason").map(Into::into),
            }],
            ("assistant", _) => {
                let mut events = Vec::new();
                let text = text_blocks(r.get("message"));
                if !text.is_empty() {
                    events.push(StreamEvent::AssistantText { text, streamed: self.opts.partial_messages });
                }
                for (name, input) in tool_blocks(r.get("message")) {
                    events.push(describe_tool(&name, &input));
                }
                one_or_many(events, t)
            }
            ("system", Some("post_turn_summary")) => vec![StreamEvent::TurnStatus {
                category: str_of(r, "status_category").unwrap_or("unknown").into(),
                // Untrimmed, as the vendor wrote it, but blank counts as absent.
                detail: str_of(r, "status_detail").filter(|s| !s.trim().is_empty()).map(Into::into),
                needs_action: str_of(r, "needs_action").filter(|s| !s.trim().is_empty()).map(Into::into),
            }],
            ("system", Some("background_tasks_changed")) if r.get("tasks").is_some_and(Value::is_array) => {
                let tasks = r["tasks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_object)
                    .filter_map(|t| {
                        Some(BackgroundTask {
                            id: str_of(t, "task_id")?.to_string(),
                            description: str_of(t, "description").map(Into::into),
                        })
                    })
                    .collect();
                vec![StreamEvent::BackgroundTasks { tasks }]
            }
            ("system", Some("init")) => vec![StreamEvent::Init {
                session_id: str_of(r, "session_id").map(Into::into),
                model: str_of(r, "model").map(Into::into),
                permission_mode: str_of(r, "permissionMode").map(Into::into),
            }],
            ("", _) => Vec::new(),
            _ => vec![StreamEvent::other(t)],
        }
    }
}
