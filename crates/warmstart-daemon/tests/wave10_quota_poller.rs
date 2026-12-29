//! Wave 10 integration tests for `warmstart_daemon::runtime::quota_poller`.
//!
//! Zero real vendor CLIs required; uses temp fixtures, a local mock `codex app-server` script,
//! and the real checked-in `agy-usage-screen-1.5.18.txt` fixture.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{broadcast, watch};
use uuid::Uuid;
use warmstart_adapters::capabilities::{
    AdapterCapabilities, QuotaProbe, SpendProbe, Transport, Verification, Verified,
};
use warmstart_adapters::{
    Adapter, AdapterError, AdapterInfo, AdapterLogin, AdapterPolicy, AdapterRegistry,
    DecodeOptions, InlineImage, PlanContext, SpawnPlan, SpawnRequest, StreamDecoder, UsageRefresh,
    UsageRefreshAnswer,
};
use warmstart_cost::CostModelCatalog;
use warmstart_daemon::performance::TimingMetrics;
use warmstart_daemon::runtime::quota_poller::{
    detect_agy_usage_unavailable, drive_screen_probe, parse_agy_usage_screen,
    parse_codex_rate_limits, parse_muse_usage_screen, probe_codex_cli_quota, probe_screen_quota,
    probe_worker_live, read_claude_disk_quota, sweep_once, QuotaPoller, MIN_FORCED_GAP_MS,
    REFRESH_BACKOFF_MS,
};
use warmstart_daemon::RpcState;
use warmstart_db::{Db, NewWorker};
use warmstart_protocol::{QuotaSnapshot, QuotaSource, QuotaWindow};
use warmstart_runner::{AgentTokenStore, SessionRegistry};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-w10-quota-{tag}-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct TestEnv {
    tmp: TempDir,
    state: RpcState,
    events_rx: broadcast::Receiver<Arc<str>>,
}

impl TestEnv {
    fn new(tag: &str) -> Self {
        let tmp = TempDir::new(tag);
        let db = Arc::new(Db::open(tmp.0.join("warmstart.db")).expect("open db"));
        let cost_models = Arc::new(CostModelCatalog::default());
        let adapters = Arc::new(AdapterRegistry::builtin());
        let tokens = Arc::new(AgentTokenStore::new());
        let sessions = Arc::new(SessionRegistry::new(tokens, Some(Arc::clone(&db))));
        let timings = Arc::new(TimingMetrics::default());
        let (events_tx, events_rx) = broadcast::channel(64);
        let (shutdown_tx, _) = watch::channel(false);
        let state = RpcState::new(
            db,
            cost_models,
            adapters,
            sessions,
            timings,
            events_tx,
            "0.3.18-w10".to_string(),
            1_000,
            shutdown_tx,
            tmp.0.clone(),
        );
        Self {
            tmp,
            state,
            events_rx,
        }
    }

    fn drain_events(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(raw) = self.events_rx.try_recv() {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                out.push(v);
            }
        }
        out
    }

    fn insert_worker(&self, id: &str, adapter_id: &str, isolation_root: &Path) {
        std::fs::create_dir_all(isolation_root).expect("mkdir isolation root");
        self.state
            .db
            .insert_worker(&NewWorker {
                id: id.to_string(),
                adapter_id: adapter_id.to_string(),
                label: id.to_string(),
                isolation_root: isolation_root.to_string_lossy().into_owned(),
                created_at: 1_000,
            })
            .expect("insert worker");
    }
}

fn write_claude_json(root: &Path, fetched_at_ms: i64, session_pct: f64, weekly_pct: f64) {
    std::fs::create_dir_all(root).expect("mkdir root");
    let body = json!({
        "cachedUsageUtilization": {
            "fetchedAtMs": fetched_at_ms,
            "utilization": {
                "limits": [
                    {
                        "kind": "weekly",
                        "group": "weekly_all",
                        "percent": weekly_pct,
                        "resets_at": "2026-12-30T12:00:00Z"
                    },
                    {
                        "kind": "session",
                        "group": "5h",
                        "percent": session_pct,
                        "resets_at": "2026-12-27T01:00:00Z"
                    }
                ]
            }
        }
    });
    std::fs::write(root.join(".claude.json"), body.to_string()).expect("write .claude.json");
}

