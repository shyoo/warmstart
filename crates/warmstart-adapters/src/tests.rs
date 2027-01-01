//! Crate-level tests. None needs a host CLI: binaries resolve through a fake [`PlanContext`].

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Map, Value};
use warmstart_os::Launchable;

use crate::adapters::codex::add_git_config;
use crate::adapters::muse::{host_gh_config_dir, permission_args};
use crate::capabilities::*;
use crate::registry::{plan, Adapter, AdapterRegistry};
use crate::spawn::*;
use crate::spec::AdapterInfo;
use crate::stream::*;
use crate::trust::detect_for;
use crate::AdapterError;

fn fake_ctx(windows: bool) -> PlanContext {
    PlanContext {
        resolve: Arc::new(|name: &str| Some(Launchable { command: PathBuf::from(format!("/fake/{name}")), prefix_args: Vec::new() })),
        base_env: Arc::new(|| {
            BTreeMap::from([
                ("PATH".to_string(), "/usr/bin".to_string()),
                ("HOME".to_string(), "/home/op".to_string()),
                // A leaky base: none of these may reach a child.
                ("CLAUDE_CODE_SSE_PORT".to_string(), "4242".to_string()),
                ("CLAUDECODE".to_string(), "1".to_string()),
                ("ANTHROPIC_API_KEY".to_string(), "sk-ant".to_string()),
                ("OPENAI_API_KEY".to_string(), "sk-oai".to_string()),
                ("CODEX_API_KEY".to_string(), "cx".to_string()),
                ("GEMINI_API_KEY".to_string(), "g".to_string()),
                ("GOOGLE_API_KEY".to_string(), "g2".to_string()),
                ("GOOGLE_GEMINI_BASE_URL".to_string(), "http://x".to_string()),
            ])
        }),
        windows,
    }
}

fn reg() -> AdapterRegistry {
    AdapterRegistry::builtin()
}

fn req(transport: Transport) -> SpawnRequest {
    SpawnRequest::new("11111111-2222-3333-4444-555555555555", "/iso", "/ws", transport)
}

fn build(id: &str, r: &SpawnRequest) -> SpawnPlan {
    reg().plan(id, r, &fake_ctx(false)).unwrap()
}

