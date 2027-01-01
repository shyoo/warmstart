//! `openai-compatible` — OpenAI's Codex CLI. Mirrors `src/daemon/adapters/openai-compatible.ts`.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::{s, strings};
use crate::capabilities::*;
use crate::registry::{Adapter, SessionContextReading};
use crate::spawn::{finish_plan, path_arg, push_unique, InlineImage, PlanContext, SpawnPlan, SpawnRequest};
use crate::spec::{AdapterInfo, AdapterLogin, AdapterPolicy, HeadlessAuthority, WrapUpProtocol};
use crate::stream::*;
use crate::AdapterError;

const M: &str = "2026-08-29";
const NOTE: &str = "codex-cli 0.151.0 on Windows";

pub struct OpenAiCompatible {
    info: AdapterInfo,
}

impl OpenAiCompatible {
    pub fn new() -> Self {
        let capabilities = AdapterCapabilities {
            transports: Verified::measured(vec![Transport::Pty, Transport::Stream], M, NOTE),
            // Sandbox policies, not approval policies: `exec` has no approval prompt.
            permission_modes: Verified::measured(
                strings(&["read-only", "workspace-write", "danger-full-access", "dangerously-bypass-approvals-and-sandbox"]),
                M,
                "codex exec --help",
            ),
            read_only_permission_mode: Verified::measured(Some("read-only".into()), M, NOTE),
            classifier_backed_auto: Verified::measured(false, M, "no classifier"),
            approval_channel: Verified::measured(ApprovalChannel::SettingsRules, M, NOTE),
            manual_compact: Verified::unverified(false, "headless compaction undocumented; conservative"),
            compact_transport: Verified::unverified(CompactTransport::Stream, "no manual compaction"),
            autocompact_ceiling: Verified::unverified(false, "no vendor auto-compact ceiling flag declared"),
            resume_session: Verified::measured(
                true,
                "2026-09-02",
                "`codex exec ... resume <id> -` reached thread/resume; same-thread_id echo still unmeasured",
            ),
            fork_session: Verified::documented(true, "2026-09-13", "declared in v0.3.18 adapter"),
            native_worktree: Verified::measured(false, M, NOTE),
            image_input: Verified::measured(ImageInput::SpawnFlag, "2026-08-31", "-i/--image on exec, initial prompt only"),
            mcp: Verified::measured(true, "2026-09-22", "-c mcp_servers.<name>.* overrides per invocation"),
            agent_cli: Verified::measured(false, "2026-09-22", "not needed: tools arrive over MCP"),
            selectable_effort: Verified::measured(
                true,
                "2026-09-15",
                "-c model_reasoning_effort=high echoed in rollout turn_context",
            ),
            custom_orchestrator: Verified::unverified(false, "no such feature"),
            quota_probe: Verified::measured(QuotaProbe::Cli, M, "rate_limits written into every rollout"),
            spend_probe: Verified::measured(SpendProbe::ConfigCache, M, "credits beside rate_limits in rollouts"),
            stream_prompts: Verified::measured(StreamPrompts::Once, M, "exec reads stdin to EOF"),
            prompt_during_turn: Verified::unverified(PromptDuringTurn::Unmeasured, "nobody has watched"),
            output_framing: Verified::measured(OutputFraming::Message, M, "item.completed agent_message"),
            streams_partial_output: Verified::unverified(false, "no partial flag measured on exec --json"),
            mints_session_id: Verified::measured(false, M, "the thread id is codex's to create"),
            metering: Verified::measured(Metering::Stream, M, "turn.completed carries cache reads and writes"),
            max_accounts: Verified::measured(None, M, "CODEX_HOME per account"),
        };
        let policy = AdapterPolicy {
            default_permission_mode: "workspace-write".into(),
            headless_permission_mode: None,
            bypass_permission_mode: Some("dangerously-bypass-approvals-and-sandbox".into()),
            headless_authority: HeadlessAuthority::Sandboxed,
            interrupt_sequence: "\x1b".into(),
            cost_model_id: "openai.codex.2026-08".into(),
            wrap_up_protocol: WrapUpProtocol::Handoff,
            needs_explicit_budget: true,
            default_model: None,
            default_effort: None,
        };
        Self {
            info: AdapterInfo {
                id: "openai-compatible".into(),
                label: "Codex CLI".into(),
                command: "codex".into(),
                isolation_env_var: Some("CODEX_HOME".into()),
                capabilities,
                policy,
                verification: Verification::measured(
                    "2026-12-24",
                    "codex-cli 0.180.0 on Windows: doctor --json, app-server rate limits, exec --help and exec \
                     resume --help re-verified. `-p` on codex is `--profile`, never print mode; headless is `exec --json`.",
                ),
                login: AdapterLogin::Cli {
                    argv: strings(&["login"]),
                },
                usage_refresh: None,
                trust_prompt_markers: strings(&[
                    "do you trust the contents of this directory",
                    "set up the codex agent sandbox",
                ]),
                headless_markers: strings(&["exec"]),
            },
        }
    }
}

