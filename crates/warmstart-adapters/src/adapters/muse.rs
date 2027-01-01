//! `muse-code` — Meta's Muse Code CLI. Mirrors `src/daemon/adapters/muse-code.ts`.
//!
//! ⚠️ Binary resolution here is plain PATH lookup through [`PlanContext`]; the TypeScript adapter's
//! launcher-version discovery (`museBinary`) and its POSIX host-script wrapper are not ported yet.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{Datelike, Local, NaiveTime, TimeZone};
use serde_json::{Map, Value};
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
            autocompact_ceiling: Verified::documented(
                true,
                "2026-12-28",
                "muse exec --help documents --context-compaction-soft-threshold and --context-compaction-hard-threshold",
            ),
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
                usage_refresh: Some(UsageRefresh {
                    command: "/usage ".into(),
                    ready_ms: 14_000,
                    settle_ms: 18_000,
                    answer: Some(UsageRefreshAnswer::Screen),
                    cols: Some(100),
                    rows: Some(30),
                    submit_delay_ms: Some(400),
                }),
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
        if let Some(pct) = req.autocompact_ceiling_pct {
            let clamped = pct.clamp(50, 95);
            let hard = clamped as f64 / 100.0;
            let soft = (hard - 0.05).max(0.45);
            args.extend([
                s("--context-compaction-soft-threshold"),
                format!("{soft:.2}"),
                s("--context-compaction-hard-threshold"),
                format!("{hard:.2}"),
            ]);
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

    fn parse_usage_screen(&self, screen: &str, now_ms: i64) -> Option<Vec<QuotaWindow>> {
        parse_muse_usage_screen(screen, now_ms)
    }

    fn usage_unavailable(&self, screen: &str) -> Option<String> {
        detect_muse_usage_unavailable(screen)
    }

    fn usage_probe_refusal(&self, isolation_root: &Path) -> Option<&'static str> {
        // Starting the TUI without an account opens Meta's device sign-in in the browser.
        let credential = config_home(isolation_root).join("muse").join("auth.json");
        (!credential.metadata().is_ok_and(|file| file.is_file() && file.len() > 0))
            .then_some("Muse Code needs sign-in before it can report quota.")
    }

    fn trust_directory(&self, isolation_root: &Path, dir: &Path) {
        let file = config_home(isolation_root).join("muse").join("trust.json");
        let mut existing = Map::new();
        if file.exists() {
            let Ok(raw) = std::fs::read_to_string(&file) else {
                return;
            };
            let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
                return;
            };
            existing = map;
        } else {
            existing.insert("schema_version".to_string(), Value::from(1));
        }

        let key = muse_trust_key(dir);
        let mut projects = existing
            .get("projects")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if projects
            .get(&key)
            .and_then(|v| v.get("decision"))
            .and_then(Value::as_str)
            == Some("trusted")
        {
            return;
        }
        let mut entry = projects
            .get(&key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        entry.insert("decision".to_string(), Value::String("trusted".to_string()));
        projects.insert(key, Value::Object(entry));
        existing.insert("projects".to_string(), Value::Object(projects));

        if let Some(parent) = file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(serialized) = serde_json::to_string_pretty(&Value::Object(existing)) {
            let _ = std::fs::write(&file, serialized);
        }
    }

    fn install_hint(&self) -> Option<&'static str> {
        if cfg!(windows) {
            Some("Run in PowerShell: irm https://dev.meta.ai/install.ps1 | iex")
        } else {
            None
        }
    }

    fn first_run(&self) -> Option<crate::spec::AdapterFirstRun> {
        Some(crate::spec::AdapterFirstRun {
            argv: Vec::new(),
            completed_key: "projects".into(),
            reason: "This account is signed in, but Muse Code has not been told it trusts the \
                     folder this worker's projectless sessions open in. That question only appears \
                     in a real terminal, it swallows anything typed at it until it is answered, \
                     and until then the /usage probe reads nothing while scheduled work carries on \
                     unaffected."
                .into(),
        })
    }
}

fn muse_trust_key(dir: &Path) -> String {
    if cfg!(windows) {
        if let Ok(canon) = std::fs::canonicalize(dir) {
            return canon.to_string_lossy().into_owned();
        }
    }
    dir.to_string_lossy().into_owned()
}