#[test]
fn claude_disk_quota_handles_fresh_stale_sibling_expired_missing_and_malformed() {
    let tmp = TempDir::new("claude-disk");
    let now = 1_766_700_000_000_i64;

    // Missing file -> Unknown with clear error.
    let missing_dir = tmp.0.join("missing");
    let missing = read_claude_disk_quota(&missing_dir, "w-miss", now);
    assert_eq!(missing.source, QuotaSource::Unknown);
    assert!(missing.windows.is_empty());
    assert!(missing
        .error
        .as_deref()
        .is_some_and(|e| e.contains(".claude.json")));

    // Malformed JSON -> Unknown with error.
    let bad_dir = tmp.0.join("bad");
    std::fs::create_dir_all(&bad_dir).unwrap();
    std::fs::write(bad_dir.join(".claude.json"), "{not json").unwrap();
    let bad = read_claude_disk_quota(&bad_dir, "w-bad", now);
    assert_eq!(bad.source, QuotaSource::Unknown);
    assert!(bad.windows.is_empty());
    assert!(bad.error.as_deref().is_some_and(|e| e.contains("malformed")));

    // Stale reading preserves the real fetchedAtMs instead of fabricating `now`.
    let stale_dir = tmp.0.join("stale");
    let old_ts = now - 2 * 60 * 60 * 1_000;
    write_claude_json(&stale_dir, old_ts, 37.5, 62.0);
    let stale = read_claude_disk_quota(&stale_dir, "w-stale", now);
    assert_eq!(stale.source, QuotaSource::ConfigCache);
    assert_eq!(stale.sampled_at, old_ts, "must preserve real fetchedAtMs");
    assert!(stale.error.is_none());
    assert_eq!(stale.windows.len(), 2);
    // Sorted with 5h/session ahead of weekly.
    assert_eq!(stale.windows[0].id, "session");
    assert_eq!(stale.windows[0].label, "Claude 5h");
    assert!((stale.windows[0].percent - 37.5).abs() < 1e-6);
    assert!(stale.windows[0].resets_at.is_some());
    assert_eq!(stale.windows[1].id, "weekly");
    assert_eq!(stale.windows[1].label, "Claude 7d");
    assert!((stale.windows[1].percent - 62.0).abs() < 1e-6);

    // Sibling `<root>.json` fallback wins over an empty stub `.claude.json`.
    let sibling_dir = tmp.0.join("cfgroot");
    std::fs::create_dir_all(&sibling_dir).unwrap();
    std::fs::write(sibling_dir.join(".claude.json"), "{}").unwrap();
    let sibling_file = tmp.0.join("cfgroot.json");
    let fresh_ts = now - 10_000;
    std::fs::write(
        &sibling_file,
        json!({
            "cachedUsageUtilization": {
                "fetchedAtMs": fresh_ts,
                "utilization": {
                    "limits": [{ "kind": "session", "percent": 12.0 }]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let sibling = read_claude_disk_quota(&sibling_dir, "w-sib", now);
    assert_eq!(sibling.source, QuotaSource::ConfigCache);
    assert_eq!(sibling.sampled_at, fresh_ts);
    assert_eq!(sibling.windows.len(), 1);
    assert!((sibling.windows[0].percent - 12.0).abs() < 1e-6);

    // Expired subscription (`oauthAccount.billingType === "none"`).
    let exp_dir = tmp.0.join("expired");
    std::fs::create_dir_all(&exp_dir).unwrap();
    std::fs::write(
        exp_dir.join(".claude.json"),
        json!({ "oauthAccount": { "billingType": "none" } }).to_string(),
    )
    .unwrap();
    let exp = read_claude_disk_quota(&exp_dir, "w-exp", now);
    assert_eq!(exp.source, QuotaSource::ConfigCache);
    assert!(exp.windows.is_empty());
    assert_eq!(exp.error.as_deref(), Some("Subscription expired"));
}

#[test]
fn parse_codex_rate_limits_supports_direct_and_by_limit_id_fallback_plus_duration_ms() {
    let now = 1_766_700_000_000_i64;

    // 1. Direct camelCase `result.rateLimits`.
    let direct_msg = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "result": {
            "rateLimits": {
                "primary": {
                    "usedPercent": 24.5,
                    "windowDurationMins": 300,
                    "resetsAt": 1766718000
                },
                "secondary": {
                    "usedPercent": 41.0,
                    "windowDurationMins": 10080,
                    "resetsAt": 1767300000
                }
            }
        }
    });
    let snap = parse_codex_rate_limits(&direct_msg, "w-codex", now).expect("parse direct");
    assert_eq!(snap.source, QuotaSource::Cli);
    assert_eq!(snap.sampled_at, now);
    assert_eq!(snap.windows.len(), 2);
    assert_eq!(snap.windows[0].id, "5h");
    assert_eq!(snap.windows[0].label, "GPT 5h");
    assert!((snap.windows[0].percent - 24.5).abs() < 1e-6);
    assert_eq!(snap.windows[0].resets_at, Some(1_766_718_000_000));
    assert_eq!(snap.windows[0].duration_ms, Some(300 * 60_000));
    assert_eq!(snap.windows[1].id, "7d");
    assert_eq!(snap.windows[1].label, "GPT 7d");
    assert_eq!(snap.windows[1].resets_at, Some(1_767_300_000_000));
    assert_eq!(snap.windows[1].duration_ms, Some(10_080 * 60_000));

    // 2. Fallback `result.rateLimitsByLimitId.codex` with snake_case + `windowMinutes`.
    let fallback_msg = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "result": {
            "rateLimitsByLimitId": {
                "codex": {
                    "primary": {
                        "used_percent": 55.0,
                        "window_minutes": 300,
                        "resets_at": 1766720000
                    },
                    "secondary": {
                        "used_percent": 18.0,
                        "windowMinutes": 10080,
                        "resets_at": 1767400000
                    }
                }
            }
        }
    });
    let fb = parse_codex_rate_limits(&fallback_msg, "w-codex", now).expect("parse fallback");
    assert_eq!(fb.windows.len(), 2);
    assert_eq!(fb.windows[0].id, "5h");
    assert!((fb.windows[0].percent - 55.0).abs() < 1e-6);
    assert_eq!(fb.windows[0].duration_ms, Some(300 * 60_000));
    assert_eq!(fb.windows[1].id, "7d");
    assert!((fb.windows[1].percent - 18.0).abs() < 1e-6);
    assert_eq!(fb.windows[1].duration_ms, Some(10_080 * 60_000));

    // 3. JSON-RPC error returns None.
    let err_msg = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "error": { "code": -32000, "message": "not authenticated" }
    });
    assert!(parse_codex_rate_limits(&err_msg, "w-codex", now).is_none());
}