impl Default for OpenAiCompatible {
    fn default() -> Self {
        Self::new()
    }
}

/// One more `GIT_CONFIG_KEY_<n>` / `GIT_CONFIG_VALUE_<n>` pair, after any the environment carries.
pub fn add_git_config(env: &mut std::collections::BTreeMap<String, String>, key: &str, value: &str) {
    let n = env.get("GIT_CONFIG_COUNT").and_then(|c| c.trim().parse::<u32>().ok()).unwrap_or(0);
    env.insert(format!("GIT_CONFIG_KEY_{n}"), key.into());
    env.insert(format!("GIT_CONFIG_VALUE_{n}"), value.into());
    env.insert("GIT_CONFIG_COUNT".into(), (n + 1).to_string());
}

impl Adapter for OpenAiCompatible {
    fn info(&self) -> &AdapterInfo {
        &self.info
    }

    fn install_hint(&self) -> Option<&'static str> {
        Some("Run: npm install -g @openai/codex")
    }

    fn build_plan(&self, req: &SpawnRequest, ctx: &PlanContext) -> Result<SpawnPlan, AdapterError> {
        let launch = ctx.launchable(&self.info.command)?;
        let mut env = ctx.scrubbed_env();
        env.insert("CODEX_HOME".into(), path_arg(&req.isolation_root));
        // A key in the environment would silently outrank the commissioned account.
        env.remove("OPENAI_API_KEY");
        env.remove("CODEX_API_KEY");
        if ctx.windows {
            // schannel cannot open the user's cert store under codex's sandbox; OpenSSL can.
            add_git_config(&mut env, "http.sslBackend", "openssl");
        }

        if let Some(argv) = &req.argv {
            return Ok(finish_plan(launch, argv.clone(), env, req.transport));
        }

        let stream = req.transport == Transport::Stream;
        // ⛔ Stream only: the interactive TUI takes its conversation back a different way.
        let resume_id = if stream { req.resume_from.clone() } else { None };
        let mut args: Vec<String> = Vec::new();
        if stream {
            // ⛔ `--json`, not `--output-format`: `exec` has no such flag.
            args.extend(strings(&["exec", "--json"]));
            let sandbox = req
                .permission_mode
                .clone()
                .unwrap_or_else(|| self.info.policy.default_permission_mode.clone());
            if Some(&sandbox) == self.info.policy.bypass_permission_mode.as_ref() {
                args.push(s("--dangerously-bypass-approvals-and-sandbox"));
            } else {
                args.extend([s("--sandbox"), sandbox.clone()]);
                // workspace-write ships with outbound network off; exec has no prompt to ask with.
                if sandbox == "workspace-write" {
                    args.extend(strings(&["-c", "sandbox_workspace_write.network_access=true"]));
                }
            }
            args.extend([s("--cd"), path_arg(&req.cwd)]);
            // ⛔ Every grant before `resume`: `--add-dir` is declared on `exec`, not on the subcommand.
            let mut granted = Vec::new();
            for d in req.workspace_grants.iter().cloned().chain(req.granted_dirs()) {
                push_unique(&mut granted, d);
            }
            for d in &granted {
                args.extend([s("--add-dir"), path_arg(d)]);
            }
            args.push(s("--skip-git-repo-check"));
        }
        if resume_id.is_some() {
            args.push(s("resume"));
        }
        for image in req.image_files() {
            args.extend([s("-i"), path_arg(image)]);
        }
        if let Some(model) = &req.model {
            args.extend([s("--model"), model.clone()]);
        }
        if let Some(effort) = &req.effort {
            args.extend([s("-c"), format!("model_reasoning_effort={effort}")]);
        }
        if req.mcp_config.is_some() {
            for server in &req.mcp_servers {
                let name = &server.name;
                if let Some(cmd) = &server.command {
                    args.extend([s("-c"), format!("mcp_servers.{name}.command={}", json_str(cmd))]);
                }
                if let Some(list) = &server.args {
                    let list = serde_json::to_string(list).unwrap_or_else(|_| "[]".into());
                    args.extend([s("-c"), format!("mcp_servers.{name}.args={list}")]);
                }
                for (k, v) in &server.env {
                    args.extend([s("-c"), format!("mcp_servers.{name}.env.{k}={}", json_str(v))]);
                }
                args.extend([s("-c"), format!("mcp_servers.{name}.default_tools_approval_mode=\"approve\"")]);
            }
        }
        // ⛔ Last: `exec resume [OPTIONS] [SESSION_ID] [PROMPT]`, and `-` means read stdin. Without it
        // resume exits 0 having done nothing.
        if let Some(id) = resume_id {
            args.extend([id, s("-")]);
        }
        Ok(finish_plan(launch, args, env, req.transport))
    }

    fn stream_decoder(&self, _opts: DecodeOptions) -> Box<dyn StreamDecoder> {
        Box::new(CodexDecoder::default())
    }

    /// No envelope: `exec` reads the prompt itself from stdin to EOF.
    fn encode_stream_prompt(&self, text: &str, _images: &[InlineImage]) -> String {
        text.to_string()
    }

    /// Read the latest single-request `last_token_usage` from the session's Codex rollout JSONL.
    /// `turn.completed` only reports cumulative `total_token_usage` across every step in the turn.
    fn read_session_context_tokens(
        &self,
        isolation_root: &Path,
        vendor_session_id: &str,
    ) -> Option<SessionContextReading> {
        let sid = vendor_session_id.trim();
        if !is_safe_session_id(sid) {
            return None;
        }
        let path = find_codex_rollout_file(&isolation_root.join("sessions"), sid, 6)?;
        read_latest_rollout_context(&path)
    }
}

