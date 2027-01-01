//! `antigravity-cli` — Google's Antigravity CLI (`agy`). Mirrors `src/daemon/adapters/antigravity-cli.ts`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use warmstart_protocol::QuotaWindow;

use super::{s, strings};
use crate::capabilities::*;
use crate::registry::Adapter;
use crate::spawn::{finish_plan, path_arg, InlineImage, PlanContext, SpawnPlan, SpawnRequest};
use crate::spec::{
    AdapterInfo, AdapterLogin, AdapterPolicy, HeadlessAuthority, UsageRefresh, UsageRefreshAnswer,
    WrapUpProtocol,
};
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
            autocompact_ceiling: Verified::unverified(false, "no vendor auto-compact ceiling flag declared"),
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
                usage_refresh: Some(UsageRefresh {
                    command: "/usage".into(),
                    ready_ms: 5_000,
                    settle_ms: 15_000,
                    answer: Some(UsageRefreshAnswer::Screen),
                    cols: Some(120),
                    rows: Some(100),
                    submit_delay_ms: None,
                }),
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

    fn parse_usage_screen(&self, screen: &str, now_ms: i64) -> Option<Vec<QuotaWindow>> {
        parse_agy_usage_screen(screen, now_ms)
    }

    fn usage_unavailable(&self, screen: &str) -> Option<String> {
        detect_agy_usage_unavailable(screen)
    }

    fn trust_directory(&self, _isolation_root: &Path, dir: &Path) {
        let Some(home) = user_home_dir() else {
            return;
        };
        let settings_file = home.join(".gemini").join("antigravity-cli").join("settings.json");
        trust_directory_in(&settings_file, dir);
    }

    fn fallback_command_paths(&self) -> Vec<PathBuf> {
        let mut candidates = Vec::new();
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            let base = PathBuf::from(local).join("agy").join("bin");
            candidates.push(base.join("agy.exe"));
            candidates.push(base.join("agy"));
        }
        if let Some(home) = user_home_dir() {
            candidates.push(
                home.join("AppData")
                    .join("Local")
                    .join("agy")
                    .join("bin")
                    .join("agy.exe"),
            );
            candidates.push(home.join(".agy").join("bin").join("agy"));
            candidates.push(home.join(".local").join("bin").join("agy"));
        }
        candidates.push(PathBuf::from("/opt/homebrew/bin/agy"));
        candidates.push(PathBuf::from("/usr/local/bin/agy"));
        candidates
    }

    fn install_hint(&self) -> Option<&'static str> {
        if cfg!(windows) {
            Some("Run in PowerShell: irm https://antigravity.google/cli/install.ps1 | iex (optional: agy install to add to PATH)")
        } else {
            Some("Run in terminal: curl -fsSL https://antigravity.google/cli/install.sh | bash (optional: agy install to add to PATH)")
        }
    }

    fn first_run(&self) -> Option<crate::spec::AdapterFirstRun> {
        Some(crate::spec::AdapterFirstRun {
            argv: Vec::new(),
            completed_key: "onboardingComplete".into(),
            reason: "Antigravity CLI has not finished its first-run questions on this machine. \
                     They only appear in a real terminal and only a person can answer them, and \
                     until they are answered the CLI swallows anything typed at it — which is why \
                     a usage probe reports nothing while scheduled work on the same account carries \
                     on fine."
                .into(),
        })
    }
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
}

/// Merge `dir` into `trustedWorkspaces` in `settings_file` (case-insensitive dedup).
/// Leaves invalid JSON untouched so operator settings are never destroyed.
pub fn trust_directory_in(settings_file: &Path, dir: &Path) {
    let dir_str = dir.to_string_lossy();
    let mut existing = Map::new();
    if settings_file.exists() {
        let Ok(raw) = std::fs::read_to_string(settings_file) else {
            return;
        };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
            return;
        };
        existing = map;
    }

    let mut trusted: Vec<String> = existing
        .get("trustedWorkspaces")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    if trusted.iter().any(|t| t.eq_ignore_ascii_case(&dir_str)) {
        return;
    }
    trusted.push(dir_str.into_owned());
    existing.insert(
        "trustedWorkspaces".to_string(),
        Value::Array(trusted.into_iter().map(Value::String).collect()),
    );

    if let Some(parent) = settings_file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut serialized) = serde_json::to_string_pretty(&Value::Object(existing)) {
        serialized.push('\n');
        let _ = std::fs::write(settings_file, serialized);
    }
}

// --------------------------------------------------------------------------- /usage screen parser