#[test]
fn probe_codex_cli_quota_roundtrips_jsonrpc_with_mock_script() {
    let tmp = TempDir::new("mock-codex");
    let home = tmp.0.join("codex-home");
    std::fs::create_dir_all(&home).unwrap();
    let seen_home_file = tmp.0.join("seen-home.txt");

    let js_script = tmp.0.join("mock-codex.js");
    std::fs::write(
        &js_script,
        format!(
            r#"const fs = require('node:fs');
const readline = require('node:readline');
if (process.argv[2] !== 'app-server') process.exit(2);
fs.writeFileSync({}, process.env.CODEX_HOME || '');
const rl = readline.createInterface({{ input: process.stdin }});
rl.on('line', (line) => {{
  let msg;
  try {{ msg = JSON.parse(line); }} catch {{ return; }}
  if (msg.id === 1 && msg.method === 'initialize') {{
    process.stdout.write(JSON.stringify({{ jsonrpc: '2.0', id: 1, result: {{ ok: true }} }}) + '\n');
  }} else if (msg.id === 2 && msg.method === 'account/rateLimits/read') {{
    process.stdout.write(JSON.stringify({{
      jsonrpc: '2.0',
      id: 2,
      result: {{
        rateLimitsByLimitId: {{
          codex: {{
            primary: {{ usedPercent: 31.2, windowDurationMins: 300, resetsAt: 1766718000 }},
            secondary: {{ usedPercent: 14.8, windowDurationMins: 10080, resetsAt: 1767300000 }}
          }}
        }}
      }}
    }}) + '\n');
  }}
}});
"#,
            serde_json::to_string(&seen_home_file.to_string_lossy().into_owned()).unwrap()
        ),
    )
    .expect("write mock js");

    #[cfg(windows)]
    let bin = {
        let cmd_path = tmp.0.join("codex.cmd");
        std::fs::write(
            &cmd_path,
            format!("@echo off\r\nnode \"{}\" %*\r\n", js_script.display()),
        )
        .expect("write codex.cmd");
        cmd_path
    };

    #[cfg(not(windows))]
    let bin = {
        use std::os::unix::fs::PermissionsExt;
        let sh_path = tmp.0.join("codex");
        std::fs::write(
            &sh_path,
            format!("#!/usr/bin/env sh\nexec node \"{}\" \"$@\"\n", js_script.display()),
        )
        .expect("write codex sh");
        let mut perms = std::fs::metadata(&sh_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&sh_path, perms).unwrap();
        sh_path
    };

    let now = 1_766_700_000_000_i64;
    let snap = probe_codex_cli_quota(&bin, &home, "w-mock", Duration::from_secs(5), now)
        .expect("probe_codex_cli_quota");
    assert_eq!(snap.worker_id, "w-mock");
    assert_eq!(snap.source, QuotaSource::Cli);
    assert_eq!(snap.sampled_at, now);
    assert_eq!(snap.windows.len(), 2);
    assert_eq!(snap.windows[0].id, "5h");
    assert!((snap.windows[0].percent - 31.2).abs() < 1e-6);
    assert_eq!(snap.windows[0].duration_ms, Some(300 * 60_000));
    assert_eq!(snap.windows[1].id, "7d");
    assert!((snap.windows[1].percent - 14.8).abs() < 1e-6);

    let seen_home = std::fs::read_to_string(&seen_home_file).expect("read seen CODEX_HOME");
    assert_eq!(seen_home, home.to_string_lossy().as_ref());
}