const ROLLOUT_TAIL_BYTES: u64 = 256 * 1024;

fn is_safe_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn find_codex_rollout_file(dir: &Path, session_id: &str, max_depth: usize) -> Option<PathBuf> {
    if max_depth == 0 {
        return None;
    }
    let suffix = format!("-{session_id}.jsonl");
    let exact = format!("{session_id}.jsonl");
    let entries = std::fs::read_dir(dir).ok()?;
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            dirs.push(path);
        } else if file_type.is_file() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(&suffix) || name == exact {
                return Some(path);
            }
        }
    }
    // Codex nests rollouts under YYYY/MM/DD; walk newest names first.
    dirs.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    for sub in dirs {
        if let Some(found) = find_codex_rollout_file(&sub, session_id, max_depth - 1) {
            return Some(found);
        }
    }
    None
}

fn parse_rollout_token_count_line(line: &[u8]) -> Option<SessionContextReading> {
    if line.is_empty() || !line.windows(b"token_count".len()).any(|w| w == b"token_count") {
        return None;
    }
    let record: Value = serde_json::from_slice(line).ok()?;
    if record.get("type").and_then(Value::as_str) != Some("event_msg") {
        return None;
    }
    let payload = record.get("payload")?.as_object()?;
    if str_of(payload, "type") != Some("token_count") {
        return None;
    }
    let info = obj(payload, "info")?;
    let last = obj(info, "last_token_usage")?;
    let usage = read_usage(last);
    let context_tokens = usage
        .input
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_write);
    if context_tokens == 0 {
        return None;
    }
    let model_context_window = info
        .get("model_context_window")
        .and_then(Value::as_u64)
        .filter(|&w| w > 0);
    Some(SessionContextReading {
        context_tokens,
        model_context_window,
    })
}

fn read_latest_rollout_context(path: &Path) -> Option<SessionContextReading> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let tail_start = len.saturating_sub(ROLLOUT_TAIL_BYTES);
    if file.seek(SeekFrom::Start(tail_start)).is_ok() {
        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).is_ok() {
            let slice = if tail_start > 0 {
                // Skip the first potentially truncated line after seeking into the file.
                buf.iter()
                    .position(|&b| b == b'\n')
                    .map(|idx| &buf[idx + 1..])
                    .unwrap_or(&[])
            } else {
                buf.as_slice()
            };
            for line in slice.split(|&b| b == b'\n').rev() {
                if let Some(reading) = parse_rollout_token_count_line(line) {
                    return Some(reading);
                }
            }
            if tail_start == 0 {
                return None;
            }
        }
    }
    // Fallback for huge trailing records (>256 KiB): stream from start and retain the latest match.
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut latest = None;
    while reader.read_until(b'\n', &mut line).unwrap_or(0) > 0 {
        if let Some(reading) = parse_rollout_token_count_line(&line) {
            latest = Some(reading);
        }
        line.clear();
    }
    latest
}

