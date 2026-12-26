//! `muse-code` — Meta's Muse Code CLI. Mirrors `src/daemon/adapters/muse-code.ts`.
//!
//! ⚠️ Binary resolution here is plain PATH lookup through [`PlanContext`]; the TypeScript adapter's
//! launcher-version discovery (`museBinary`) and its POSIX host-script wrapper are not ported yet.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::{s, strings};
use crate::capabilities::*;
use crate::registry::Adapter;
use crate::spawn::{finish_plan, path_arg, InlineImage, PlanContext, SpawnPlan, SpawnRequest};
use crate::spec::{AdapterInfo, AdapterLogin, AdapterPolicy, HeadlessAuthority, WrapUpProtocol};
use crate::stream::*;
use crate::AdapterError;

const M: &str = "2026-09-19";
const NOTE: &str = "Muse Code 1.0.3 (Linux) and 1.3.0-R3401.1 (native Windows)";

/// The models the running CLI's catalogue lists, most capable first.
pub const MODELS: [&str; 4] = ["muse-spark-1.3-contributor", "muse-spark-1.3", "muse-spark-1.2-contributor", "muse-spark-1.2"];

pub struct MuseCode {
    info: AdapterInfo,
}

impl MuseCode {
    pub fn new() -> Self {
        let capabilities = AdapterCapabilities {
            transports: Verified::measured(vec![Transport::Pty, Transport::Stream], M, NOTE),
            // This app's mode names; `plan` turns each into muse's own flags.
            permission_modes: Verified::measured(strings(&["on-request", "untrusted", "never", "yolo", "read-only"]), M, NOTE),
            read_only_permission_mode: Verified::measured(
                Some("read-only".into()),
                M,
                "--approval-mode never --disable-write --disable-shell",
            ),
            classifier_backed_auto: Verified::measured(false, M, "unattended runs --approval-mode never: nothing left to judge"),
            approval_channel: Verified::measured(ApprovalChannel::None, M, "settled by flags before start"),
            manual_compact: Verified::measured(false, M, "compacts on its own thresholds; no /compact to send"),
            compact_transport: Verified::unverified(CompactTransport::Stream, "no manual compaction"),
            resume_session: Verified::measured(true, "2026-09-06", "same --session-id appended and logged session.resumed"),
            fork_session: Verified::unverified(false, "no fork flag measured"),
            native_worktree: Verified::measured(false, M, "-w exists and is never passed"),
            image_input: Verified::measured(ImageInput::SpawnFlag, M, "--image on exec, initial prompt only"),
            mcp: Verified::measured(false, "2026-09-23", "mcpServers live in per-account settings.json; no per-run flag"),
            agent_cli: Verified::unverified(false, "sandbox env/loopback passthrough not measured"),
            selectable_effort: Verified::measured(true, M, "--reasoning-effort on exec"),
            custom_orchestrator: Verified::unverified(false, "no such feature"),
            quota_probe: Verified::measured(QuotaProbe::Cli, "2026-09-06", "/usage panel in the TUI"),
            spend_probe: Verified::measured(SpendProbe::None, M, "nothing muse writes reports money"),
            stream_prompts: Verified::measured(StreamPrompts::Once, M, "prompt arrives as --prompt-file; --prompt-file - fails"),
            prompt_during_turn: Verified::unverified(PromptDuringTurn::Unmeasured, "nobody has watched"),
            output_framing: Verified::measured(OutputFraming::Delta, "2026-09-07", "run.output.delta (t272)"),
            streams_partial_output: Verified::measured(false, M, "already a delta stream"),
            mints_session_id: Verified::measured(true, M, "--session-id <UUID> takes our id"),
            metering: Verified::measured(Metering::Transcript, M, "session.jsonl model_completed usage"),
            max_accounts: Verified::measured(None, M, "XDG directories per account"),
        };
        let policy = AdapterPolicy {
            default_permission_mode: "on-request".into(),
            headless_permission_mode: Some("never".into()),
            bypass_permission_mode: Some("yolo".into()),
            headless_authority: HeadlessAuthority::FullUser,
            interrupt_sequence: "\x1b".into(),
            cost_model_id: "meta.muse.2026-09".into(),
            wrap_up_protocol: WrapUpProtocol::Handoff,
            needs_explicit_budget: true,
            default_model: Some(MODELS[0].into()),
            default_effort: None,
        };
        Self {
            info: AdapterInfo {
                id: "muse-code".into(),
                label: "Muse Code".into(),
                command: "muse".into(),
                // Not a vendor variable: muse reads XDG; this one carries the credential.
                isolation_env_var: Some("XDG_CONFIG_HOME".into()),
                capabilities,
                policy,
                verification: Verification::measured(
                    M,
                    "Muse Code 1.0.3 on Linux (2026-09-06) and 1.3.0 native Windows (2026-09-19): exec --json, \
                     session-id resume, /usage, muse login, first-run screens, --image. No stdin prompt channel.",
                ),
                login: AdapterLogin::Cli {
                    argv: strings(&["login"]),
                },
                trust_prompt_markers: strings(&["do you trust this workspace", "trust target"]),
                headless_markers: strings(&["exec"]),
            },
        }
    }
}