#[test]
fn parse_agy_usage_screen_parses_1_5_18_fixture_compound_resets_and_muse_screen() {
    let fixture = include_str!("fixtures/agy-usage-screen-1.5.18.txt");
    let now = 1_766_700_000_000_i64;

    assert!(detect_agy_usage_unavailable(fixture).is_none());

    let windows = parse_agy_usage_screen(fixture, now).expect("parse agy 1.5.18 fixture");
    assert_eq!(windows.len(), 4, "expected 4 windows, got {windows:?}");

    // Gemini weekly: 80.36% remaining -> 19.64% used, compound reset 6d 9h 0m.
    let gemini_weekly = windows
        .iter()
        .find(|w| w.id == "weekly:gemini")
        .expect("weekly:gemini");
    assert_eq!(gemini_weekly.label, "Gemini 7d");
    assert!((gemini_weekly.percent - 19.64).abs() < 1e-6);
    assert_eq!(
        gemini_weekly.resets_at,
        Some(now + ((6 * 24 + 9) * 60) * 60_000)
    );

    // Gemini 5h: 56.81% remaining -> 43.19% used (busiest 5h window -> aliased to "5h").
    let gemini_5h = windows
        .iter()
        .find(|w| w.id == "5h" && w.group.as_deref() == Some("gemini"))
        .expect("busiest 5h aliased to 5h with group=gemini");
    assert!((gemini_5h.percent - 43.19).abs() < 1e-6);
    assert_eq!(gemini_5h.resets_at, Some(now + (64 * 60_000)));

    // Claude/GPT weekly: 95.99% remaining -> 4.01% used, compound reset 6d 23h 58m.
    let claude_weekly = windows
        .iter()
        .find(|w| w.id == "weekly:claude-and-gpt")
        .expect("weekly:claude-and-gpt");
    assert_eq!(claude_weekly.label, "Claude/GPT 7d");
    assert!((claude_weekly.percent - 4.01).abs() < 1e-6);
    assert_eq!(
        claude_weekly.resets_at,
        Some(now + ((6 * 24 + 23) * 60 + 58) * 60_000)
    );

    // Legacy hours-only reset format (`167h 17m`) and ANSI stripping.
    let legacy = concat!(
        "\x1b[1mModels & Quota\x1b[0m\n",
        "GEMINI MODELS\n",
        "  Weekly Limit Remaining\n",
        "  [████░░░░░░] 40.00%\n",
        "  Refreshes in 167h 17m\n",
        "  Five Hour Limit Remaining\n",
        "  [████████░░] 80.00%\n",
        "  Refreshes in 2h 0m\n",
        "CLAUDE AND GPT MODELS\n",
        "  Weekly Limit Remaining\n",
        "  [██████████] 100.00%\n",
        "  Refreshes in 168h 0m\n",
        "  Five Hour Limit Remaining\n",
        "  [█████████░] 90.00%\n",
        "  Refreshes in 4h 30m\n",
    );
    let legacy_wins = parse_agy_usage_screen(legacy, now).expect("parse legacy agy");
    let gw = legacy_wins.iter().find(|w| w.id == "weekly:gemini").unwrap();
    assert_eq!(gw.resets_at, Some(now + (167 * 60 + 17) * 60_000));

    // Cut-off panel (missing Claude/GPT group) must return None.
    let cutoff = "Models & Quota\nGEMINI MODELS\n  Weekly Limit Remaining\n  [██] 50%\n  Refreshes in 10h 0m\n  Five Hour Limit Remaining\n  [██] 50%\n  Refreshes in 1h 0m\n";
    assert!(parse_agy_usage_screen(cutoff, now).is_none());

    // Unavailable detection.
    assert!(detect_agy_usage_unavailable("\x1b[31mCurrently unavailable\x1b[0m").is_some());
    assert!(detect_agy_usage_unavailable("Please sign in to continue").is_some());

    // Muse single-line ANSI PTY panel (last paint wins).
    let muse_screen = "\x1b[2JSubscription · Muse Code Everyday Usage   Current   12% used · Resets at 1:55 PM   Weekly   5% used · Resets Sep 13 at 5:00 PM   Current   25.5% used · Resets at 1:55 PM";
    let muse = parse_muse_usage_screen(muse_screen, now).expect("parse muse");
    assert_eq!(muse.len(), 2);
    assert_eq!(muse[0].id, "5h");
    assert_eq!(muse[0].label, "Muse 5h");
    assert!((muse[0].percent - 25.5).abs() < 1e-6);
    assert!(muse[0].resets_at.is_some());
    assert_eq!(muse[1].id, "7d");
    assert_eq!(muse[1].label, "Muse 7d");
    assert!((muse[1].percent - 5.0).abs() < 1e-6);
    assert!(muse[1].resets_at.is_some());
}