fn json_str(v: &str) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| format!("\"{v}\""))
}

#[derive(Default)]
struct CodexDecoder {
    seen_tool_ids: HashSet<String>,
    tool_count: usize,
    pre_tool: Vec<String>,
    post_tool: Vec<String>,
    final_answers: Vec<String>,
    commentaries: Vec<String>,
    last_agent_message: Option<String>,
}

impl CodexDecoder {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// `true` when this item id was already reported.
    fn seen(&mut self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        !self.seen_tool_ids.insert(id.to_string())
    }
}

/// Strip a `pwsh -Command` / `cmd /c` wrapper so the peephole shows the command the agent meant.
fn clean_command(cmd: &str) -> String {
    static PWSH: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static CMD: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let pwsh = PWSH.get_or_init(|| {
        regex::Regex::new(r#"(?is)^(?:"[^"]*[/\\]pwsh(?:\.exe)?"|pwsh(?:\.exe)?|powershell(?:\.exe)?)\s+-Command\s+(.*)$"#).unwrap()
    });
    let cmdre = CMD.get_or_init(|| {
        regex::Regex::new(r#"(?is)^(?:"[^"]*[/\\]cmd(?:\.exe)?"|cmd(?:\.exe)?)\s+(?:/[a-z]\s+)*(.*)$"#).unwrap()
    });
    let mut out = cmd.trim().to_string();
    if let Some(c) = pwsh.captures(&out).and_then(|c| c.get(1)) {
        out = c.as_str().trim().to_string();
    }
    if let Some(c) = cmdre.captures(&out).and_then(|c| c.get(1)) {
        out = c.as_str().trim().to_string();
    }
    out
}

fn error_text(r: &Map<String, Value>) -> Option<String> {
    let err_rec = obj(r, "error");
    let info = str_of(r, "codex_error_info").or_else(|| err_rec.and_then(|e| str_of(e, "codex_error_info")));
    str_of(r, "message")
        .or_else(|| str_of(r, "error"))
        .or_else(|| err_rec.and_then(|e| str_of(e, "message")))
        .or(info)
        .map(Into::into)
}

fn read_usage(u: &Map<String, Value>) -> StreamUsage {
    let cache_read = num(u.get("cached_input_tokens"));
    StreamUsage {
        // `input_tokens` includes the cached prefix; subtracting avoids double counting it.
        input: num(u.get("input_tokens")).saturating_sub(cache_read),
        output: num(u.get("output_tokens")),
        thinking: num(u.get("reasoning_output_tokens")),
        cache_read,
        cache_write: num(u.get("cache_write_input_tokens")),
    }
}

impl StreamDecoder for CodexDecoder {
    fn decode(&mut self, record: &Map<String, Value>) -> Vec<StreamEvent> {
        let r = obj(record, "payload").unwrap_or(record);
        let t = str_of(r, "type").unwrap_or("");
        match t {
            "thread.started" => {
                self.reset();
                vec![StreamEvent::Init { session_id: str_of(r, "thread_id").map(Into::into), model: None, permission_mode: None }]
            }
            "turn.started" => {
                self.reset();
                Vec::new()
            }
            "item.started" | "item.completed" | "item_completed" => {
                let empty = Map::new();
                let item = obj(r, "item").unwrap_or(&empty);
                let kind = str_of(item, "type").unwrap_or("").to_lowercase();
                let id = str_of(item, "id").unwrap_or("").to_string();
                match kind.as_str() {
                    "command_execution" => {
                        if self.seen(&id) {
                            return Vec::new();
                        }
                        self.tool_count += 1;
                        let raw = match item.get("command") {
                            Some(Value::Array(parts)) => parts
                                .iter()
                                .map(|p| p.as_str().map(str::to_string).unwrap_or_else(|| p.to_string()))
                                .collect::<Vec<_>>()
                                .join(" "),
                            Some(Value::String(c)) => c.clone(),
                            _ => String::new(),
                        };
                        let clean = clean_command(&raw);
                        vec![StreamEvent::ToolUse {
                            name: s("exec"),
                            summary: tool_line("run", Some(if clean.is_empty() { "command" } else { &clean })),
                            detail: if raw.is_empty() { None } else { Some(raw) },
                        }]
                    }
                    "mcp_tool_call" | "custom_tool_call" | "function_call" => {
                        if self.seen(&id) {
                            return Vec::new();
                        }
                        self.tool_count += 1;
                        let name = str_of(item, "name").or_else(|| str_of(item, "tool")).unwrap_or("tool").to_string();
                        let detail = match item.get("input").or_else(|| item.get("args")) {
                            Some(Value::String(v)) => Some(v.clone()),
                            Some(v @ Value::Object(_)) => Some(v.to_string()),
                            _ => None,
                        };
                        let short: String = detail.as_deref().unwrap_or("").chars().take(80).collect();
                        let label = if short.is_empty() { name.clone() } else { format!("{name} {short}") };
                        vec![StreamEvent::ToolUse { name, summary: tool_line("Tool", Some(&label)), detail }]
                    }
                    "file_change" => {
                        if self.seen(&id) {
                            return Vec::new();
                        }
                        self.tool_count += 1;
                        let files: Vec<String> = obj(item, "changes").map(|c| c.keys().cloned().collect()).unwrap_or_default();
                        let names: Vec<&str> =
                            files.iter().map(|f| f.rsplit(['/', '\\']).next().filter(|n| !n.is_empty()).unwrap_or(f)).collect();
                        let joined = names.join(", ");
                        vec![StreamEvent::ToolUse {
                            name: s("file_change"),
                            summary: tool_line("edit", Some(if joined.is_empty() { "files" } else { &joined })),
                            detail: if files.is_empty() { None } else { Some(files.join("\n")) },
                        }]
                    }
                    "reasoning" => {
                        if self.seen(&id) {
                            return Vec::new();
                        }
                        vec![StreamEvent::Thinking { tokens: 0, start: true }]
                    }
                    "agent_message" if t != "item.started" => {
                        let mut text = str_of(item, "text").unwrap_or("").to_string();
                        if text.is_empty() {
                            if let Some(parts) = item.get("content").and_then(Value::as_array) {
                                text = parts.iter().filter_map(|c| c.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("");
                            }
                        }
                        if text.is_empty() {
                            return vec![StreamEvent::other(t)];
                        }
                        self.last_agent_message = Some(text.clone());
                        match str_of(item, "phase").map(str::to_lowercase).as_deref() {
                            Some("final_answer") => self.final_answers.push(text.clone()),
                            Some("commentary") => self.commentaries.push(text.clone()),
                            _ if self.tool_count > 0 => self.post_tool.push(text.clone()),
                            _ => self.pre_tool.push(text.clone()),
                        }
                        vec![StreamEvent::text(text)]
                    }
                    "error" => match str_of(item, "message").filter(|m| !m.is_empty()) {
                        Some(m) => vec![StreamEvent::text(m)],
                        None => vec![StreamEvent::other(t)],
                    },
                    _ => vec![StreamEvent::other(t)],
                }
            }
            "turn.completed" | "turn.failed" => {
                let failed = t == "turn.failed";
                let answer = if failed {
                    None
                } else if !self.final_answers.is_empty() {
                    Some(self.final_answers.join("\n\n"))
                } else if !self.post_tool.is_empty() {
                    Some(self.post_tool.join("\n\n"))
                } else {
                    self.last_agent_message.clone()
                };
                let result = StreamEvent::Result {
                    text: error_text(r).or(answer),
                    cost_usd: None,
                    is_error: failed,
                    terminal_reason: Some(t.to_string()),
                };
                // ⛔ Usage *and* result: turn.completed is both the only usage record and the terminal one.
                match obj(r, "usage") {
                    Some(u) if !failed => vec![StreamEvent::Usage { usage: read_usage(u), r#final: true }, result],
                    _ => vec![result],
                }
            }
            "error" => {
                let text = error_text(r);
                // Reconnect progress is not terminal (t1115): ending here kills the remaining attempts.
                static RECONNECT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
                let re = RECONNECT.get_or_init(|| regex::Regex::new(r"(?i)^Reconnecting\.\.\.\s+\d+/\d+\b").unwrap());
                if let Some(msg) = text.as_deref().filter(|m| re.is_match(m)) {
                    return vec![StreamEvent::text(msg)];
                }
                vec![StreamEvent::Result { text, cost_usd: None, is_error: true, terminal_reason: Some(s("error")) }]
            }
            "" => Vec::new(),
            _ => vec![StreamEvent::other(t)],
        }
    }
}