impl Default for MuseCode {
    fn default() -> Self {
        Self::new()
    }
}

pub fn config_home(isolation_root: &Path) -> PathBuf {
    isolation_root.join("config")
}

pub fn data_home(isolation_root: &Path) -> PathBuf {
    isolation_root.join("data")
}

/// Where a session's one prompt is written, since `muse exec` has no stdin to read it from.
pub fn prompt_file(isolation_root: &Path, session_id: &str) -> PathBuf {
    isolation_root.join("prompts").join(format!("{session_id}.txt"))
}

/// gh's config dir resolved from the host environment, before Muse replaces `XDG_CONFIG_HOME`.
pub fn host_gh_config_dir(env: &BTreeMap<String, String>, windows: bool) -> PathBuf {
    let get = |k: &str| env.get(k).filter(|v| !v.is_empty());
    if let Some(d) = get("GH_CONFIG_DIR") {
        return PathBuf::from(d);
    }
    if let Some(x) = get("XDG_CONFIG_HOME") {
        return Path::new(x).join("gh");
    }
    if windows {
        if let Some(a) = get("APPDATA") {
            return Path::new(a).join("GitHub CLI");
        }
    }
    let home = get("HOME").or_else(|| get("USERPROFILE")).map(String::as_str).unwrap_or(".");
    Path::new(home).join(".config").join("gh")
}

/// One of this app's mode names as muse's own flags.
pub fn permission_args(mode: &str) -> Vec<String> {
    match mode {
        "read-only" => strings(&[
            "--approval-mode",
            "never",
            "--disable-approval",
            "--disable-write",
            "--disable-shell",
            "--trust-workspace",
        ]),
        // Unattended: never ask, no vendor sandbox (a UAC prompt nobody answers), trust this run only.
        "never" => strings(&["--approval-mode", "never", "--disable-approval", "--disable-sandbox", "--trust-workspace"]),
        "yolo" => strings(&["--approval-mode", "never", "--yolo"]),
        "untrusted" => strings(&["--approval-mode", "untrusted"]),
        _ => strings(&["--approval-mode", "on-request"]),
    }
}

impl Adapter for MuseCode {
    fn info(&self) -> &AdapterInfo {
        &self.info
    }

    fn build_plan(&self, req: &SpawnRequest, ctx: &PlanContext) -> Result<SpawnPlan, AdapterError> {
        let launch = ctx.launchable(&self.info.command)?;
        let mut env = ctx.scrubbed_env();
        let gh = host_gh_config_dir(&env, ctx.windows);
        env.insert("XDG_CONFIG_HOME".into(), path_arg(&config_home(&req.isolation_root)));
        env.insert("XDG_DATA_HOME".into(), path_arg(&data_home(&req.isolation_root)));
        env.insert("GH_CONFIG_DIR".into(), path_arg(&gh));
        // A self-updating launcher would swap the binary this table was measured against.
        env.insert("MUSE_NO_AUTO_UPDATE".into(), "1".into());
        let prepare = vec![
            req.isolation_root.join("prompts"),
            config_home(&req.isolation_root),
            data_home(&req.isolation_root),
        ];

        let with_prep = |mut plan: SpawnPlan| {
            plan.prepare_dirs = prepare.clone();
            plan
        };

        if let Some(argv) = &req.argv {
            return Ok(with_prep(finish_plan(launch, argv.clone(), env, req.transport)));
        }

        if req.transport != Transport::Stream {
            // The TUI, for the `/usage` probe and a person at the keyboard.
            let mode = req.permission_mode.clone().unwrap_or_else(|| self.info.policy.default_permission_mode.clone());
            let mut args = permission_args(&mode);
            if let Some(m) = &req.model {
                args.extend([s("--model"), m.clone()]);
            }
            if let Some(e) = &req.effort {
                args.extend([s("--reasoning-effort"), e.clone()]);
            }
            return Ok(with_prep(finish_plan(launch, args, env, req.transport)));
        }

        let prompt = prompt_file(&req.isolation_root, &req.session_id);
        let mut args = strings(&["exec", "--json", "--session-id"]);
        // Reusing the id *is* the resume; `resume_from` is this app's own id for the conversation.
        args.push(req.resume_from.clone().unwrap_or_else(|| req.session_id.clone()));
        args.extend([s("--prompt-file"), path_arg(&prompt), s("--workspace"), path_arg(&req.cwd)]);
        if req.resume_from.is_some() {
            // ⛔ Without this muse refuses to resume in a different pool slot and exits 1.
            args.push(s("--allow-workspace-switch"));
        }
        let mode = req
            .permission_mode
            .clone()
            .or_else(|| self.info.policy.headless_permission_mode.clone())
            .unwrap_or_else(|| self.info.policy.default_permission_mode.clone());
        args.extend(permission_args(&mode));
        // ⚠️ `--no-session-log` must never be passed: that log is this adapter's meter.
        if let Some(m) = &req.model {
            args.extend([s("--model"), m.clone()]);
        }
        if let Some(e) = &req.effort {
            args.extend([s("--reasoning-effort"), e.clone()]);
        }
        for image in req.image_files() {
            args.extend([s("--image"), path_arg(image)]);
        }
        let mut plan = with_prep(finish_plan(launch, args, env, req.transport));
        plan.stdin_file = Some(prompt);
        Ok(plan)
    }