#[test]
fn drive_screen_probe_retries_until_parsed_and_exits_early_on_unavailable() {
    let fixture = include_str!("fixtures/agy-usage-screen-1.5.18.txt");
    let now = 1_766_700_000_000_i64;

    // Succeeds on attempt 2 and verifies submit_delay_ms splits command + "\r".
    let mut writes: Vec<String> = Vec::new();
    let mut read_idx = 0usize;
    let res = drive_screen_probe(
        "/usage",
        4,
        1,
        |chunk| writes.push(chunk.to_string()),
        || {
            read_idx += 1;
            if read_idx == 1 {
                "loading...".to_string()
            } else {
                fixture.to_owned()
            }
        },
        |screen| parse_agy_usage_screen(screen, now),
        detect_agy_usage_unavailable,
    );
    assert_eq!(res.attempts, 2);
    assert!(res.windows.is_some());
    assert!(res.unavailable.is_none());
    assert_eq!(writes, vec!["/usage", "\r", "/usage", "\r"]);

    // Early exit on `unavailable` stops after attempt 1.
    let mut writes2 = 0usize;
    let unavail = drive_screen_probe(
        "/usage",
        5,
        0,
        |_| writes2 += 1,
        || "Currently unavailable".to_string(),
        |screen| parse_agy_usage_screen(screen, now),
        detect_agy_usage_unavailable,
    );
    assert_eq!(unavail.attempts, 1);
    assert_eq!(writes2, 1);
    assert!(unavail.windows.is_none());
    assert!(unavail.unavailable.is_some());
}

#[test]
fn probe_worker_live_enforces_backoff_non_wipe_invariant_and_sweep_isolation() {
    let mut env = TestEnv::new("live-poller");
    let now = 1_766_700_000_000_i64;

    let claude_root = env.tmp.0.join("claude-w1");
    write_claude_json(&claude_root, now - 5_000, 42.0, 58.0);
    env.insert_worker("w-claude", "claude-code", &claude_root);

    let bad_claude_root = env.tmp.0.join("claude-w2");
    std::fs::create_dir_all(&bad_claude_root).unwrap();
    // Missing .claude.json so this worker fails without starving w-claude.
    env.insert_worker("w-bad", "claude-code", &bad_claude_root);

    // Local LLM adapter declares QuotaProbe::None.
    let local_root = env.tmp.0.join("local-w3");
    env.insert_worker("w-local", "local-llm", &local_root);

    let poller = QuotaPoller::new();

    // Local worker returns honest unknown snapshot without writing DB or broadcasting.
    let local_val = probe_worker_live(&env.state, &poller, "w-local", false, now).expect("local");
    assert_eq!(local_val["source"], "unknown");
    assert_eq!(local_val["stale"], true);
    assert!(env.drain_events().is_empty());

    // Sweep probes w-claude and w-bad, skips w-local.
    let swept = sweep_once(&env.state, &poller, now);
    assert_eq!(swept, 2);
    let stored = env
        .state
        .db
        .latest_quota_snapshot("w-claude")
        .expect("read db")
        .expect("stored snapshot");
    assert_eq!(stored.windows.len(), 2);
    assert!((stored.windows[0].percent - 42.0).abs() < 1e-6);

    let events = env.drain_events();
    assert!(events
        .iter()
        .any(|e| e["type"] == "quota.changed" && e["workerId"] == "w-claude"));

    // Immediate second sweep skips both workers due to REFRESH_BACKOFF_MS.
    assert_eq!(sweep_once(&env.state, &poller, now + 30_000), 0);

    // Forced probe inside MIN_FORCED_GAP_MS returns existing DB snapshot without re-reading disk.
    write_claude_json(&claude_root, now + 10_000, 77.0, 88.0);
    let backed_off =
        probe_worker_live(&env.state, &poller, "w-claude", true, now + MIN_FORCED_GAP_MS - 1)
            .expect("backed off");
    assert!((backed_off["windows"][0]["percent"].as_f64().unwrap() - 42.0).abs() < 1e-6);

    // Empty-probe non-wipe invariant (t1548): corrupting .claude.json after backoff MUST NOT wipe
    // existing unexpired DB snapshot.
    std::fs::write(claude_root.join(".claude.json"), "{corrupt").unwrap();
    let after_fail =
        probe_worker_live(&env.state, &poller, "w-claude", false, now + REFRESH_BACKOFF_MS + 1)
            .expect("non-wipe");
    assert_eq!(after_fail["stale"], true, "fallback reading must carry stale=true");
    assert_eq!(after_fail["windows"].as_array().unwrap().len(), 2);
    assert!((after_fail["windows"][0]["percent"].as_f64().unwrap() - 42.0).abs() < 1e-6);

    let persisted_after = env
        .state
        .db
        .latest_quota_snapshot("w-claude")
        .expect("read db after fail")
        .expect("snapshot still present");
    assert_eq!(persisted_after.windows.len(), 2);
    assert!((persisted_after.windows[0].percent - 42.0).abs() < 1e-6);

    // Seed an explicitly unexpired window and verify forced probe also refuses to wipe it.
    env.state
        .db
        .put_quota_snapshot(&QuotaSnapshot {
            worker_id: "w-bad".to_string(),
            windows: vec![QuotaWindow {
                id: "5h".to_string(),
                label: "Claude 5h".to_string(),
                percent: 15.0,
                resets_at: Some(now + 2 * REFRESH_BACKOFF_MS),
                group: None,
                duration_ms: None,
            }],
            sampled_at: now + 100,
            source: QuotaSource::ConfigCache,
            error: None,
            vendor_silent: None,
        })
        .unwrap();
    let bad_after =
        probe_worker_live(&env.state, &poller, "w-bad", true, now + MIN_FORCED_GAP_MS + 5_000)
            .expect("bad non-wipe");
    assert_eq!(bad_after["windows"].as_array().unwrap().len(), 1);
    assert!((bad_after["windows"][0]["percent"].as_f64().unwrap() - 15.0).abs() < 1e-6);
}