fn split_agy_panel_rows(screen: &str) -> String {
    let mut s = screen.to_string();
    // Do NOT split before "Refreshes in " so legacy lines like
    // `95% remaining · Refreshes in 138h 0m` stay intact on `lines[i + 1]`.
    for marker in [
        "Weekly Limit Remaining",
        "Five Hour Limit Remaining",
        "Models within this group",
        "Disabled:",
        "│",
    ] {
        let mut next = String::with_capacity(s.len() + 32);
        let mut rest = s.as_str();
        while let Some(pos) = rest.find(marker) {
            let before = &rest[..pos];
            next.push_str(before);
            let line_before = before.rsplit('\n').next().unwrap_or(before);
            if line_before.chars().any(|c| !c.is_whitespace()) {
                next.push('\n');
            }
            next.push_str(marker);
            rest = &rest[pos + marker.len()..];
        }
        next.push_str(rest);
        s = next;
    }

    // Break right after `] <pct>%` or `] Quota available` when followed by non-whitespace.
    let mut out = String::with_capacity(s.len() + 64);
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        out.push(chars[i]);
        if chars[i] == ']' {
            let mut j = i + 1;
            while j < chars.len() && (chars[j] == ' ' || chars[j] == '\t') {
                out.push(chars[j]);
                j += 1;
            }
            let tail: String = chars[j..].iter().collect();
            if let Some(consumed) = match_bar_value_prefix(&tail) {
                let end = j + consumed;
                for &c in &chars[j..end] {
                    out.push(c);
                }
                i = end;
                if i < chars.len() && chars[i] != '\n' && chars[i] != '\r' {
                    out.push('\n');
                }
                continue;
            }
            i = j;
            continue;
        }
        i += 1;
    }

    // Split `<UPPERCASE> MODELS` / `GEMINI 4 ARGON` headings glued to preceding non-uppercase text.
    let mut final_lines = Vec::new();
    for line in out.split('\n') {
        let cleaned = line.trim_end_matches('\r');
        final_lines.push(split_glued_headings(cleaned));
    }
    final_lines.join("\n")
}

fn match_bar_value_prefix(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    // Numeric percent: `<digits/dots>[ \t]*%`
    let mut k = 0usize;
    while k < bytes.len() && (bytes[k].is_ascii_digit() || bytes[k] == b'.') {
        k += 1;
    }
    if k > 0 && bytes[..k].iter().any(|b| b.is_ascii_digit()) {
        let mut p = k;
        while p < bytes.len() && (bytes[p] == b' ' || bytes[p] == b'\t') {
            p += 1;
        }
        if p < bytes.len() && bytes[p] == b'%' {
            return Some(p + 1);
        }
    }
    // Complete `Quota available` (case-insensitive)
    let lower = s.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("quota") {
        let ws = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        if ws > 0 && rest[ws..].starts_with("available") {
            return Some(5 + ws + "available".len());
        }
    }
    None
}

fn split_glued_headings(line: &str) -> String {
    let mut result = String::with_capacity(line.len() + 8);
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut idx = 0usize;
    while idx < chars.len() {
        let (byte_pos, ch) = chars[idx];
        let rest = &line[byte_pos..];
        let prev_allows_split = if idx == 0 {
            false
        } else {
            let p = chars[idx - 1].1;
            !p.is_whitespace() && !p.is_ascii_uppercase()
        };
        if prev_allows_split
            && (starts_with_models_heading(rest) || rest.starts_with("GEMINI 4 ARGON"))
        {
            result.push('\n');
        }
        result.push(ch);
        idx += 1;
    }
    result
}

fn parse_models_heading(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let name = trimmed.strip_suffix("MODELS")?.trim();
    if name.is_empty() {
        return None;
    }
    let first = name.chars().next()?;
    if !first.is_ascii_uppercase() {
        return None;
    }
    if name
        .chars()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, ' ' | '&' | '/'))
    {
        Some(name.to_string())
    } else {
        None
    }
}

fn starts_with_models_heading(s: &str) -> bool {
    let Some(pos) = s.find("MODELS") else {
        return false;
    };
    let prefix = &s[..pos];
    if !prefix.ends_with(' ') && !prefix.ends_with('\t') {
        return false;
    }
    let name = prefix.trim();
    !name.is_empty()
        && name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, ' ' | '&' | '/'))
}

fn slugify_group(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    slug.trim_end_matches('-').to_string()
}