// --------------------------------------------------------------------------- /usage screen parser

fn has_word_ci(haystack: &str, word: &str) -> bool {
    let h_bytes = haystack.as_bytes();
    let w_bytes = word.as_bytes();
    let w_len = w_bytes.len();
    if w_len == 0 || w_len > h_bytes.len() {
        return false;
    }
    for start in 0..=(h_bytes.len() - w_len) {
        if h_bytes[start..start + w_len].eq_ignore_ascii_case(w_bytes) {
            let before_ok = start == 0
                || (!h_bytes[start - 1].is_ascii_alphanumeric() && h_bytes[start - 1] != b'_');
            let after_idx = start + w_len;
            let after_ok = after_idx == h_bytes.len()
                || (!h_bytes[after_idx].is_ascii_alphanumeric() && h_bytes[after_idx] != b'_');
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

fn find_last_muse_row(screen: &str, heading: &str) -> Option<(f64, Option<String>)> {
    let h_lower = heading.to_ascii_lowercase();
    let h_len = h_lower.len();
    let bytes = screen.as_bytes();
    let mut last: Option<(f64, Option<String>)> = None;
    let mut i = 0usize;

    while i + h_len <= bytes.len() {
        if !screen[i..].is_char_boundary(h_len) {
            i += 1;
            continue;
        }
        if screen[i..i + h_len].eq_ignore_ascii_case(&h_lower) {
            let before_ok =
                i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_';
            let after_h = i + h_len;
            if before_ok && after_h < bytes.len() && bytes[after_h].is_ascii_whitespace() {
                let after_ws = screen[after_h..].trim_start();
                let num_len = after_ws
                    .bytes()
                    .take_while(|b| b.is_ascii_digit() || *b == b'.')
                    .count();
                if num_len > 0 {
                    let num_str = &after_ws[..num_len];
                    if let Ok(percent) = num_str.parse::<f64>() {
                        let tail = after_ws[num_len..].trim_start();
                        if let Some(after_pct) = tail.strip_prefix('%') {
                            let tail2 = after_pct.trim_start();
                            if tail2.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("used")) {
                                let after_used = &tail2[4..];
                                let reset_text = parse_muse_reset_clause(after_used);
                                last = Some((percent, reset_text));
                            }
                        }
                    }
                }
            }
        }
        i += 1;
        while i < bytes.len() && !screen.is_char_boundary(i) {
            i += 1;
        }
    }
    last
}

fn parse_muse_reset_clause(after_used: &str) -> Option<String> {
    let trimmed = after_used.trim_start();
    let after_dot = trimmed.strip_prefix('·')?.trim_start();
    if !after_dot.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("resets")) {
        return None;
    }
    let rest = after_dot[6..].trim_start();
    // Accept either `at H:MM [AP]M` or `Mon DD at H:MM [AP]M`.
    let lower = rest.to_ascii_lowercase();
    if lower.starts_with("at ") {
        let time_len = extract_clock_prefix(&rest[3..])?;
        return Some(rest[..3 + time_len].trim().to_string());
    }
    if let Some(at_pos) = lower.find(" at ") {
        if at_pos <= 16 {
            let after_at = &rest[at_pos + 4..];
            let time_len = extract_clock_prefix(after_at)?;
            return Some(rest[..at_pos + 4 + time_len].trim().to_string());
        }
    }
    None
}

fn extract_clock_prefix(s: &str) -> Option<usize> {
    let trimmed_offset = s.len() - s.trim_start().len();
    let work = &s[trimmed_offset..];
    let h_len = work.bytes().take_while(|b| b.is_ascii_digit()).count();
    if h_len == 0 || h_len > 2 {
        return None;
    }
    if work.as_bytes().get(h_len) != Some(&b':') {
        return None;
    }
    let rest = &work[h_len + 1..];
    let m_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if m_len != 2 {
        return None;
    }
    let mut end = h_len + 1 + m_len;
    let after_time = &work[end..];
    let ws = after_time.len() - after_time.trim_start().len();
    let mer = &after_time[ws..];
    if mer
        .get(..2)
        .is_some_and(|p| p.eq_ignore_ascii_case("AM") || p.eq_ignore_ascii_case("PM"))
    {
        end += ws + 2;
    }
    Some(trimmed_offset + end)
}

fn parse_muse_reset_time(text: &str, now: i64) -> Option<i64> {
    let lower = text.to_ascii_lowercase();
    let at_pos = lower.find("at ").map(|p| p + 3).unwrap_or(0);
    let clock_part = text[at_pos..].trim();
    let (h_str, rest) = clock_part.split_once(':')?;
    let mut hour = h_str.trim().parse::<u32>().ok()?;
    let m_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if m_len != 2 {
        return None;
    }
    let minute = rest.get(..2)?.parse::<u32>().ok()?;
    let meridiem = rest.get(2..)?.trim().to_ascii_uppercase();
    if meridiem == "PM" && hour != 12 {
        hour += 12;
    } else if meridiem == "AM" && hour == 12 {
        hour = 0;
    }
    if hour > 23 || minute > 59 {
        return None;
    }
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let base = Local
        .timestamp_millis_opt(now)
        .single()
        .unwrap_or_else(Local::now);

    let date_prefix = if at_pos >= 3 {
        text[..at_pos - 3].trim()
    } else {
        ""
    };
    if !date_prefix.is_empty() {
        let mut parts = date_prefix.split_whitespace();
        let mon_str = parts.next()?.to_ascii_lowercase();
        let day_str = parts.next()?;
        let month = match mon_str.get(..3)? {
            "jan" => 1,
            "feb" => 2,
            "mar" => 3,
            "apr" => 4,
            "may" => 5,
            "jun" => 6,
            "jul" => 7,
            "aug" => 8,
            "sep" => 9,
            "oct" => 10,
            "nov" => 11,
            "dec" => 12,
            _ => return None,
        };
        let day = day_str.parse::<u32>().ok()?;
        let year = base.year();
        let candidate = chrono::NaiveDate::from_ymd_opt(year, month, day)?.and_time(time);
        let mut at = Local
            .from_local_datetime(&candidate)
            .earliest()
            .map(|dt| dt.timestamp_millis())?;
        if at < now - 180 * 86_400_000 {
            let next_year = chrono::NaiveDate::from_ymd_opt(year + 1, month, day)?.and_time(time);
            at = Local
                .from_local_datetime(&next_year)
                .earliest()
                .map(|dt| dt.timestamp_millis())?;
        }
        return Some(at);
    }

    let today_dt = base.date_naive().and_time(time);
    let today_ms = Local
        .from_local_datetime(&today_dt)
        .earliest()
        .map(|dt| dt.timestamp_millis())?;
    Some(if today_ms > now {
        today_ms
    } else {
        today_ms + 86_400_000
    })
}

/// Parse Muse Code's `/usage` panel (ANSI-stripped, single-line safe, last paint wins).
///
/// Returns quota windows and nothing else.
pub fn parse_muse_usage_screen(screen: &str, now: i64) -> Option<Vec<QuotaWindow>> {
    let clean = warmstart_pty::strip_ansi_str(screen);
    if !has_word_ci(&clean, "Subscription") {
        return None;
    }

    let specs = [("5h", "Muse 5h", "Current"), ("7d", "Muse 7d", "Weekly")];
    let mut windows = Vec::new();
    for (id, label, heading) in specs {
        if let Some((percent, reset_clause)) = find_last_muse_row(&clean, heading) {
            if !percent.is_finite() {
                continue;
            }
            let resets_at = reset_clause
                .as_deref()
                .and_then(|clause| parse_muse_reset_time(clause, now));
            windows.push(QuotaWindow {
                id: id.to_string(),
                label: label.to_string(),
                percent,
                resets_at,
                group: None,
                duration_ms: None,
            });
        }
    }

    if windows.is_empty() {
        None
    } else {
        Some(windows)
    }
}

/// Detect explicit unavailable / not-signed-in answers on Muse Code's `/usage` screen.
pub fn detect_muse_usage_unavailable(screen: &str) -> Option<String> {
    let clean = warmstart_pty::strip_ansi_str(screen);
    let lower = clean.to_ascii_lowercase();
    if lower.contains("currently unavailable") || lower.contains("usage unavailable") {
        return Some("Muse Code reported quota usage as currently unavailable.".to_string());
    }
    if lower.contains("not signed in") || lower.contains("please sign in") {
        return Some("Muse Code reported that no account is signed in.".to_string());
    }
    None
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