struct MockScreenAdapter {
    info: AdapterInfo,
    node_bin: PathBuf,
    script_path: PathBuf,
}

impl MockScreenAdapter {
    fn new(id: &str, node_bin: PathBuf, script_path: PathBuf) -> Self {
        let caps = AdapterCapabilities {
            transports: Verified::measured(vec![Transport::Pty], "2026-12-27", "mock test"),
            quota_probe: Verified::measured(QuotaProbe::Cli, "2026-12-27", "mock screen"),
            spend_probe: Verified::measured(SpendProbe::None, "2026-12-27", "mock screen"),
            ..Default::default()
        };
        Self {
            info: AdapterInfo {
                id: id.to_string(),
                label: "Mock Screen CLI".to_string(),
                command: "mock-screen".to_string(),
                isolation_env_var: None,
                capabilities: caps,
                policy: AdapterPolicy::default(),
                verification: Verification::measured("2026-12-27", "mock test"),
                login: AdapterLogin::External {
                    reason: "mock".to_string(),
                },
                usage_refresh: Some(UsageRefresh {
                    command: "/usage".to_string(),
                    ready_ms: 50,
                    settle_ms: 4_000,
                    answer: Some(UsageRefreshAnswer::Screen),
                    cols: Some(120),
                    rows: Some(100),
                    submit_delay_ms: None,
                }),
                trust_prompt_markers: Vec::new(),
                headless_markers: Vec::new(),
            },
            node_bin,
            script_path,
        }
    }
}

impl Adapter for MockScreenAdapter {
    fn info(&self) -> &AdapterInfo {
        &self.info
    }

    fn build_plan(
        &self,
        _req: &SpawnRequest,
        ctx: &PlanContext,
    ) -> Result<SpawnPlan, AdapterError> {
        Ok(SpawnPlan {
            command: self.node_bin.clone(),
            args: vec![self.script_path.to_string_lossy().into_owned()],
            env: ctx.scrubbed_env(),
            transport: Transport::Pty,
            stdin_file: None,
            prepare_dirs: Vec::new(),
        })
    }

    fn stream_decoder(&self, _opts: DecodeOptions) -> Box<dyn StreamDecoder> {
        unreachable!("mock adapter only runs PTY")
    }

    fn encode_stream_prompt(&self, text: &str, _images: &[InlineImage]) -> String {
        text.to_string()
    }

    fn parse_usage_screen(&self, screen: &str, now_ms: i64) -> Option<Vec<QuotaWindow>> {
        parse_agy_usage_screen(screen, now_ms)
    }

    fn usage_unavailable(&self, screen: &str) -> Option<String> {
        detect_agy_usage_unavailable(screen)
    }
}

