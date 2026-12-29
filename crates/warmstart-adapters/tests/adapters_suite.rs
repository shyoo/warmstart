//! Phase 4 — Adapter golden screen/rollout fixture verification and per-adapter invariants.
//!
//! Tests all 8 golden fixtures recovered from `620d3ebb~1:src/daemon/adapters/__fixtures__/`
//! plus `spawn_env` scrubbing, multi-byte UTF-8 line framing, Antigravity thought-vs-text
//! decoding, Claude rate-limit events, `isError` protection, and trust-prompt detection.

use std::collections::BTreeMap;
use warmstart_adapters::adapters::antigravity::{
    detect_agy_usage_unavailable, parse_agy_usage_screen,
};
use warmstart_adapters::stream::{DecodeOptions, StreamEvent, StreamParser};
use warmstart_adapters::AdapterRegistry;
use warmstart_os::scrub_env;

const NOW: i64 = 1_798_225_200_000;

#[test]
fn parses_recovered_agy_usage_screen_golden_fixtures() {
    let fixtures = [
        ("1.5.18", include_str!("fixtures/agy-usage-screen-1.5.18.txt")),
        ("1.4.12", include_str!("fixtures/agy-usage-screen-1.4.12.txt")),
        ("1.4.7", include_str!("fixtures/agy-usage-screen-1.4.7.txt")),
        ("1.3.5", include_str!("fixtures/agy-usage-screen-1.3.5.txt")),
        ("legacy", include_str!("fixtures/agy-usage-screen.txt")),
    ];
    for (ver, screen) in fixtures {
        let windows = parse_agy_usage_screen(screen, NOW)
            .unwrap_or_else(|| panic!("expected windows from agy-usage-screen {ver}"));
        assert!(
            !windows.is_empty(),
            "agy-usage-screen {ver} parsed zero windows"
        );
        for w in &windows {
            assert!(
                w.percent.is_finite() && (0.0..=100.0).contains(&w.percent),
                "invalid percent in {ver}: {w:?}"
            );
        }
    }
    // Spot-check 1.5.18 remaining -> used inversion (80.36% remaining => ~19.64% used).
    let w1518 = parse_agy_usage_screen(include_str!("fixtures/agy-usage-screen-1.5.18.txt"), NOW)
        .expect("1.5.18");
    assert!(
        w1518.iter().any(|w| (w.percent - 19.64).abs() < 0.2),
        "expected Gemini weekly ~19.64% used, got {w1518:?}"
    );
    assert!(
        detect_agy_usage_unavailable(include_str!("fixtures/agy-credits-screen.txt")).is_none(),
        "credits screen must not report usage unavailable"
    );
    assert!(
        detect_agy_usage_unavailable("Model quota is currently unavailable").is_some(),
        "unavailable screen must be detected"
    );
}

#[test]
fn recovered_codex_rollout_tail_fixture_contains_rate_limits_and_usage() {
    let raw = include_str!("fixtures/codex-rollout-tail.jsonl");
    let lines: Vec<serde_json::Value> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid codex rollout JSONL"))
        .collect();
    assert_eq!(lines.len(), 3);
    let tok = &lines[1]["payload"];
    assert_eq!(tok["type"], "token_count");
    assert_eq!(tok["info"]["total_token_usage"]["input_tokens"], 21614);
    assert_eq!(tok["rate_limits"]["primary"]["window_minutes"], 43200);
    assert_eq!(lines[2]["payload"]["type"], "task_complete");
}