    fn stream_decoder(&self, _opts: DecodeOptions) -> Box<dyn StreamDecoder> {
        Box::new(MuseDecoder)
    }

    /// The prompt is a file, so there is no envelope.
    fn encode_stream_prompt(&self, text: &str, _images: &[InlineImage]) -> String {
        text.to_string()
    }
}

const COMMAND_LINE: usize = 120;

fn one_line_capped(v: &str) -> Option<String> {
    let line = v.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() > COMMAND_LINE {
        Some(format!("{}\u{2026}", line.chars().take(COMMAND_LINE).collect::<String>()))
    } else {
        Some(line)
    }
}

/// The command or file target from a tool result's JSON-in-a-string payload.
fn activity_detail(text: Option<&Value>) -> Option<String> {
    let parsed: Value = serde_json::from_str(text?.as_str()?).ok()?;
    let payload = parsed.as_object()?;
    ["command", "file_path", "path", "file", "query", "pattern"]
        .iter()
        .find_map(|k| str_of(payload, k).and_then(one_line_capped))
}

struct MuseDecoder;

impl StreamDecoder for MuseDecoder {
    fn decode(&mut self, r: &Map<String, Value>) -> Vec<StreamEvent> {
        let Some(t) = str_of(r, "payload_type").filter(|t| !t.is_empty()) else { return Vec::new() };
        let empty = Map::new();
        let payload = obj(r, "payload").unwrap_or(&empty);
        if t == "run.model.configured" {
            return vec![StreamEvent::Init {
                session_id: obj(r, "stream").and_then(|st| str_of(st, "id")).map(Into::into),
                model: str_of(payload, "model_id").map(Into::into),
                permission_mode: None,
            }];
        }
        if t == "run.output.delta" {
            return match str_of(payload, "text").filter(|x| !x.is_empty()) {
                Some(text) => vec![StreamEvent::text(text)],
                None => vec![StreamEvent::other(t)],
            };
        }
        if let Some(rest) = t.strip_prefix("run.terminal.") {
            let terminal = str_of(payload, "terminal").unwrap_or(rest).to_string();
            let reason = str_of(payload, "reason");
            // ⛔ An empty `text` is not an answer (t954): the vendor's reason wins.
            let text = str_of(payload, "text").filter(|x| !x.trim().is_empty()).or(reason);
            return vec![StreamEvent::Result {
                text: text.map(Into::into),
                cost_usd: None,
                is_error: terminal != "completed",
                terminal_reason: Some(terminal),
            }];
        }
        // ⛔ A step's verdict, never the run's (t270).
        if t == "task.lifecycle.failed" {
            return vec![StreamEvent::other(t)];
        }
        if t == "task.lifecycle.proposed" {
            let kind = obj(payload, "event").and_then(|e| str_of(e, "task_kind")).unwrap_or("");
            return match kind.strip_prefix("tool.") {
                Some(tool) => vec![StreamEvent::text(format!("\u{b7} {tool}\n"))],
                None => vec![StreamEvent::other(t)],
            };
        }
        if t == "tool.result" {
            let facts = obj(payload, "correlation_facts");
            let Some(outcome) = facts.and_then(|f| str_of(f, "outcome")) else { return vec![StreamEvent::other(t)] };
            let tool = facts.and_then(|f| str_of(f, "tool_name")).unwrap_or("tool");
            let detail = activity_detail(payload.get("text"));
            if outcome == "success" {
                return match detail {
                    Some(d) => vec![StreamEvent::text(format!("\u{b7} {tool}: {d}\n"))],
                    None => vec![StreamEvent::other(t)],
                };
            }
            let tail = detail.map(|d| format!(": {d}")).unwrap_or_default();
            return vec![StreamEvent::text(format!("\u{b7} {tool} {outcome}{tail}\n"))];
        }
        if t == "task.lifecycle.status" {
            let event = obj(payload, "event");
            let message = event.and_then(|e| str_of(e, "message"));
            let failing = event
                .and_then(|e| obj(e, "details"))
                .and_then(|d| d.get("facets"))
                .and_then(Value::as_array)
                .is_some_and(|facets| {
                    facets.iter().any(|f| f.get("error_kind").and_then(Value::as_str).is_some_and(|k| k != "stream_succeeded"))
                });
            return match message {
                Some(m) if failing => vec![StreamEvent::text(format!("\u{b7} {m}\n"))],
                _ => vec![StreamEvent::other(t)],
            };
        }
        vec![StreamEvent::other(t)]
    }
}