#[test]
fn screen_probe_persists_broadcasts_preserves_on_failure_and_respects_sweep_intervals() {
    let tmp = TempDir::new("screen-e2e");
    let mode_file = tmp.0.join("mode.txt");
    std::fs::write(&mode_file, "ok").unwrap();

    let script = tmp.0.join("mock-screen.js");
    std::fs::write(
        &script,
        format!(
            r#"const PANEL = [
  '└ Models & Quota',
  '  Account: someone@example.com',
  'GEMINI MODELS',
  '  Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Hydrogen',
  '  Weekly Limit Remaining',
  '    [████████████████████████████████████████░░░░░░░░░░] 80.36%',
  '    Refreshes in 6d 9h 0m',
  '  Five Hour Limit Remaining',
  '    [████████████████████████████░░░░░░░░░░░░░░░░░░░░░░] 56.81%',
  '    Refreshes in 1h 4m',
  'CLAUDE AND GPT MODELS',
  '  Models within this group: Claude Opus 5.5, Claude Sonnet 5.5, GPT-OSS 120B',
  '  Weekly Limit Remaining',
  '    [████████████████████████████████████████████████░░] 95.99%',
  '    Refreshes in 6d 23h 58m',
  '  Five Hour Limit Remaining',
  '    [██████████████████████████████████████████████░░░░] 92.61%',
  '    Refreshes in 4h 58m',
].join('\r\n');
const fs = require('node:fs');
const modeFile = {};
let buf = '';
process.stdin.setEncoding('utf8');
process.stdin.resume();
process.stdin.on('data', (chunk) => {{
  buf += chunk;
  if (buf.includes('/usage')) {{
    const mode = fs.readFileSync(modeFile, 'utf8').trim();
    if (mode === 'ok') {{
      process.stdout.write(PANEL + '\r\n');
    }} else if (mode === 'unavailable') {{
      process.stdout.write('Models & Quota: Currently unavailable\r\n');
    }}
    buf = '';
  }}
}});
setTimeout(() => process.exit(0), 15000);
"#,
            serde_json::to_string(&mode_file.to_string_lossy().into_owned()).unwrap(),
        ),
    )
    .unwrap();

    let node_bin = warmstart_os::which("node").expect("node must be on PATH for mock screen test");
    let mut registry = AdapterRegistry::builtin();
    registry
        .register(Arc::new(MockScreenAdapter::new(
            "mock-screen-quota",
            node_bin,
            script,
        )))
        .expect("register mock adapter");

    let db = Arc::new(Db::open(tmp.0.join("warmstart.db")).expect("open db"));
    let cost_models = Arc::new(CostModelCatalog::default());
    let adapters = Arc::new(registry);
    let tokens = Arc::new(AgentTokenStore::new());
    let sessions = Arc::new(SessionRegistry::new(tokens, Some(Arc::clone(&db))));
    let timings = Arc::new(TimingMetrics::default());
    let (events_tx, mut events_rx) = broadcast::channel(64);
    let (shutdown_tx, _) = watch::channel(false);
    let state = RpcState::new(
        db,
        cost_models,
        adapters,
        sessions,
        timings,
        events_tx,
        "0.3.18-w10".to_string(),
        1_000,
        shutdown_tx,
        tmp.0.clone(),
    );

    let iso = tmp.0.join("iso");
    std::fs::create_dir_all(&iso).unwrap();
    state
        .db
        .insert_worker(&NewWorker {
            id: "w-screen".to_string(),
            adapter_id: "mock-screen-quota".to_string(),
            label: "MockAgy".to_string(),
            isolation_root: iso.to_string_lossy().into_owned(),
            created_at: 1_000,
        })
        .unwrap();

    let poller = QuotaPoller::new();
    let now = 1_766_700_000_000_i64;

    // 1. Successful PTY screen probe persists 4 windows and broadcasts quota.changed.
    let val = probe_worker_live(&state, &poller, "w-screen", false, now).expect("screen probe");
    assert_eq!(val["source"], "cli", "unexpected screen probe result: {val}");
    assert_eq!(val["windows"].as_array().unwrap().len(), 4);
    assert_eq!(val["stale"], false);

    let stored = state
        .db
        .latest_quota_snapshot("w-screen")
        .unwrap()
        .expect("persisted snapshot");
    assert_eq!(stored.source, QuotaSource::Cli);
    assert_eq!(stored.windows.len(), 4);

    let mut saw_event = false;
    while let Ok(raw) = events_rx.try_recv() {
        if let Ok(ev) = serde_json::from_str::<Value>(&raw) {
            if ev["type"] == "quota.changed" && ev["workerId"] == "w-screen" {
                assert_eq!(ev["quota"]["windows"].as_array().unwrap().len(), 4);
                saw_event = true;
            }
        }
    }
    assert!(saw_event, "expected quota.changed broadcast for w-screen");

    // 2. Sweep intervals: idle worker with unexpired windows waits idleProbeIntervalMinutes (20m).
    state.db.put_setting("probeIntervalMinutes", &json!(5), now).unwrap();
    state.db.put_setting("idleProbeIntervalMinutes", &json!(20), now).unwrap();
    assert_eq!(sweep_once(&state, &poller, now + 11 * 60_000), 0);

    // Adding an open work run lowers the gap to probeIntervalMinutes (5m).
    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into runs (id, worker_id, adapter_id, kind, started_at)
                 values ('run-open-screen', 'w-screen', 'mock-screen-quota', 'work', ?)",
                (now,),
            )?;
            Ok(())
        })
        .unwrap();

    // Switch mock to `unavailable` and verify early exit + non-wipe invariant (t1548).
    std::fs::write(&mode_file, "unavailable").unwrap();
    let t_unavailable = now + 6 * 60_000;
    let start_unavail = std::time::Instant::now();
    assert_eq!(sweep_once(&state, &poller, t_unavailable), 1);
    assert!(
        start_unavail.elapsed() < Duration::from_secs(3),
        "unavailable screen must exit early instead of waiting full settle_ms"
    );

    let still_stored = state
        .db
        .latest_quota_snapshot("w-screen")
        .unwrap()
        .expect("non-wipe preserved snapshot");
    assert_eq!(still_stored.windows.len(), 4);

    // 3. Direct unavailable probe with no existing snapshot reports vendor_silent = true.
    let direct = probe_screen_quota(
        state.adapters.get("mock-screen-quota").unwrap(),
        state
            .adapters
            .get("mock-screen-quota")
            .unwrap()
            .info()
            .usage_refresh
            .as_ref()
            .unwrap(),
        &iso,
        &tmp.0.join("scratch2"),
        "w-empty",
        "MockEmpty",
        &PlanContext::host(),
        false,
        now,
    );
    assert!(direct.windows.is_empty());
    assert_eq!(direct.vendor_silent, Some(true));
    assert!(direct.error.is_some());
}