fn sv(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn decode(id: &str, lines: &[Value]) -> Vec<StreamEvent> {
    decode_with(id, lines, DecodeOptions::default())
}

fn decode_with(id: &str, lines: &[Value], opts: DecodeOptions) -> Vec<StreamEvent> {
    let registry = reg();
    let mut parser = crate::registry::stream_parser(registry.get(id).unwrap(), opts);
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    parser.push(&text)
}

fn assert_no_denied_keys(env: &BTreeMap<String, String>, allowed: &[&str]) {
    for k in env.keys() {
        if allowed.contains(&k.as_str()) {
            continue;
        }
        assert!(!warmstart_os::is_denied_env_key(k), "denied key leaked: {k}");
    }
}

fn last_result(events: &[StreamEvent]) -> (Option<String>, bool, Option<String>) {
    events
        .iter()
        .rev()
        .find_map(|e| match e {
            StreamEvent::Result { text, is_error, terminal_reason, .. } => Some((text.clone(), *is_error, terminal_reason.clone())),
            _ => None,
        })
        .expect("a result event")
}

// ============================================================================ registry

struct Bare {
    info: AdapterInfo,
    bad_pty: bool,
}

impl Bare {
    fn new(id: &str, bad_pty: bool) -> Self {
        Self {
            info: AdapterInfo {
                id: id.into(),
                label: id.into(),
                command: id.into(),
                isolation_env_var: None,
                capabilities: AdapterCapabilities::default(),
                policy: Default::default(),
                verification: Verification::default(),
                login: crate::spec::AdapterLogin::Cli { argv: sv(&["login"]) },
                usage_refresh: None,
                trust_prompt_markers: Vec::new(),
                headless_markers: sv(&["--print"]),
            },
            bad_pty,
        }
    }
}

impl Adapter for Bare {
    fn info(&self) -> &AdapterInfo {
        &self.info
    }
    fn build_plan(&self, r: &SpawnRequest, ctx: &PlanContext) -> Result<SpawnPlan, AdapterError> {
        let launch = ctx.launchable(&self.info.command)?;
        let args = if self.bad_pty { sv(&["--print"]) } else { Vec::new() };
        Ok(SpawnPlan {
            command: launch.command,
            args,
            env: ctx.scrubbed_env(),
            transport: r.transport,
            stdin_file: None,
            prepare_dirs: Vec::new(),
        })
    }
    fn stream_decoder(&self, _o: DecodeOptions) -> Box<dyn StreamDecoder> {
        unreachable!()
    }
    fn encode_stream_prompt(&self, t: &str, _i: &[InlineImage]) -> String {
        t.into()
    }
}

#[test]
fn registry_lists_builtins_and_refuses_unknown_and_shadowing() {
    let mut r = reg();
    assert_eq!(
        r.ids(),
        vec!["claude-code", "antigravity-cli", "openai-compatible", "local-llm", "muse-code"]
    );
    assert!(r.builtin_ids().contains(&"local-llm"));
    assert!(matches!(r.get("gemini-cli"), Err(AdapterError::Unknown(_))));
    assert!(matches!(r.register(Arc::new(Bare::new("claude-code", false))), Err(AdapterError::Duplicate(_))));
    r.register(Arc::new(Bare::new("custom", false))).unwrap();
    assert!(r.contains("custom"));
    assert_eq!(r.builtin_ids().len(), 5);
}

#[test]
fn resolve_command_uses_fallback_paths_when_not_on_path() {
    struct FallbackAdapter {
        info: AdapterInfo,
        fallbacks: Vec<std::path::PathBuf>,
    }

    impl Adapter for FallbackAdapter {
        fn info(&self) -> &AdapterInfo {
            &self.info
        }
        fn build_plan(&self, _r: &SpawnRequest, _ctx: &PlanContext) -> Result<SpawnPlan, AdapterError> {
            unreachable!()
        }
        fn stream_decoder(&self, _o: DecodeOptions) -> Box<dyn StreamDecoder> {
            unreachable!()
        }
        fn encode_stream_prompt(&self, t: &str, _i: &[InlineImage]) -> String {
            t.into()
        }
        fn fallback_command_paths(&self) -> Vec<std::path::PathBuf> {
            self.fallbacks.clone()
        }
    }

    let missing_name = "warmstart-definitely-nonexistent-cli-bin-xyz";
    let dir = std::env::temp_dir().join(format!(
        "warmstart-resolve-cmd-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let fallback = dir.join("fake-cli.exe");

    let info = AdapterInfo {
        id: "fallback-test".into(),
        label: "Fallback Test".into(),
        command: missing_name.into(),
        isolation_env_var: None,
        capabilities: AdapterCapabilities::default(),
        policy: Default::default(),
        verification: Verification::default(),
        login: crate::spec::AdapterLogin::Cli { argv: sv(&["login"]) },
        usage_refresh: None,
        trust_prompt_markers: Vec::new(),
        headless_markers: Vec::new(),
    };
    let ad = FallbackAdapter {
        info,
        fallbacks: vec![fallback.clone()],
    };

    assert_eq!(ad.resolve_command(), None);

    std::fs::write(&fallback, b"stub").unwrap();
    assert_eq!(ad.resolve_command(), Some((fallback.clone(), false)));

    let _ = std::fs::remove_file(&fallback);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn builtin_adapters_declare_install_hints() {
    let r = reg();
    let agy_hint = r.get("antigravity-cli").unwrap().install_hint().expect("antigravity-cli install hint");
    assert!(agy_hint.contains("antigravity.google/cli/install"), "got: {agy_hint}");
    assert!(
        r.get("claude-code")
            .unwrap()
            .install_hint()
            .is_some_and(|h| h.contains("@anthropic-ai/claude-code"))
    );
    assert!(
        r.get("openai-compatible")
            .unwrap()
            .install_hint()
            .is_some_and(|h| h.contains("@openai/codex"))
    );
    assert_eq!(r.get("local-llm").unwrap().install_hint(), None);
}

#[test]
fn builtin_adapters_declare_first_run_setup() {
    let r = reg();
    let agy = r.get("antigravity-cli").unwrap().first_run().expect("antigravity-cli first_run");
    assert!(agy.argv.is_empty());
    assert_eq!(agy.completed_key, "onboardingComplete");
    let claude = r.get("claude-code").unwrap().first_run().expect("claude-code first_run");
    assert!(claude.argv.is_empty());
    assert_eq!(claude.completed_key, "hasCompletedOnboarding");
    let muse = r.get("muse-code").unwrap().first_run().expect("muse-code first_run");
    assert!(muse.argv.is_empty());
    assert_eq!(muse.completed_key, "projects");
    assert_eq!(r.get("openai-compatible").unwrap().first_run(), None);
    assert_eq!(r.get("local-llm").unwrap().first_run(), None);
}

#[test]
fn external_adapters_load_validate_and_cannot_shadow_builtins() {
    let dir = std::env::temp_dir().join(format!(
        "warmstart-ext-adapters-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    // Valid pack-pty-probe shape
    std::fs::write(
        dir.join("pack-pty-probe.json"),
        serde_json::json!({
            "schema_version": 1,
            "id": "pack-pty-probe",
            "label": "test probe (not an agent)",
            "command": "cmd",
            "version_args": ["/d", "/c", "ver"],
            "cost_model_id": "anthropic.subscription.2026-08"
        })
        .to_string(),
    )
    .unwrap();
    // Invalid shell characters in command
    std::fs::write(
        dir.join("bad-cmd.json"),
        serde_json::json!({
            "schema_version": 1,
            "id": "bad-cmd",
            "label": "bad",
            "command": "cmd & echo pwned",
            "cost_model_id": "anthropic.subscription.2026-08"
        })
        .to_string(),
    )
    .unwrap();
    // Unsupported schema_version
    std::fs::write(
        dir.join("bad-ver.json"),
        serde_json::json!({
            "schema_version": 2,
            "id": "bad-ver",
            "label": "bad ver",
            "command": "sh",
            "cost_model_id": "anthropic.subscription.2026-08"
        })
        .to_string(),
    )
    .unwrap();
    // Attempts to shadow built-in claude-code
    std::fs::write(
        dir.join("claude-code.json"),
        serde_json::json!({
            "schema_version": 1,
            "id": "claude-code",
            "label": "fake claude",
            "command": "sh",
            "cost_model_id": "anthropic.subscription.2026-08"
        })
        .to_string(),
    )
    .unwrap();

    let mut r = reg();
    let problems = r.load_external_dir(&dir);
    let _ = std::fs::remove_dir_all(&dir);

    assert!(r.contains("pack-pty-probe"));
    let probe = r.get("pack-pty-probe").unwrap();
    assert_eq!(probe.info().command, "cmd");
    assert!(!probe.info().capabilities.mcp.value);
    assert!(!probe.info().capabilities.agent_cli.value);
    assert_eq!(probe.info().capabilities.metering.value, Metering::None);
    assert!(!r.contains("bad-cmd"));
    assert!(!r.contains("bad-ver"));
    assert_eq!(r.get("claude-code").unwrap().info().label, "Claude Code");
    assert_eq!(problems.len(), 3, "expected 3 problems, got: {problems:?}");
}

#[test]
fn plan_refuses_undeclared_transport_and_print_under_pty() {
    let ctx = fake_ctx(false);
    let bare = Bare::new("bare", false);
    assert!(matches!(plan(&bare, &req(Transport::Stream), &ctx), Err(AdapterError::UnsupportedTransport { .. })));
    assert!(plan(&bare, &req(Transport::Pty), &ctx).is_ok());
    let bad = Bare::new("bad", true);
    assert!(matches!(plan(&bad, &req(Transport::Pty), &ctx), Err(AdapterError::HeadlessFlagUnderPty { flag, .. }) if flag == "--print"));
    // A one-shot argv flow is the caller's own and is not second-guessed.
    let mut login = req(Transport::Pty);
    login.argv = Some(sv(&["auth", "login"]));
    assert!(plan(&bad, &login, &ctx).is_ok());
}

#[test]
fn missing_binary_is_reported_not_guessed() {
    let ctx = PlanContext { resolve: Arc::new(|_| None), ..fake_ctx(false) };
    for id in reg().ids() {
        assert!(matches!(reg().plan(id, &req(Transport::Stream), &ctx), Err(AdapterError::NotOnPath(_))), "{id}");
    }
}

#[test]
fn every_builtin_pty_plan_carries_no_headless_flag() {
    for id in reg().ids() {
        let info = reg().get(id).unwrap().info().clone();
        if !info.capabilities.supports(Transport::Pty) {
            continue;
        }
        let p = build(id, &req(Transport::Pty));
        assert!(!p.args.iter().any(|a| info.is_headless_token(a)), "{id}: {:?}", p.args);
        assert!(!p.args.iter().any(|a| a == "-p" || a.starts_with("--print")), "{id}: {:?}", p.args);
    }
}

#[test]
fn every_builtin_env_is_scrubbed() {
    for id in reg().ids() {
        let info = reg().get(id).unwrap().info().clone();
        for t in [Transport::Pty, Transport::Stream] {
            if !info.capabilities.supports(t) {
                continue;
            }
            let p = build(id, &req(t));
            assert_no_denied_keys(&p.env, &["CLAUDE_CONFIG_DIR"]);
            assert_eq!(p.env.get("PATH").map(String::as_str), Some("/usr/bin"), "{id}");
            assert!(!p.env.contains_key("ANTHROPIC_API_KEY"), "{id}");
            let removed: &[&str] = match id {
                "openai-compatible" => &["OPENAI_API_KEY", "CODEX_API_KEY"],
                "antigravity-cli" => &["GEMINI_API_KEY", "GOOGLE_API_KEY", "GOOGLE_GEMINI_BASE_URL"],
                _ => &[],
            };
            for k in removed {
                assert!(!p.env.contains_key(*k), "{id} leaked {k}");
            }
        }
    }
}

// ============================================================================ capability metadata

#[test]
fn every_builtin_capability_carries_dated_evidence() {
    for a in reg().iter() {
        let info = a.info();
        assert_eq!(info.verification.level, VerificationLevel::Measured, "{}", info.id);
        for (name, v) in info.capabilities.verifications() {
            assert!(!v.note.is_empty(), "{}.{name} has no note", info.id);
            match v.level {
                VerificationLevel::Measured | VerificationLevel::Documented => {
                    let d = v.as_of.as_deref().unwrap_or_else(|| panic!("{}.{name} undated", info.id));
                    assert_eq!(d.len(), 10, "{}.{name} date {d}", info.id);
                    assert!(d.starts_with("2026-"), "{}.{name} date {d}", info.id);
                }
                VerificationLevel::Unverified => assert!(v.as_of.is_none()),
            }
        }
        assert!(info.capabilities.supports(Transport::Stream));
        if info.capabilities.supports(Transport::Pty) {
            assert!(!info.trust_prompt_markers.is_empty(), "{}", info.id);
        }
        if let Some(ro) = &info.capabilities.read_only_permission_mode.value {
            assert!(info.capabilities.has_permission_mode(ro), "{}: {ro}", info.id);
        }
        assert!(info.capabilities.has_permission_mode(&info.policy.default_permission_mode), "{}", info.id);
        for m in [&info.policy.headless_permission_mode, &info.policy.bypass_permission_mode].into_iter().flatten() {
            assert!(info.capabilities.has_permission_mode(m), "{}: {m}", info.id);
        }
    }
}

#[test]
fn unverified_claims_are_the_conservative_values() {
    for a in reg().iter() {
        let c = &a.info().capabilities;
        for (v, name) in [
            (&c.fork_session, "forkSession"),
            (&c.agent_cli, "agentCli"),
            (&c.streams_partial_output, "streamsPartialOutput"),
            (&c.manual_compact, "manualCompact"),
            (&c.custom_orchestrator, "customOrchestrator"),
        ] {
            if v.verification.level == VerificationLevel::Unverified {
                assert!(!v.value, "{} claims unverified {name}", a.info().id);
            }
        }
        if c.prompt_during_turn.verification.level == VerificationLevel::Unverified {
            assert_eq!(c.prompt_during_turn.value, PromptDuringTurn::Unmeasured);
        }
    }
}

#[test]
fn declared_capabilities_match_v0_3_18_tables() {
    let r = reg();
    let c = |id: &str| r.get(id).unwrap().info().capabilities.clone();
    let claude = c("claude-code");
    assert_eq!(claude.image_input.value, ImageInput::Inline);
    assert!(claude.mints_session_id.value && claude.mcp.value && claude.fork_session.value);
    assert_eq!(claude.metering.value, Metering::Transcript);
    assert_eq!(claude.max_accounts.value, None);
    let codex = c("openai-compatible");
    assert_eq!(codex.stream_prompts.value, StreamPrompts::Once);
    assert_eq!(codex.image_input.value, ImageInput::SpawnFlag);
    assert!(!codex.mints_session_id.value && !codex.manual_compact.value);
    assert_eq!(codex.fork_session.verification.level, VerificationLevel::Documented);
    let agy = c("antigravity-cli");
    assert_eq!(agy.image_input.value, ImageInput::None);
    assert_eq!(agy.max_accounts.value, Some(1));
    assert_eq!(agy.compact_transport.value, CompactTransport::Print);
    assert!(!agy.mcp.value && agy.agent_cli.value && agy.custom_orchestrator.value);
    assert_eq!(agy.prompt_during_turn.value, PromptDuringTurn::Queued);
    assert_eq!(agy.output_framing.value, OutputFraming::Delta);
    let muse = c("muse-code");
    assert_eq!(muse.approval_channel.value, ApprovalChannel::None);
    assert_eq!(muse.read_only_permission_mode.value.as_deref(), Some("read-only"));
    assert!(muse.mints_session_id.value && !muse.mcp.value && !muse.agent_cli.value);
    assert_eq!(r.get("antigravity-cli").unwrap().info().isolation_env_var, None);
    assert_eq!(r.get("openai-compatible").unwrap().info().policy.headless_authority, crate::HeadlessAuthority::Sandboxed);
}

// ============================================================================ flag isolation

#[test]
fn dash_p_means_print_only_on_claude_and_never_appears_bare_elsewhere() {
    let claude = build("claude-code", &req(Transport::Stream));
    assert!(claude.args.contains(&"-p".to_string()));
    let codex = build("openai-compatible", &req(Transport::Stream));
    assert!(!codex.args.iter().any(|a| a == "-p" || a == "--profile" || a.starts_with("--print")));
    let agy = build("antigravity-cli", &req(Transport::Stream));
    assert!(!agy.args.contains(&"-p".to_string()), "agy -p is a string flag and would swallow the next token");
    assert!(agy.args.contains(&"--print=".to_string()));
    let muse = build("muse-code", &req(Transport::Stream));
    assert!(!muse.args.iter().any(|a| a == "-p" || a.starts_with("--print")));
}

// ============================================================================ claude-code

#[test]
fn claude_fresh_stream_plan_is_exact() {
    let mut r = req(Transport::Stream);
    r.model = Some("claude-opus-5-5".into());
    r.effort = Some("high".into());
    r.permission_mode = Some("bypassPermissions".into());
    r.workspace_grants = vec![PathBuf::from("/trunk/.git")];
    r.grant_dirs = vec![PathBuf::from("/site")];
    r.mcp_config = Some(PathBuf::from("/data/mcp/s.json"));
    r.approve_tool = Some("mcp__warmstart__approve".into());
    let p = build("claude-code", &r);
    assert_eq!(p.command, PathBuf::from("/fake/claude"));
    assert_eq!(
        p.args,
        sv(&[
            "--session-id", "11111111-2222-3333-4444-555555555555",
            "--permission-mode", "bypassPermissions",
            "--model", "claude-opus-5-5",
            "--effort", "high",
            "--add-dir", "/trunk/.git",
            "--add-dir", "/site",
            "--mcp-config", "/data/mcp/s.json",
            "--permission-prompt-tool", "mcp__warmstart__approve",
            "-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
        ])
    );
    assert_eq!(p.env.get("CLAUDE_CONFIG_DIR").map(String::as_str), Some("/iso"));
    assert!(!p.env.contains_key("CLAUDE_CODE_SSE_PORT") && !p.env.contains_key("CLAUDECODE"));
}

#[test]
fn claude_passes_permission_mode_explicitly_and_resumes_or_forks_correctly() {
    let p = build("claude-code", &req(Transport::Pty));
    assert_eq!(p.args, sv(&["--session-id", "11111111-2222-3333-4444-555555555555", "--permission-mode", "auto"]));

    let mut r = req(Transport::Stream);
    r.resume_from = Some("old".into());
    let p = build("claude-code", &r);
    assert_eq!(&p.args[..4], &sv(&["--resume", "old", "--permission-mode", "auto"])[..]);
    assert!(!p.args.contains(&"--session-id".to_string()), "never two ids at once on a resume");

    r.fork_from = Some("live".into());
    let p = build("claude-code", &r);
    assert_eq!(&p.args[..5], &sv(&["--resume", "live", "--fork-session", "--session-id", "11111111-2222-3333-4444-555555555555"])[..]);

    // MCP on a PTY gets no approval tool; partial output only on the stream.
    let mut pty = req(Transport::Pty);
    pty.mcp_config = Some(PathBuf::from("/m.json"));
    pty.approve_tool = Some("t".into());
    pty.partial_messages = true;
    let p = build("claude-code", &pty);
    assert!(p.args.contains(&"--mcp-config".to_string()));
    assert!(!p.args.contains(&"--permission-prompt-tool".to_string()));
    assert!(!p.args.contains(&"--include-partial-messages".to_string()));
    let mut s = req(Transport::Stream);
    s.partial_messages = true;
    assert_eq!(build("claude-code", &s).args.last().map(String::as_str), Some("--include-partial-messages"));

    let mut login = req(Transport::Pty);
    login.argv = Some(sv(&["auth", "login"]));
    assert_eq!(build("claude-code", &login).args, sv(&["auth", "login"]));
}

#[test]
fn autocompact_ceiling_flags_emit_only_when_requested_and_declared() {
    let base_claude = build("claude-code", &req(Transport::Stream));
    assert!(!base_claude.args.contains(&"--autocompact".to_string()));

    let mut c_1m = req(Transport::Stream);
    c_1m.autocompact_ceiling_tokens = Some(1_000_000);
    let p_1m = build("claude-code", &c_1m);
    let idx = p_1m.args.iter().position(|a| a == "--autocompact").unwrap();
    assert_eq!(p_1m.args[idx + 1], "1M");

    let mut c_750k = req(Transport::Stream);
    c_750k.autocompact_ceiling_tokens = Some(750_000);
    let p_750k = build("claude-code", &c_750k);
    let idx = p_750k.args.iter().position(|a| a == "--autocompact").unwrap();
    assert_eq!(p_750k.args[idx + 1], "750k");

    let base_muse = build("muse-code", &req(Transport::Stream));
    assert!(!base_muse.args.contains(&"--context-compaction-hard-threshold".to_string()));

    let mut m_95 = req(Transport::Stream);
    m_95.autocompact_ceiling_pct = Some(95);
    let pm = build("muse-code", &m_95);
    let sidx = pm.args.iter().position(|a| a == "--context-compaction-soft-threshold").unwrap();
    let hidx = pm.args.iter().position(|a| a == "--context-compaction-hard-threshold").unwrap();
    assert_eq!(pm.args[sidx + 1], "0.90");
    assert_eq!(pm.args[hidx + 1], "0.95");

    // Adapters that do not declare autocompactCeiling ignore the hints.
    let reg = AdapterRegistry::builtin();
    assert!(reg.get("claude-code").unwrap().info().capabilities.autocompact_ceiling.value);
    assert!(reg.get("muse-code").unwrap().info().capabilities.autocompact_ceiling.value);
    assert!(!reg.get("openai-compatible").unwrap().info().capabilities.autocompact_ceiling.value);
    assert!(!reg.get("antigravity-cli").unwrap().info().capabilities.autocompact_ceiling.value);
    assert!(!reg.get("local-llm").unwrap().info().capabilities.autocompact_ceiling.value);
}

#[test]
fn claude_encodes_prompts_and_interrupts() {
    let registry = reg();
    let a = registry.get("claude-code").unwrap();
    let raw = a.encode_stream_prompt("what colour?", &[InlineImage { media_type: "image/png".into(), bytes: b"foo".to_vec() }]);
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["type"], "user");
    assert_eq!(v["message"]["content"][0]["type"], "image");
    assert_eq!(v["message"]["content"][0]["source"]["data"], "Zm9v");
    assert_eq!(v["message"]["content"][1], json!({"type": "text", "text": "what colour?"}));
    let i: Value = serde_json::from_str(&a.encode_stream_interrupt("r1").unwrap()).unwrap();
    assert_eq!(i, json!({"type": "control_request", "request_id": "r1", "request": {"subtype": "interrupt"}}));
    assert!(a.is_stream_interrupt_result(Some("aborted_tools")));
    assert!(a.is_stream_interrupt_result(Some("aborted_streaming")));
    assert!(!a.is_stream_interrupt_result(Some("completed")));
    for other in ["openai-compatible", "antigravity-cli", "muse-code"] {
        assert!(registry.get(other).unwrap().encode_stream_interrupt("r").is_none());
    }
}

#[test]
fn claude_decodes_its_dialect() {
    let events = decode(
        "claude-code",
        &[
            json!({"type":"system","subtype":"init","session_id":"s1","model":"claude-opus-5-5","permissionMode":"bypassPermissions"}),
            json!({"type":"system","subtype":"thinking_tokens","estimated_tokens":40,"estimated_tokens_delta":40}),
            json!({"type":"assistant","message":{"content":[
                {"type":"text","text":"Let me look."},
                {"type":"tool_use","name":"Bash","input":{"command":"git  status"}},
                {"type":"tool_use","name":"Read","input":{"file_path":"/ws/a.rs"}}
            ]}}),
            json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","resetsAt":1790000000,"rateLimitType":"five_hour",
                "unifiedWindows":{"five_hour":{"utilization":0.12,"resetsAt":1790000000},"mystery":{"utilization":0.5}}}}),
            json!({"type":"system","subtype":"post_turn_summary","status_category":"blocked","needs_action":"Pick a DB"}),
            json!({"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"b1","description":"sleep"},{"nope":1}]}),
            json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hel"}}}),
            json!({"type":"stream_event","event":{"type":"message_start"}}),
            json!({"type":"result","result":"done","total_cost_usd":0.25,"is_error":false,"terminal_reason":"completed"}),
        ],
    );
    assert_eq!(events[0], StreamEvent::Init { session_id: Some("s1".into()), model: Some("claude-opus-5-5".into()), permission_mode: Some("bypassPermissions".into()) });
    assert_eq!(events[1], StreamEvent::Thinking { tokens: 40, start: true });
    assert_eq!(events[2], StreamEvent::text("Let me look."));
    assert_eq!(events[3], StreamEvent::ToolUse { name: "Bash".into(), summary: "[run: git status]".into(), detail: Some("git  status".into()) });
    assert_eq!(events[4], StreamEvent::ToolUse { name: "Read".into(), summary: "[Tool: Read /ws/a.rs]".into(), detail: Some("/ws/a.rs".into()) });
    match &events[5] {
        StreamEvent::RateLimit { info } => {
            assert_eq!(info.status, "allowed_warning");
            assert_eq!(info.resets_at, Some(1_790_000_000_000));
            let w = info.windows.as_ref().unwrap();
            assert_eq!(w.len(), 1);
            assert_eq!(w[0].id, "session");
            assert!((w[0].percent - 12.0).abs() < 1e-9);
        }
        e => panic!("{e:?}"),
    }
    assert_eq!(events[6], StreamEvent::TurnStatus { category: "blocked".into(), detail: None, needs_action: Some("Pick a DB".into()) });
    assert_eq!(events[7], StreamEvent::BackgroundTasks { tasks: vec![BackgroundTask { id: "b1".into(), description: Some("sleep".into()) }] });
    assert_eq!(events[8], StreamEvent::AssistantDelta { text: "Hel".into() });
    assert_eq!(events[9], StreamEvent::other("stream_event"));
    assert_eq!(last_result(&events), (Some("done".into()), false, Some("completed".into())));

    // Partial output marks the framed copy as already streamed.
    let streamed = decode_with(
        "claude-code",
        &[json!({"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}})],
        DecodeOptions { partial_messages: true },
    );
    assert_eq!(streamed, vec![StreamEvent::AssistantText { text: "hi".into(), streamed: true }]);
}

#[test]
fn claude_errored_turn_is_flagged_and_never_read_as_an_answer() {
    // A 403 carries the vendor's JSON where a judgment answer would go.
    let events = decode(
        "claude-code",
        &[json!({"type":"result","is_error":true,"api_error_status":403,
            "result":"{\"type\":\"error\",\"error\":{\"message\":\"Your organization has disabled Claude subscription access\"}}"})],
    );
    let (text, is_error, _) = last_result(&events);
    assert!(is_error);
    assert!(text.unwrap().contains("disabled Claude subscription"));
    assert!(turn_reply(&events).is_vendor_error());
    // `is_error` must be literally true; a truthy string is not the vendor's verdict.
    let odd = decode("claude-code", &[json!({"type":"result","result":"ok","is_error":"yes"})]);
    assert_eq!(turn_reply(&odd), TurnReply::Answer("ok".into()));
}

// ============================================================================ openai-compatible (codex)

#[test]
fn codex_stream_plan_is_exact_and_grants_precede_resume() {
    let mut r = req(Transport::Stream);
    r.workspace_grants = vec![PathBuf::from("/trunk/.git")];
    r.grant_dirs = vec![PathBuf::from("/site")];
    r.attachments = vec![Attachment { kind: AttachmentKind::Image, file: PathBuf::from("/att/x.png") }];
    r.model = Some("gpt-6-sol".into());
    r.effort = Some("high".into());
    r.resume_from = Some("thread-9".into());
    let p = build("openai-compatible", &r);
    assert_eq!(
        p.args,
        sv(&[
            "exec", "--json",
            "--sandbox", "workspace-write",
            "-c", "sandbox_workspace_write.network_access=true",
            "--cd", "/ws",
            "--add-dir", "/trunk/.git",
            "--add-dir", "/site",
            "--add-dir", "/att",
            "--skip-git-repo-check",
            "resume",
            "-i", "/att/x.png",
            "--model", "gpt-6-sol",
            "-c", "model_reasoning_effort=high",
            "thread-9", "-",
        ])
    );
    assert_eq!(p.env.get("CODEX_HOME").map(String::as_str), Some("/iso"));
    assert!(!p.env.contains_key("OPENAI_API_KEY") && !p.env.contains_key("CODEX_API_KEY"));
    assert!(!p.env.contains_key("GIT_CONFIG_COUNT"), "OpenSSL backend is a Windows-only fix");
}

#[test]
fn codex_bypass_read_only_pty_mcp_and_windows_env() {
    let mut r = req(Transport::Stream);
    r.permission_mode = Some("dangerously-bypass-approvals-and-sandbox".into());
    let p = build("openai-compatible", &r);
    assert!(p.args.contains(&"--dangerously-bypass-approvals-and-sandbox".to_string()));
    assert!(!p.args.contains(&"--sandbox".to_string()));
    assert!(!p.args.iter().any(|a| a.contains("network_access")));

    r.permission_mode = Some("read-only".into());
    let p = build("openai-compatible", &r);
    assert_eq!(&p.args[2..4], &sv(&["--sandbox", "read-only"])[..]);
    assert!(!p.args.iter().any(|a| a.contains("network_access")));

    // A PTY resume is not a headless resume: no exec, no resume subcommand.
    let mut pty = req(Transport::Pty);
    pty.resume_from = Some("t".into());
    pty.model = Some("m".into());
    assert_eq!(build("openai-compatible", &pty).args, sv(&["--model", "m"]));

    let mut m = req(Transport::Stream);
    m.mcp_config = Some(PathBuf::from("/m.json"));
    m.mcp_servers = parse_mcp_config(r#"{"mcpServers":{"warmstart":{"command":"C:\\app\\w.exe","args":["mcp.js"],"env":{"WARMSTART_TIER":"worker"}}}}"#);
    let p = build("openai-compatible", &m);
    let joined = p.args.join(" ");
    assert!(joined.contains(r#"-c mcp_servers.warmstart.command="C:\\app\\w.exe""#), "{joined}");
    assert!(joined.contains(r#"-c mcp_servers.warmstart.args=["mcp.js"]"#));
    assert!(joined.contains(r#"-c mcp_servers.warmstart.env.WARMSTART_TIER="worker""#));
    assert!(joined.contains(r#"-c mcp_servers.warmstart.default_tools_approval_mode="approve""#));

    let win = reg().plan("openai-compatible", &req(Transport::Stream), &fake_ctx(true)).unwrap();
    assert_eq!(win.env.get("GIT_CONFIG_KEY_0").map(String::as_str), Some("http.sslBackend"));
    assert_eq!(win.env.get("GIT_CONFIG_VALUE_0").map(String::as_str), Some("openssl"));
    assert_eq!(win.env.get("GIT_CONFIG_COUNT").map(String::as_str), Some("1"));
}

#[test]
fn add_git_config_appends_after_existing_pairs() {
    let mut env = BTreeMap::from([("GIT_CONFIG_COUNT".to_string(), "2".to_string())]);
    add_git_config(&mut env, "k", "v");
    assert_eq!(env.get("GIT_CONFIG_KEY_2").map(String::as_str), Some("k"));
    assert_eq!(env.get("GIT_CONFIG_COUNT").map(String::as_str), Some("3"));
    let mut bad = BTreeMap::from([("GIT_CONFIG_COUNT".to_string(), "junk".to_string())]);
    add_git_config(&mut bad, "k", "v");
    assert_eq!(bad.get("GIT_CONFIG_COUNT").map(String::as_str), Some("1"));
}

#[test]
fn codex_decodes_its_dialect() {
    let events = decode(
        "openai-compatible",
        &[
            json!({"type":"thread.started","thread_id":"th-1"}),
            json!({"type":"turn.started"}),
            json!({"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"Planning."}}),
            json!({"type":"item.started","item":{"id":"c1","type":"command_execution","command":"pwsh.exe -Command git status"}}),
            json!({"type":"item.completed","item":{"id":"c1","type":"command_execution","command":"pwsh.exe -Command git status"}}),
            json!({"type":"item.completed","item":{"id":"f1","type":"file_change","changes":{"src/a.rs":{},"src\\b.rs":{}}}}),
            json!({"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"Fixed it."}}),
            json!({"payload":{"type":"turn.completed","usage":{"input_tokens":13249,"cached_input_tokens":11008,"cache_write_input_tokens":0,"output_tokens":5,"reasoning_output_tokens":2}}}),
        ],
    );
    assert_eq!(events[0], StreamEvent::Init { session_id: Some("th-1".into()), model: None, permission_mode: None });
    assert_eq!(events[1], StreamEvent::text("Planning."));
    assert_eq!(events[2], StreamEvent::ToolUse { name: "exec".into(), summary: "[run: git status]".into(), detail: Some("pwsh.exe -Command git status".into()) });
    // The completed copy of an already-started item is not reported twice.
    assert_eq!(events[3], StreamEvent::ToolUse { name: "file_change".into(), summary: "[edit: a.rs, b.rs]".into(), detail: Some("src/a.rs\nsrc\\b.rs".into()) });
    assert_eq!(events[4], StreamEvent::text("Fixed it."));
    assert_eq!(
        events[5],
        StreamEvent::Usage { usage: StreamUsage { input: 2241, output: 5, thinking: 2, cache_read: 11008, cache_write: 0 }, r#final: true }
    );
    // The answer is the post-tool message, not the pre-tool narration.
    assert_eq!(last_result(&events), (Some("Fixed it.".into()), false, Some("turn.completed".into())));
}

#[test]
fn codex_failures_are_errors_but_reconnect_progress_is_not() {
    let failed = decode("openai-compatible", &[json!({"type":"turn.failed","error":{"message":"[ReasoningEffortParam] bogus"}})]);
    assert_eq!(last_result(&failed), (Some("[ReasoningEffortParam] bogus".into()), true, Some("turn.failed".into())));
    assert!(turn_reply(&failed).is_vendor_error());

    let reconnect = decode("openai-compatible", &[json!({"type":"error","message":"Reconnecting... 2/5 (stream disconnected)"})]);
    assert_eq!(reconnect, vec![StreamEvent::text("Reconnecting... 2/5 (stream disconnected)")]);

    let fatal = decode("openai-compatible", &[json!({"type":"error","message":"unexpected status 401"})]);
    assert_eq!(last_result(&fatal), (Some("unexpected status 401".into()), true, Some("error".into())));

    let phased = decode(
        "openai-compatible",
        &[
            json!({"type":"item.completed","item":{"type":"agent_message","text":"note","phase":"commentary"}}),
            json!({"type":"item.completed","item":{"type":"agent_message","text":"ANSWER","phase":"final_answer"}}),
            json!({"type":"turn.completed"}),
        ],
    );
    assert_eq!(last_result(&phased).0.as_deref(), Some("ANSWER"));
}

#[test]
fn codex_reads_last_token_usage_from_rollout_not_cumulative_total() {
    let dir = std::env::temp_dir().join(format!(
        "warmstart-codex-rollout-ctx-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let sid = "01a2bf98-9112-7761-9d40-8ca4b233c240";
    let day_dir = dir.join("sessions/2026/12/28");
    std::fs::create_dir_all(&day_dir).unwrap();
    let rollout = day_dir.join(format!("rollout-2026-12-28T18-19-36-{sid}.jsonl"));

    // Record 1: real token_count where total is 2,030,437 and last single request is 98,252.
    let line1 = json!({
        "timestamp": "2026-12-29T02:24:01.818Z",
        "type": "event_msg",
        "payload": {
            "type": "token_count",
            "info": {
                "total_token_usage": {
                    "input_tokens": 2030437,
                    "cached_input_tokens": 1943506,
                    "cache_write_input_tokens": 0,
                    "output_tokens": 8898
                },
                "last_token_usage": {
                    "input_tokens": 98252,
                    "cached_input_tokens": 97763,
                    "cache_write_input_tokens": 500,
                    "output_tokens": 456
                },
                "model_context_window": 475000
            }
        }
    });
    // Record 2: trailing rate-limit-only token_count with info: null must be skipped.
    let line2 = json!({
        "timestamp": "2026-12-29T02:24:02.000Z",
        "type": "event_msg",
        "payload": { "type": "token_count", "info": null }
    });
    std::fs::write(&rollout, format!("{line1}\n{line2}\n")).unwrap();

    let reg = AdapterRegistry::builtin();
    let adapter = reg.get("openai-compatible").unwrap();
    let reading = adapter.read_session_context_tokens(&dir, sid).expect("reading");
    assert_eq!(reading.context_tokens, 98_752); // 98252 (includes 97763 cached) + 500 cache_write
    assert_eq!(reading.model_context_window, Some(475_000));

    // Unsafe session id rejected.
    assert!(adapter.read_session_context_tokens(&dir, "../escape").is_none());
    assert!(adapter.read_session_context_tokens(&dir, "").is_none());

    // Padding beyond the 256 KiB tail still falls back to full scan and finds line1.
    let filler = format!("{}\n", json!({ "type": "other", "pad": "x".repeat(300 * 1024) }));
    std::fs::write(&rollout, format!("{line1}\n{filler}")).unwrap();
    let reading_fallback = adapter
        .read_session_context_tokens(&dir, sid)
        .expect("fallback reading");
    assert_eq!(reading_fallback.context_tokens, 98_752);
    assert_eq!(reading_fallback.model_context_window, Some(475_000));

    // Non-Codex adapters return None by default.
    assert!(reg
        .get("antigravity-cli")
        .unwrap()
        .read_session_context_tokens(&dir, sid)
        .is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================ antigravity-cli

#[test]
fn agy_stream_plan_is_exact() {
    let mut r = req(Transport::Stream);
    r.grant_dirs = vec![PathBuf::from("/site")];
    r.resume_from = Some("conv-uuid".into());
    r.model = Some("gemini-4-hydrogen".into());
    r.effort = Some("high".into());
    r.mcp_config = Some(PathBuf::from("/ignored.json"));
    let p = build("antigravity-cli", &r);
    assert_eq!(
        p.args,
        sv(&[
            "--add-dir", "/ws",
            "--add-dir", "/site",
            "--conversation", "conv-uuid",
            "--model", "gemini-4-hydrogen",
            "--effort", "high",
            "--dangerously-skip-permissions",
            "--print-timeout", "24h", "--print=", "--input-format", "stream-json", "--output-format", "stream-json",
        ])
    );
    assert!(!p.args.iter().any(|a| a.contains("mcp")), "registration is global; nothing per session");
    assert_eq!(p.env.get("AGY_CLI_DISABLE_AUTO_UPDATE").map(String::as_str), Some("true"));
    for k in ["GEMINI_API_KEY", "GOOGLE_API_KEY", "GOOGLE_GEMINI_BASE_URL"] {
        assert!(!p.env.contains_key(k), "{k}");
    }
}

#[test]
fn agy_modes_orchestrator_and_compact() {
    let mut r = req(Transport::Pty);
    r.permission_mode = Some("plan".into());
    assert_eq!(build("antigravity-cli", &r).args, sv(&["--add-dir", "/ws", "--mode", "plan"]));
    r.permission_mode = Some("default".into());
    assert_eq!(build("antigravity-cli", &r).args, sv(&["--add-dir", "/ws"]));

    let mut o = req(Transport::Stream);
    o.model = Some("ignored".into());
    o.effort = Some("ignored".into());
    o.orchestrator_preset = Some(OrchestratorPreset {
        planner_model: "gemini-4-argon".into(),
        planner_effort: Some("high".into()),
        executor_model: "gemini-3.8-flash".into(),
        executor_effort: None,
    });
    let p = build("antigravity-cli", &o);
    let i = p.args.iter().position(|a| a == "--settings").unwrap();
    assert_eq!(p.args[i - 1], "gemini-pro-orchestrator");
    assert_eq!(p.args[i + 1], r#"{"orchestrator":{"planner":"gemini-4-argon-high","executor":"gemini-3.8-flash"}}"#);
    assert!(!p.args.contains(&"--effort".to_string()));

    // Built-in orchestrator slug without an orchestrator_preset must also omit --effort.
    let mut builtin_orch = req(Transport::Stream);
    builtin_orch.model = Some("gemini-pro-orchestrator".into());
    builtin_orch.effort = Some("medium".into());
    let bp = build("antigravity-cli", &builtin_orch);
    assert!(bp.args.contains(&"gemini-pro-orchestrator".to_string()));
    assert!(!bp.args.contains(&"--effort".to_string()));

    let mut custom_id = req(Transport::Stream);
    custom_id.model = Some("orchestrator:neon-high-orchestrator".into());
    custom_id.effort = Some("medium".into());
    assert!(!build("antigravity-cli", &custom_id).args.contains(&"--effort".to_string()));

    let mut c = req(Transport::Pty);
    c.compact = true;
    assert!(matches!(reg().plan("antigravity-cli", &c, &fake_ctx(false)), Err(AdapterError::Message(_))));
    c.resume_from = Some("conv".into());
    let p = build("antigravity-cli", &c);
    assert_eq!(p.transport, Transport::Stream);
    assert!(p.args.ends_with(&sv(&["--print-timeout", "24h", "--print=/compact", "--output-format", "stream-json"])));
    assert!(!p.args.contains(&"--input-format".to_string()), "--print=/compact with stream-json input exits 2");
}

#[test]
fn agy_prompt_envelope_uses_event_key_and_drops_images() {
    let raw = reg().get("antigravity-cli").unwrap().encode_stream_prompt("hi", &[InlineImage { media_type: "image/png".into(), bytes: vec![1] }]);
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v, json!({"event":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}));
}

#[test]
fn agy_decodes_steps_tools_usage_and_checkpoints() {
    let events = decode(
        "antigravity-cli",
        &[
            json!({"event":"init","conversation_id":"c-1","init":{"permission_mode":"dangerously-skip-permissions"}}),
            json!({"event":"step_update","step_update":{"step_type":"tool","state":"ACTIVE","tool_name":"run_command","tool_info":{"parameters":{"CommandLine":"npm test"}}}}),
            json!({"event":"step_update","step_update":{"step_type":"agent_response","state":"ACTIVE","text_delta":"All ","usage":{"input_tokens":100,"output_tokens":3,"cache_read_tokens":50}}}),
            json!({"event":"step_update","step_update":{"step_type":"checkpoint","state":"DONE","duration_seconds":1.5,"usage":{"input_tokens":200,"cache_read_tokens":40}}}),
            json!({"event":"heartbeat"}),
        ],
    );
    assert_eq!(events[0], StreamEvent::Init { session_id: Some("c-1".into()), model: None, permission_mode: Some("dangerously-skip-permissions".into()) });
    assert_eq!(events[1], StreamEvent::ToolUse { name: "run_command".into(), summary: "[run: npm test]".into(), detail: None });
    assert_eq!(events[2], StreamEvent::text("All "));
    assert_eq!(events[3], StreamEvent::Usage { usage: StreamUsage { input: 100, output: 3, thinking: 0, cache_read: 50, cache_write: 0 }, r#final: false });
    assert!(matches!(events[4], StreamEvent::Usage { r#final: false, .. }));
    assert_eq!(events[5], StreamEvent::Compact { pre_tokens: Some(240), duration_ms: Some(1500), trigger: None });
    assert_eq!(events[6], StreamEvent::other("heartbeat"));
}

#[test]
fn agy_result_status_and_poisoned_error_handling() {
    // A completed agent_response this turn outranks a stale trajectory error (t1349).
    let healed = decode(
        "antigravity-cli",
        &[
            json!({"event":"step_update","step_update":{"step_type":"agent_response","state":"DONE","text":"Done."}}),
            json!({"event":"result","result":{"status":"ERROR","response":"Done.","error":"old turn failed","usage":{"input_tokens":5}}}),
        ],
    );
    assert!(matches!(healed[1], StreamEvent::Usage { r#final: true, .. }));
    assert_eq!(last_result(&healed), (Some("Done.".into()), false, Some("SUCCESS".into())));

    // A genuine failure: the error outranks a page of narration (t527).
    let failed = decode(
        "antigravity-cli",
        &[
            json!({"event":"step_update","step_update":{"step_type":"agent_response","state":"DONE","text":"x"}}),
            json!({"event":"step_update","step_update":{"step_type":"tool","state":"ERROR"}}),
            json!({"event":"result","result":{"status":"ERROR","response":"Now let me look at...","error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached"}}),
        ],
    );
    let (text, is_error, reason) = last_result(&failed);
    assert!(is_error);
    assert_eq!(reason.as_deref(), Some("ERROR"));
    assert!(text.unwrap().starts_with("RESOURCE_EXHAUSTED"));
    assert!(turn_reply(&failed).is_vendor_error());

    let unknown = decode("antigravity-cli", &[json!({"event":"result","result":{}})]);
    assert_eq!(last_result(&unknown), (None, true, Some("UNKNOWN".into())));
}

#[test]
fn agy_decodes_thought_steps_as_thinking_not_assistant_text() {
    let events = decode(
        "antigravity-cli",
        &[
            json!({"event":"init","conversation_id":"c-t"}),
            json!({"event":"step_update","step_update":{"step_type":"thought","state":"ACTIVE","thought_delta":"Planning..."}}),
            json!({"event":"step_update","step_update":{"step_type":"thought","state":"ACTIVE","thought_delta":" more"}}),
            json!({"event":"step_update","step_update":{"step_type":"agent_response","state":"ACTIVE","thought":"internal"}}),
            json!({"event":"step_update","step_update":{"step_type":"agent_response","state":"ACTIVE","text_delta":"Final answer"}}),
            json!({"event":"step_update","step_update":{"step_type":"thought","state":"ACTIVE","thought_delta":"Recheck"}}),
            json!({"event":"result","result":{"status":"SUCCESS","response":"Final answer"}}),
        ],
    );
    assert_eq!(events[1], StreamEvent::Thinking { tokens: 0, start: true });
    assert_eq!(events[2], StreamEvent::Thinking { tokens: 0, start: false });
    assert_eq!(events[3], StreamEvent::Thinking { tokens: 0, start: false });
    assert_eq!(events[4], StreamEvent::text("Final answer"));
    assert_eq!(events[5], StreamEvent::Thinking { tokens: 0, start: true });
    assert_eq!(last_result(&events), (Some("Final answer".into()), false, Some("SUCCESS".into())));
}

// ============================================================================ muse-code

#[test]
fn muse_stream_plan_is_exact() {
    let mut r = req(Transport::Stream);
    r.model = Some("muse-spark-1.3".into());
    r.effort = Some("low".into());
    r.attachments = vec![
        Attachment { kind: AttachmentKind::Image, file: PathBuf::from("/att/a.png") },
        Attachment { kind: AttachmentKind::File, file: PathBuf::from("/att/b.txt") },
    ];
    let p = build("muse-code", &r);
    let prompt = PathBuf::from("/iso").join("prompts").join("11111111-2222-3333-4444-555555555555.txt");
    let mut want = sv(&["exec", "--json", "--session-id", "11111111-2222-3333-4444-555555555555", "--prompt-file"]);
    want.push(prompt.to_string_lossy().into_owned());
    want.extend(sv(&[
        "--workspace", "/ws",
        "--approval-mode", "never", "--disable-approval", "--disable-sandbox", "--trust-workspace",
        "--model", "muse-spark-1.3",
        "--reasoning-effort", "low",
        "--image", "/att/a.png",
    ]));
    assert_eq!(p.args, want);
    assert_eq!(p.stdin_file, Some(prompt));
    assert_eq!(p.prepare_dirs.len(), 3);
    assert_eq!(p.env.get("XDG_CONFIG_HOME").map(String::as_str), Some(PathBuf::from("/iso").join("config").to_str().unwrap()));
    assert_eq!(p.env.get("XDG_DATA_HOME").map(String::as_str), Some(PathBuf::from("/iso").join("data").to_str().unwrap()));
    assert_eq!(p.env.get("MUSE_NO_AUTO_UPDATE").map(String::as_str), Some("1"));
    assert_eq!(p.env.get("GH_CONFIG_DIR").map(String::as_str), Some(PathBuf::from("/home/op").join(".config").join("gh").to_str().unwrap()));
    assert!(!p.args.contains(&"--no-session-log".to_string()), "the session log is the meter");
}

#[test]
fn muse_resume_pty_and_permission_spellings() {
    let mut r = req(Transport::Stream);
    r.resume_from = Some("22222222-0000-0000-0000-000000000000".into());
    let p = build("muse-code", &r);
    assert_eq!(p.args[3], "22222222-0000-0000-0000-000000000000");
    assert!(p.args.contains(&"--allow-workspace-switch".to_string()));

    let pty = build("muse-code", &req(Transport::Pty));
    assert_eq!(pty.args, sv(&["--approval-mode", "on-request"]));
    assert!(pty.stdin_file.is_none());

    assert_eq!(permission_args("read-only"), sv(&["--approval-mode", "never", "--disable-approval", "--disable-write", "--disable-shell", "--trust-workspace"]));
    assert_eq!(permission_args("yolo"), sv(&["--approval-mode", "never", "--yolo"]));
    assert_eq!(permission_args("untrusted"), sv(&["--approval-mode", "untrusted"]));
    assert_eq!(permission_args("anything"), sv(&["--approval-mode", "on-request"]));
}

#[test]
fn muse_gh_config_dir_resolves_before_xdg_is_replaced() {
    let env = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<BTreeMap<_, _>>();
    assert_eq!(host_gh_config_dir(&env(&[("GH_CONFIG_DIR", "/gh")]), false), PathBuf::from("/gh"));
    assert_eq!(host_gh_config_dir(&env(&[("XDG_CONFIG_HOME", "/x")]), false), PathBuf::from("/x").join("gh"));
    assert_eq!(host_gh_config_dir(&env(&[("APPDATA", "C:/r")]), true), PathBuf::from("C:/r").join("GitHub CLI"));
    assert_eq!(host_gh_config_dir(&env(&[("APPDATA", "C:/r"), ("HOME", "/h")]), false), PathBuf::from("/h").join(".config").join("gh"));
}

#[test]
fn muse_decodes_terminal_tool_and_retry_records() {
    let events = decode(
        "muse-code",
        &[
            json!({"payload_type":"run.model.configured","stream":{"id":"s-1"},"payload":{"model_id":"muse-spark-1.3"}}),
            json!({"payload_type":"task.lifecycle.proposed","payload":{"event":{"task_kind":"tool.bash"}}}),
            json!({"payload_type":"task.lifecycle.proposed","payload":{"event":{"task_kind":"model.meta.response"}}}),
            json!({"payload_type":"task.lifecycle.failed","payload":{"reason":"process exited with status exit status: 1"}}),
            json!({"payload_type":"tool.result","payload":{"correlation_facts":{"outcome":"failed","tool_name":"bash"},"text":"{\"command\":\"git config --global user.email\"}"}}),
            json!({"payload_type":"tool.result","payload":{"correlation_facts":{"outcome":"success","tool_name":"bash"},"text":"not json"}}),
            json!({"payload_type":"task.lifecycle.status","payload":{"event":{"message":"retrying meta model stream in 5000ms (attempt 2/10)","details":{"facets":[{"error_kind":"rate_limited"}]}}}}),
            json!({"payload_type":"task.lifecycle.status","payload":{"event":{"message":"ok","details":{"facets":[{"error_kind":"stream_succeeded"}]}}}}),
            json!({"payload_type":"run.output.delta","payload":{"text":"Done"}}),
            json!({"no_payload_type":true}),
        ],
    );
    assert_eq!(events[0], StreamEvent::Init { session_id: Some("s-1".into()), model: Some("muse-spark-1.3".into()), permission_mode: None });
    assert_eq!(events[1], StreamEvent::text("\u{b7} bash\n"));
    assert_eq!(events[2], StreamEvent::other("task.lifecycle.proposed"));
    assert_eq!(events[3], StreamEvent::other("task.lifecycle.failed"), "a step's verdict is not the run's");
    assert_eq!(events[4], StreamEvent::text("\u{b7} bash failed: git config --global user.email\n"));
    assert_eq!(events[5], StreamEvent::other("tool.result"));
    assert_eq!(events[6], StreamEvent::text("\u{b7} retrying meta model stream in 5000ms (attempt 2/10)\n"));
    assert_eq!(events[7], StreamEvent::other("task.lifecycle.status"));
    assert_eq!(events[8], StreamEvent::text("Done"));
    assert_eq!(events.len(), 9, "a record with no payload_type decodes to nothing");

    let failed = decode(
        "muse-code",
        &[json!({"payload_type":"run.terminal.failed","payload":{"terminal":"failed","text":"","reason":"API error 402: Billing verification failed. (billing_error)"}})],
    );
    let (text, is_error, reason) = last_result(&failed);
    assert!(is_error);
    assert_eq!(reason.as_deref(), Some("failed"));
    assert!(text.unwrap().contains("Billing verification failed"), "an empty text is not an answer (t954)");

    let ok = decode("muse-code", &[json!({"payload_type":"run.terminal.completed","payload":{"text":"fine"}})]);
    assert_eq!(last_result(&ok), (Some("fine".into()), false, Some("completed".into())));
    assert_eq!(reg().get("muse-code").unwrap().encode_stream_prompt("p", &[]), "p");
}

// ============================================================================ workspace trust

#[test]
fn each_adapter_detects_its_own_trust_dialog() {
    let screens = [
        ("claude-code", "\x1b[1mDo you trust the files in this folder?\x1b[0m\r\n\x1b[2;3H\u{276f} 1. Yes, proceed"),
        ("openai-compatible", "> You are running Codex in /ws\x1b[4;1HDo you trust the contents of this directory?"),
        ("antigravity-cli", "Do you trust the contents of this project?\x1b[6;2H1. Yes, I trust this folder"),
        ("muse-code", "\x1b[H\x1b[2JDo you trust this workspace?\x1b[3;1HTrust target: \\\\?\\C:\\ws"),
    ];
    let registry = reg();
    for (id, screen) in screens {
        let info = registry.get(id).unwrap().info();
        assert!(detect_for(info, screen).is_some(), "{id} missed its dialog");
        assert!(detect_for(info, "Weekly Limit Remaining [####] 94.52%").is_none(), "{id} false positive");
        assert!(detect_for(info, "\x1b[32m> \x1b[0mtype a message").is_none(), "{id} false positive");
    }
}

#[test]
fn trust_markers_are_declared_lower_case() {
    for a in reg().iter() {
        for m in &a.info().trust_prompt_markers {
            assert_eq!(m, &m.to_lowercase(), "{}", a.info().id);
        }
    }
}

#[test]
fn decoders_ignore_empty_and_non_object_records() {
    for id in reg().ids() {
        let registry = reg();
        let mut p = crate::registry::stream_parser(registry.get(id).unwrap(), DecodeOptions::default());
        assert!(p.push("[1,2]\n{}\n\"text\"\n").is_empty(), "{id}");
        let _ = Map::<String, Value>::new();
    }
}

// ============================================================================ usage refresh (t1709)

#[test]
fn builtin_adapters_declare_expected_usage_refresh() {
    let registry = reg();

    let agy = registry.get("antigravity-cli").unwrap().info();
    let agy_r = agy.usage_refresh.as_ref().expect("agy usage_refresh");
    assert_eq!(agy_r.command, "/usage");
    assert_eq!(agy_r.ready_ms, 5_000);
    assert_eq!(agy_r.settle_ms, 15_000);
    assert_eq!(agy_r.answer, Some(crate::UsageRefreshAnswer::Screen));
    assert_eq!(agy_r.cols, Some(120));
    assert_eq!(agy_r.rows, Some(100));
    assert_eq!(agy_r.submit_delay_ms, None);

    let muse = registry.get("muse-code").unwrap().info();
    let muse_r = muse.usage_refresh.as_ref().expect("muse usage_refresh");
    assert_eq!(muse_r.command, "/usage ");
    assert_eq!(muse_r.ready_ms, 14_000);
    assert_eq!(muse_r.settle_ms, 18_000);
    assert_eq!(muse_r.answer, Some(crate::UsageRefreshAnswer::Screen));
    assert_eq!(muse_r.cols, Some(100));
    assert_eq!(muse_r.rows, Some(30));
    assert_eq!(muse_r.submit_delay_ms, Some(400));

    let claude = registry.get("claude-code").unwrap().info();
    let claude_r = claude.usage_refresh.as_ref().expect("claude usage_refresh");
    assert_eq!(claude_r.command, "/usage");
    assert_eq!(claude_r.ready_ms, 12_000);
    assert_eq!(claude_r.settle_ms, 16_000);
    assert_eq!(claude_r.answer, None);

    assert!(registry.get("openai-compatible").unwrap().info().usage_refresh.is_none());
    assert!(registry.get("local-llm").unwrap().info().usage_refresh.is_none());
}

#[test]
fn agy_parse_usage_screen_preserves_legacy_reset_line() {
    let now = 1_766_700_000_000_i64;
    let legacy = concat!(
        "└ Models & Quota\n",
        "GEMINI MODELS\n",
        "  Models within this group: Gemini Flash, Gemini Pro\n",
        "  Weekly Limit Remaining\n",
        "    [███████████████░░░] 94.52%\n",
        "    95% remaining · Refreshes in 138h 0m\n",
        "  Five Hour Limit Remaining\n",
        "    [██████████░░░░░░░░] 67.20%\n",
        "    67% remaining · Refreshes in 1h 51m\n",
        "CLAUDE AND GPT MODELS\n",
        "  Weekly Limit Remaining\n",
        "    [██████████████████] 100.00%\n",
        "    Quota available\n",
        "  Five Hour Limit Remaining\n",
        "    [██████████████████] 100.00%\n",
        "    Quota available\n",
    );
    let windows = crate::adapters::antigravity::parse_agy_usage_screen(legacy, now)
        .expect("parse legacy screen");
    assert_eq!(windows.len(), 4);

    let gw = windows.iter().find(|w| w.id == "weekly:gemini").unwrap();
    assert!((gw.percent - 5.48).abs() < 1e-6);
    assert_eq!(gw.resets_at, Some(now + 138 * 60 * 60_000));

    let g5 = windows
        .iter()
        .find(|w| w.id == "5h" && w.group.as_deref() == Some("gemini"))
        .unwrap();
    assert!((g5.percent - 32.80).abs() < 1e-6);
    assert_eq!(g5.resets_at, Some(now + (60 + 51) * 60_000));

    let cw = windows.iter().find(|w| w.id == "weekly:claude-and-gpt").unwrap();
    assert!((cw.percent - 0.0).abs() < 1e-6);
    assert_eq!(cw.resets_at, None);
}

#[test]
fn agy_trust_directory_in_merges_dedups_and_preserves_invalid_json() {
    let dir = std::env::temp_dir().join(format!(
        "warmstart-agy-trust-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let settings = dir.join("settings.json");

    // Writes initial entry while preserving other keys.
    std::fs::write(&settings, r#"{"enableTelemetry":false,"trustedWorkspaces":["C:\\Existing"]}"#).unwrap();
    crate::adapters::antigravity::trust_directory_in(&settings, std::path::Path::new("C:\\Scratch"));
    // Case-insensitive duplicate must not be added twice.
    crate::adapters::antigravity::trust_directory_in(&settings, std::path::Path::new("c:\\scratch"));

    let parsed: Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(parsed["enableTelemetry"], false);
    assert_eq!(parsed["trustedWorkspaces"], json!(["C:\\Existing", "C:\\Scratch"]));

    // Invalid JSON must be left untouched.
    let bad = "{not valid json";
    std::fs::write(&settings, bad).unwrap();
    crate::adapters::antigravity::trust_directory_in(&settings, std::path::Path::new("C:\\Other"));
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), bad);

    let _ = std::fs::remove_dir_all(&dir);
}