fn format_agy_group_label(heading: &str) -> String {
    let norm = heading.trim().to_ascii_uppercase();
    if matches!(norm.as_str(), "CLAUDE AND GPT" | "CLAUDE & GPT" | "CLAUDE/GPT") {
        return "Claude/GPT".to_string();
    }
    heading
        .to_ascii_lowercase()
        .split(' ')
        .map(|w| {
            if w == "and" {
                w.to_string()
            } else if w == "gpt" {
                "GPT".to_string()
            } else {
                let mut chars = w.chars();
                match chars.next() {
                    Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
                    None => String::new(),
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse `Refreshes in 167h 17m` or `Refreshes in 6d 9h 0m` (t1454) into Unix ms.
fn parse_agy_reset(line: &str, now: i64) -> Option<i64> {
    let pos = line.find("Refreshes in")?;
    let rest = line[pos + "Refreshes in".len()..].trim_start();
    let mut cursor = rest;
    let mut days = 0i64;
    let mut hours = 0i64;
    let mut minutes = 0i64;
    let mut saw_any = false;

    for unit in ['d', 'h', 'm'] {
        let trimmed = cursor.trim_start();
        let digit_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digit_len > 0 && trimmed.as_bytes().get(digit_len) == Some(&(unit as u8)) {
            let val = trimmed[..digit_len].parse::<i64>().ok()?;
            match unit {
                'd' => days = val,
                'h' => hours = val,
                'm' => minutes = val,
                _ => {}
            }
            saw_any = true;
            cursor = &trimmed[digit_len + 1..];
        }
    }

    if !saw_any {
        return None;
    }
    let total_minutes = days
        .saturating_mul(24)
        .saturating_add(hours)
        .saturating_mul(60)
        .saturating_add(minutes);
    Some(now.saturating_add(total_minutes.saturating_mul(60_000)))
}

fn parse_agy_bar_remaining(line: &str) -> Option<f64> {
    let bracket = line.rfind(']')?;
    let after = line[bracket + 1..].trim();
    if after.eq_ignore_ascii_case("quota available") {
        return Some(100.0);
    }
    let pct_str = after.strip_suffix('%')?.trim();
    let val = pct_str.parse::<f64>().ok()?;
    if val.is_finite() && (0.0..=100.0).contains(&val) {
        Some(val)
    } else {
        None
    }
}

fn has_models_and_quota(screen: &str) -> bool {
    let Some(pos) = screen.find("Models") else {
        return false;
    };
    let rest = screen[pos + "Models".len()..].trim_start();
    let Some(after_amp) = rest.strip_prefix('&') else {
        return false;
    };
    after_amp.trim_start().starts_with("Quota")
}

/// Parse Antigravity CLI's `/usage` panel into quota windows.
///
/// Supports both legacy `167h 17m` and compound `6d 9h 0m` resets (t1454), strips ANSI escapes,
/// rejects truncated/partial panels, and aliases the busiest `5h:*` window to `"5h"`.
pub fn parse_agy_usage_screen(screen: &str, now: i64) -> Option<Vec<QuotaWindow>> {
    let clean = warmstart_pty::strip_ansi_str(screen);
    if !has_models_and_quota(&clean) {
        return None;
    }

    let split = split_agy_panel_rows(&clean);
    let lines: Vec<&str> = split.split('\n').map(|l| l.trim_end_matches('\r')).collect();

    let mut windows_by_id: HashMap<String, QuotaWindow> = HashMap::new();
    let mut group_order: HashMap<String, usize> = HashMap::new();
    let mut current_group: Option<(String, String)> = None;
    let mut current_kind: Option<&'static str> = None;

    for (i, line) in lines.iter().enumerate() {
        if line.trim() == "GEMINI 4 ARGON" {
            current_group = None;
            current_kind = None;
            continue;
        }
        if let Some(name) = parse_models_heading(line) {
            let group_id = slugify_group(&name);
            let label = format_agy_group_label(&name);
            let next_order = group_order.len();
            group_order.entry(group_id.clone()).or_insert(next_order);
            current_group = Some((group_id, label));
            current_kind = None;
            continue;
        }

        if line.contains("Weekly Limit Remaining") {
            current_kind = Some("weekly");
        } else if line.contains("Five Hour Limit Remaining") {
            current_kind = Some("5h");
        }

        let (Some((ref group_id, ref group_label)), Some(kind)) = (&current_group, current_kind)
        else {
            continue;
        };

        if kind == "5h"
            && line
                .to_ascii_lowercase()
                .contains("you have hit your weekly limit")
            && line.to_ascii_lowercase().contains("disabled:")
        {
            let weekly_reset = windows_by_id
                .get(&format!("weekly:{group_id}"))
                .and_then(|w| w.resets_at);
            let id = format!("5h:{group_id}");
            windows_by_id.insert(
                id.clone(),
                QuotaWindow {
                    id,
                    label: format!("{group_label} 5h"),
                    percent: 100.0,
                    resets_at: weekly_reset,
                    group: Some(group_id.clone()),
                    duration_ms: None,
                },
            );
            current_kind = None;
            continue;
        }

        let Some(remaining) = parse_agy_bar_remaining(line) else {
            continue;
        };
        let next_line = lines.get(i + 1).copied().unwrap_or("");
        let resets_at = parse_agy_reset(next_line, now);
        let id = format!("{kind}:{group_id}");
        let suffix = if kind == "weekly" { "7d" } else { "5h" };
        let used = ((100.0 - remaining) * 100.0).round() / 100.0;
        windows_by_id.insert(
            id.clone(),
            QuotaWindow {
                id,
                label: format!("{group_label} {suffix}"),
                percent: used,
                resets_at,
                group: Some(group_id.clone()),
                duration_ms: None,
            },
        );
        current_kind = None;
    }

    if windows_by_id.is_empty() {
        return None;
    }

    // Require >= 2 windows per seen group and both Gemini + Claude/GPT pools present.
    let mut per_group: HashMap<String, usize> = HashMap::new();
    for w in windows_by_id.values() {
        let g = w.group.clone().unwrap_or_else(|| {
            w.id.split_once(':')
                .map(|(_, rest)| rest.to_string())
                .unwrap_or_default()
        });
        *per_group.entry(g).or_insert(0) += 1;
    }
    for group_id in group_order.keys() {
        if per_group.get(group_id).copied().unwrap_or(0) < 2 {
            return None;
        }
    }
    let has_gemini = per_group.keys().any(|g| g.contains("gemini"));
    let has_claude_or_gpt = per_group
        .keys()
        .any(|g| g.contains("claude") || g.contains("gpt"));
    if !has_gemini || !has_claude_or_gpt {
        return None;
    }

    let mut windows: Vec<QuotaWindow> = windows_by_id.into_values().collect();
    windows.sort_by(|a, b| {
        let ga = a.group.as_deref().unwrap_or("");
        let gb = b.group.as_deref().unwrap_or("");
        let oa = group_order.get(ga).copied().unwrap_or(0);
        let ob = group_order.get(gb).copied().unwrap_or(0);
        oa.cmp(&ob).then_with(|| {
            let ra = if a.id.starts_with("5h") { 0 } else { 1 };
            let rb = if b.id.starts_with("5h") { 0 } else { 1 };
            ra.cmp(&rb)
        })
    });

    // Alias the busiest five-hour window to bare `5h` while preserving its `group`.
    if let Some((busiest_idx, _)) = windows
        .iter()
        .enumerate()
        .filter(|(_, w)| w.id.starts_with("5h:"))
        .max_by(|(_, a), (_, b)| {
            a.percent
                .partial_cmp(&b.percent)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    {
        windows[busiest_idx].id = "5h".to_string();
    }

    Some(windows)
}

/// Detect explicit unavailable / not-signed-in / 503 answers on Antigravity's `/usage` screen.
pub fn detect_agy_usage_unavailable(screen: &str) -> Option<String> {
    let clean = warmstart_pty::strip_ansi_str(screen);
    let lower = clean.to_ascii_lowercase();
    if lower.contains("currently unavailable")
        || lower.contains("quota not available")
        || lower.contains("usage unavailable")
        || lower.contains("service is currently unavailable")
        || lower.contains("unavailable (code 503)")
    {
        return Some(
            "Antigravity CLI reported quota usage as currently unavailable.".to_string(),
        );
    }
    if lower.contains("not signed in")
        || lower.contains("sign in required")
        || lower.contains("please sign in")
    {
        return Some("Antigravity CLI reported that no account is signed in.".to_string());
    }
    None
}

#[derive(Default)]
struct AgyDecoder {
    /// Did this turn end with a completed `agent_response`/`finish` step? (t1349 ← t1338)
    last_step_completed_response: bool,
    /// Currently streaming a thought/thinking block so consecutive deltas don't repeat `start: true`.
    in_thinking: bool,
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
                self.in_thinking = false;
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
                let assistant_text = ["text_delta", "text"]
                    .iter()
                    .find_map(|k| str_of(step, k).filter(|t| !t.is_empty()));
                let thought_text = ["thought_delta", "thought"]
                    .iter()
                    .find_map(|k| str_of(step, k).filter(|t| !t.is_empty()));
                if matches!(step_type, "thought" | "thinking")
                    || (assistant_text.is_none() && thought_text.is_some())
                {
                    events.push(StreamEvent::Thinking {
                        tokens: 0,
                        start: !self.in_thinking,
                    });
                    self.in_thinking = true;
                } else if let Some(t) = assistant_text {
                    self.in_thinking = false;
                    events.push(StreamEvent::text(t));
                } else if step_type == "tool" && state == "ACTIVE" {
                    self.in_thinking = false;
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
                self.in_thinking = false;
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