#[test]
fn muse_screen_probe_requires_local_credentials_before_resolving_cli() {
    let tmp = TempDir::new("muse-sign-in");
    let registry = AdapterRegistry::builtin();
    let adapter = registry.get("muse-code").unwrap();
    let refresh = adapter.info().usage_refresh.as_ref().unwrap();
    let isolation = tmp.0.join("worker");
    let scratch = tmp.0.join("scratch");
    let mut ctx = PlanContext::host();
    ctx.resolve = Arc::new(|_| panic!("a probe without credentials must never resolve the CLI"));

    let snapshot = probe_screen_quota(
        adapter,
        refresh,
        &isolation,
        &scratch,
        "muse",
        "Muse",
        &ctx,
        true,
        1_000,
    );
    assert_eq!(snapshot.source, QuotaSource::Unknown);
    assert!(snapshot.error.unwrap().contains("needs sign-in"));
    assert!(!isolation.exists());
    assert!(!scratch.exists());

    let config = isolation.join("config").join("muse");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("auth.json"), "fixture credential").unwrap();
    ctx.resolve = Arc::new(|_| None);
    let snapshot = probe_screen_quota(
        adapter,
        refresh,
        &isolation,
        &scratch,
        "muse",
        "Muse",
        &ctx,
        true,
        2_000,
    );
    assert!(snapshot.error.unwrap().contains("failed to plan usage probe"));
}

#[test]
#[ignore = "spawns real agy CLI /usage TUI (zero tokens); run manually with --ignored --nocapture"]
fn live_agy_screen_probe() {
    let registry = AdapterRegistry::builtin();
    let adapter = registry.get("antigravity-cli").expect("agy adapter");
    let refresh = adapter
        .info()
        .usage_refresh
        .as_ref()
        .expect("agy usage_refresh");
    let scratch = dirs_scratch();
    let iso = scratch.clone();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let snap = probe_screen_quota(
        adapter,
        refresh,
        &iso,
        &scratch,
        "live-agy-check",
        "Antigravity",
        &PlanContext::host_for(adapter),
        false,
        now,
    );
    println!("live agy probe result: {snap:#?}");
    assert_eq!(snap.source, QuotaSource::Cli);
    assert_eq!(snap.windows.len(), 4);
    assert!(snap.windows.iter().all(|w| w.percent.is_finite()));
}

fn dirs_scratch() -> PathBuf {
    let appdata = std::env::var_os("APPDATA").expect("APPDATA env");
    PathBuf::from(appdata).join("warmstart").join("scratch")
}