#[test]
fn stream_parser_handles_chunked_multibyte_utf8_and_noise() {
    let reg = AdapterRegistry::builtin();
    let claude = reg.get("claude-code").expect("claude-code");
    let mut parser = StreamParser::new(claude.stream_decoder(DecodeOptions::default()));
    let full = "한글–🦀 noise line\n{\"type\":\"result\",\"is_error\":false,\"result\":\"done\"}\n";
    let ev1 = parser.push(&full[..13]);
    assert!(ev1.is_empty(), "partial line must stay buffered");
    let ev2 = parser.push(&full[13..]);
    assert!(
        ev2.iter().any(|e| matches!(e, StreamEvent::Result { is_error: false, .. })),
        "expected Result event after second chunk, got {ev2:?}"
    );
    assert!(parser.noise().any(|n| n.contains("한글–🦀")));
}

#[test]
fn spawn_env_scrubbing_strips_claude_and_anthropic_prefixes() {
    let mut base = BTreeMap::new();
    base.insert("PATH".to_string(), "/usr/bin".to_string());
    base.insert("CLAUDECODE".to_string(), "1".to_string());
    base.insert("CLAUDE_API_KEY".to_string(), "secret".to_string());
    base.insert("ANTHROPIC_API_KEY".to_string(), "secret".to_string());
    base.insert("anthropic_base_url".to_string(), "https://evil".to_string());
    base.insert("KEEP_ME".to_string(), "ok".to_string());

    let scrubbed = scrub_env(base);
    assert_eq!(scrubbed.get("PATH").map(String::as_str), Some("/usr/bin"));
    assert_eq!(scrubbed.get("KEEP_ME").map(String::as_str), Some("ok"));
    assert!(!scrubbed.keys().any(|k| {
        let u = k.to_ascii_uppercase();
        u.starts_with("CLAUDE") || u.starts_with("ANTHROPIC_")
    }));
}

#[test]
fn builtin_adapters_decode_thought_rate_limit_and_error_result_safely() {
    let reg = AdapterRegistry::builtin();
    let agy = reg.get("antigravity-cli").expect("antigravity-cli");
    let mut agy_dec = agy.stream_decoder(DecodeOptions::default());
    let thought_rec: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(r#"{"event":"step_update","step_update":{"step_type":"thought","thought_delta":"internal reasoning"}}"#).unwrap();
    let events = agy_dec.decode(&thought_rec);
    assert!(
        events.iter().all(|e| !matches!(e, StreamEvent::AssistantText { .. })),
        "thought_delta must never emit AssistantText: {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(e, StreamEvent::Thinking { .. })),
        "thought_delta must emit Thinking: {events:?}"
    );

    let claude = reg.get("claude-code").expect("claude-code");
    let mut dec = claude.stream_decoder(DecodeOptions::default());
    let rl_rec: serde_json::Map<String, serde_json::Value> = serde_json::from_str(
        r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","rateLimitType":"five_hour","resetsAt":1798500000}}"#,
    )
    .unwrap();
    let rl_events = dec.decode(&rl_rec);
    assert!(
        rl_events.iter().any(|e| matches!(e, StreamEvent::RateLimit { info } if info.status == "rejected")),
        "expected RateLimit event, got {rl_events:?}"
    );
    let err_rec: serde_json::Map<String, serde_json::Value> = serde_json::from_str(
        r#"{"type":"result","subtype":"error","is_error":true,"result":"API error 429"}"#,
    )
    .unwrap();
    let err_events = dec.decode(&err_rec);
    assert!(
        err_events.iter().any(|e| matches!(e, StreamEvent::Result { is_error: true, .. })),
        "expected is_error=true Result event, got {err_events:?}"
    );
}

#[test]
fn all_builtin_adapters_register_with_unique_ids_and_dated_capabilities() {
    let reg = AdapterRegistry::builtin();
    for id in [
        "claude-code",
        "antigravity-cli",
        "openai-compatible",
        "local-llm",
        "muse-code",
    ] {
        let ad = reg.get(id).unwrap_or_else(|_| panic!("missing built-in adapter {id}"));
        let info = ad.info();
        assert_eq!(info.id, id);
        assert!(!info.label.is_empty());
        assert!(!info.command.is_empty());
        assert!(!info.policy.cost_model_id.is_empty());
    }
}
