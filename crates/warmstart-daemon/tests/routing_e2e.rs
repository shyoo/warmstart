//! Phase 2 Suite A — End-to-End Model Routing & Scheduler Matrix.
//!
//! Drives the REAL `warmstart_daemon::scheduler_loop::run_tick_once` against SQLite DB state
//! (never hand-built `WorkerCandidate` or `CandidateModelSlot` structs) with a programmable
//! zero-token `MockCli`.

mod common;

use common::{now_ms, seed_project, seed_quota, seed_worker, start_test_daemon, MockCli, MockCliScenario, TempDir, TestGitRepo};
use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::runtime::turn_handler::{handle_runner_event, TurnTracker};
use warmstart_daemon::scheduler_loop::run_tick_once;
use warmstart_protocol::{QuotaWindow, TaskStatus};
use warmstart_runner::RunnerEvent;
use warmstart_workflow::lifecycle::{admit, append_task_message, create_task, set_status, StatusExtra, TaskCreateInput};

fn set_dispatch_mock(daemon: &warmstart_daemon::RunningDaemon, mock: &MockCli) {
    let mut guard = daemon.rpc_state.dispatch_override.lock().unwrap();
    *guard = Some(mock.dispatch_options());
}

fn claude_stream_ok(summary: &str) -> MockCliScenario {
    MockCliScenario {
        stdout_lines: vec![
            json!({"type":"system","subtype":"init","session_id":"mock-sess-1","model":"claude-opus-5-5"}).to_string(),
            json!({"type":"assistant","message":{"content":[{"type":"text","text":format!("Done.\n\nTASK COMPLETE: {summary}")}]}}).to_string(),
            json!({"type":"result","subtype":"success","is_error":false,"result":format!("Done.\n\nTASK COMPLETE: {summary}")}).to_string(),
        ],
        ..Default::default()
    }
}

fn seed_completed_run_for_analytics(
    daemon: &warmstart_daemon::RunningDaemon,
    project_id: &str,
    worker_id: &str,
    adapter_id: &str,
    model: &str,
    duration_ms: i64,
    now: i64,
) -> String {
    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: format!("Completed history {model}"),
            project_id: Some(project_id.to_string()),
            kind: "work".to_string(),
            finish_policy: "report-only".to_string(),
            ..Default::default()
        },
        now - duration_ms - 10_000,
    )
    .expect("create history task");
    let _ = set_status(
        &daemon.db,
        &task.id,
        TaskStatus::Completed,
        StatusExtra::default(),
        now - 5_000,
    )
    .expect("mark completed");

    let run_id = format!("r-hist-{}", Uuid::new_v4().simple());
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into runs
                    (id, task_id, project_id, worker_id, adapter_id, model,
                     started_at, ended_at, outcome, input_tokens, output_tokens, kind)
                 values (?, ?, ?, ?, ?, ?, ?, ?, 'completed', 30000, 10000, 'work')",
                (
                    &run_id,
                    &task.id,
                    project_id,
                    worker_id,
                    adapter_id,
                    model,
                    now - duration_ms - 10_000,
                    now - 10_000,
                ),
            )?;
            Ok(())
        })
        .expect("insert historical run");
    task.id
}

#[tokio::test]
async fn routing_e2e_anti_stub_all_scoring_terms_and_weights_populated() {
    let tmp = TempDir::new("rt-antistub");
    let repo = TestGitRepo::init(tmp.path(), "repo");
    let daemon = start_test_daemon(&tmp, "rt-antistub").await;
    let now = now_ms();

    let mock = MockCli::create(tmp.path(), "rt-antistub", &[claude_stream_ok("anti-stub ok")]);
    set_dispatch_mock(&daemon, &mock);

    let proj = seed_project(&daemon, "rt-proj", &repo.work);

    // Worker 1: Claude with Auto model routes, completed history (fast), clean peer review,
    // fresh subscription quota windows, and ever_worked = true.
    let mut w1 = seed_worker(&daemon, &tmp, "ClaudeFast", "claude-code", "claude-sonnet-5", true);
    w1.identity_json = Some(
        json!({
            "loggedIn": true,
            "setupComplete": true,
            "subscriptionType": "max_20x"
        })
        .to_string(),
    );
    w1.model_routes_json = Some(
        json!([
            { "model": "claude-sonnet-5", "effort": "medium", "tags": ["Tier:Med"], "auto": true },
            { "model": "claude-opus-5-5", "effort": "high", "tags": ["Tier:High"], "auto": true }
        ])
        .to_string(),
    );
    daemon.db.update_worker(&w1).unwrap();

    // Worker 2: Codex with Auto model route, slower history, fresh quota window, unproven = false.
    let mut w2 = seed_worker(&daemon, &tmp, "CodexSlow", "openai-compatible", "gpt-5.6-terra", true);
    w2.identity_json = Some(
        json!({
            "loggedIn": true,
            "setupComplete": true,
            "subscriptionType": "pro"
        })
        .to_string(),
    );
    w2.model_routes_json = Some(
        json!([
            { "model": "gpt-5.6-terra", "effort": "medium", "tags": ["Tier:Med"], "auto": true }
        ])
        .to_string(),
    );
    daemon.db.update_worker(&w2).unwrap();

    // Seed completed history for pace_factor and ever_worked.
    let hist_task_1 = seed_completed_run_for_analytics(
        &daemon,
        &proj.id,
        &w1.id,
        "claude-code",
        "claude-sonnet-5",
        120_000, // 2m fast
        now,
    );
    let _hist_task_2 = seed_completed_run_for_analytics(
        &daemon,
        &proj.id,
        &w2.id,
        "openai-compatible",
        "gpt-5.6-terra",
        600_000, // 10m slow
        now,
    );

    // Seed a cross-adapter completed quality review so blended_fitness is measured (never stuck at zero).
    let rev_run = format!("r-rev-{}", Uuid::new_v4().simple());
    let rev_id = format!("qr-{}", Uuid::new_v4().simple());
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into runs (id, task_id, project_id, worker_id, adapter_id, model, started_at, ended_at, outcome, kind)
                 values (?, ?, ?, ?, 'openai-compatible', 'gpt-5.6-terra', ?, ?, 'completed', 'quality_review')",
                (&rev_run, &hist_task_1, &proj.id, &w2.id, now - 4_000, now - 2_000),
            )?;
            tx.execute(
                "insert into quality_reviews
                    (id, task_id, run_id, reviewer_worker_id, reviewer_adapter, reviewer_model,
                     subject_adapter, subject_model, mixed_authorship, blinding_leak,
                     status, composite, rubric_version, created_at, completed_at)
                 values (?, ?, ?, ?, 'openai-compatible', 'gpt-5.6-terra',
                         'claude-code', 'claude-sonnet-5', 0, 0,
                         'complete', 8.8, '1.0', ?, ?)",
                (&rev_id, &hist_task_1, &rev_run, &w2.id, now - 4_000, now - 2_000),
            )?;
            Ok(())
        })
        .expect("insert quality review");

    // Seed fresh subscription quota windows so prepaid and quotaPace are measurable.
    seed_quota(
        &daemon,
        &w1.id,
        vec![
            QuotaWindow {
                id: "5h".into(),
                label: "5h".into(),
                percent: 15.0,
                resets_at: Some(now + 4 * 3_600_000),
                group: None,
                duration_ms: Some(5 * 3_600_000),
            },
            QuotaWindow {
                id: "weekly".into(),
                label: "7d".into(),
                percent: 20.0,
                resets_at: Some(now + 12 * 3_600_000),
                group: None,
                duration_ms: Some(7 * 24 * 3_600_000),
            },
        ],
        now - 10_000,
    );
    seed_quota(
        &daemon,
        &w2.id,
        vec![QuotaWindow {
            id: "weekly".into(),
            label: "7d".into(),
            percent: 60.0,
            resets_at: Some(now + 5 * 24 * 3_600_000),
            group: None,
            duration_ms: Some(7 * 24 * 3_600_000),
        }],
        now - 10_000,
    );

    // File a ready work task and run real scheduler tick.
    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Route anti-stub verification".to_string(),
            project_id: Some(proj.id.clone()),
            kind: "work".to_string(),
            finish_policy: "report-only".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    append_task_message(&daemon.db, &task.id, "human", "Verify all 12 routing terms", None, None, None, now).unwrap();
    admit(&daemon.db, &task.id, now).unwrap();

    let outcome = run_tick_once(&daemon.rpc_state).expect("run_tick_once");
    assert_eq!(outcome.dispatched, 1, "note={}", outcome.note);

    // Inspect the persisted routing_decisions row.
    let (proj_id, weights_raw, formulas_raw, cands_raw): (Option<String>, String, String, String) =
        daemon
            .db
            .read(|conn| {
                Ok(conn.query_row(
                    "select project_id, weights_json, formulas_json, candidates_json
                       from routing_decisions where task_id = ? order by decided_at desc limit 1",
                    (&task.id,),
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?)
            })
            .expect("routing_decisions row");
    assert_eq!(proj_id.as_deref(), Some(proj.id.as_str()));

    let weights: Value = serde_json::from_str(&weights_raw).unwrap();
    let formulas: Value = serde_json::from_str(&formulas_raw).unwrap();
    let expected_terms = [
        "cacheWarmth",
        "contextHeld",
        "contextRot",
        "projectSwitch",
        "quotaRisk",
        "cold",
        "capabilityFit",
        "pace",
        "fitness",
        "price",
        "prepaid",
        "quotaPace",
    ];
    for name in expected_terms {
        assert!(
            weights[name].as_f64().is_some_and(|v| v > 0.0),
            "weights_json missing positive weight for {name}: {weights}"
        );
        assert!(
            formulas[name].as_str().is_some_and(|s| !s.is_empty()),
            "formulas_json missing formula for {name}: {formulas}"
        );
    }

    let cands: Vec<Value> = serde_json::from_str(&cands_raw).unwrap();
    assert!(cands.len() >= 2, "expected >=2 candidates, got {cands:?}");

    // Anti-stub assertions: none of the live analytics terms may carry hardcoded uninitialized bases.
    let find_term = |cand: &Value, name: &str| -> Value {
        cand["terms"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("missing term {name} in {cand}"))
    };
    let claude_cand = cands
        .iter()
        .find(|c| c["workerId"] == w1.id && c["model"] == "claude-sonnet-5")
        .expect("claude-sonnet-5 candidate");

    let pace_t = find_term(claude_cand, "pace");
    let pace_basis = pace_t["basis"].as_str().unwrap();
    assert!(
        !pace_basis.contains("no live usage pace") && !pace_basis.contains("no cost model loaded"),
        "pace term was stubbed: {pace_t}"
    );
    assert!(
        pace_t["value"].as_f64().unwrap().abs() > 0.01,
        "expected non-zero measured pace value: {pace_t}"
    );

    let fit_t = find_term(claude_cand, "fitness");
    assert!(
        fit_t["value"].as_f64().unwrap() > 0.0,
        "expected non-zero blended fitness value: {fit_t}"
    );
    assert!(
        fit_t["basis"].as_str().unwrap().contains("clean review"),
        "expected clean review in fitness basis: {fit_t}"
    );

    let price_t = find_term(claude_cand, "price");
    assert!(
        !price_t["basis"].as_str().unwrap().contains("unmeasurable"),
        "expected measurable price basis: {price_t}"
    );

    let prepaid_t = find_term(claude_cand, "prepaid");
    assert!(
        prepaid_t["value"].as_f64().unwrap() > 0.0,
        "expected positive prepaid expiry pressure: {prepaid_t}"
    );

    let qpace_t = find_term(claude_cand, "quotaPace");
    assert!(
        qpace_t["basis"].as_str().unwrap().len() > 5
            && !qpace_t["basis"].as_str().unwrap().contains("no fresh"),
        "expected measured quotaPace basis: {qpace_t}"
    );

    let unproven_t = find_term(claude_cand, "unproven");
    assert_eq!(
        unproven_t["value"].as_f64(),
        Some(0.0),
        "ever_worked=true + loggedIn=true + setupComplete=true must score 0 doubt: {unproven_t}"
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn routing_e2e_quota_gates_override_credits_and_live_rate_limits() {
    let tmp = TempDir::new("rt-gates");
    let repo = TestGitRepo::init(tmp.path(), "repo");
    let daemon = start_test_daemon(&tmp, "rt-gates").await;
    let now = now_ms();

    let mock = MockCli::create(
        tmp.path(),
        "rt-gates",
        &[
            claude_stream_ok("first"),
            claude_stream_ok("second"),
            claude_stream_ok("third"),
        ],
    );
    set_dispatch_mock(&daemon, &mock);

    let proj = seed_project(&daemon, "gates-proj", &repo.work);
    let mut w = seed_worker(&daemon, &tmp, "GatedClaude", "claude-code", "claude-sonnet-5", true);
    w.max_concurrent = 4;
    daemon.db.update_worker(&w).unwrap();

    // 1. Live StreamEvent::RateLimit with status='rejected' persists into rate_limit_samples and gates dispatch.
    let sess_id = "sess-rl-1";
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into sessions (id, worker_id, adapter_id, transport, project_id, cwd, model, state, started_at, purpose)
                 values (?, ?, 'claude-code', 'stream', ?, ?, 'claude-sonnet-5', 'live', ?, 'work')",
                (sess_id, &w.id, &proj.id, repo.work.to_string_lossy().as_ref(), now - 5_000),
            )?;
            Ok(())
        })
        .unwrap();

    let mut turns = TurnTracker::default();
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sess_id.to_string(),
            event: json!({
                "kind": "rate_limit",
                "info": {
                    "status": "rejected",
                    "rateLimitType": "five_hour",
                    "resetsAt": (now + 3_600_000) / 1000
                }
            }),
        },
        now - 2_000,
    );

    let rl_count: i64 = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select count(*) from rate_limit_samples where worker_id = ? and status = 'rejected'",
                (&w.id,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(rl_count, 1, "rate_limit stream event must write rate_limit_samples");

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Blocked by live vendor refusal".to_string(),
            project_id: Some(proj.id.clone()),
            kind: "work".to_string(),
            finish_policy: "report-only".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    admit(&daemon.db, &task.id, now).unwrap();

    let held = run_tick_once(&daemon.rpc_state).expect("tick held");
    assert_eq!(held.dispatched, 0, "rejected rate limit must hold dispatch: {}", held.note);
    assert!(
        held.note.to_ascii_lowercase().contains("refused"),
        "expected vendor refusal note, got: {}",
        held.note
    );

    // 2. A newer fresh quota reading below gate clears the refusal.
    seed_quota(
        &daemon,
        &w.id,
        vec![QuotaWindow {
            id: "5h".into(),
            label: "5h".into(),
            percent: 25.0,
            resets_at: Some(now + 4 * 3_600_000),
            group: None,
            duration_ms: Some(5 * 3_600_000),
        }],
        now + 5_000,
    );
    let cleared = run_tick_once(&daemon.rpc_state).expect("tick cleared");
    assert_eq!(cleared.dispatched, 1, "newer fresh reading should clear refusal: {}", cleared.note);

    // 3. Stale 100% blocking window STILL refuses even with a human quota override.
    let task2 = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Blocked by stale 100%".to_string(),
            project_id: Some(proj.id.clone()),
            kind: "work".to_string(),
            finish_policy: "report-only".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let _ = daemon.db.write(|tx| {
        tx.execute(
            "update tasks set quota_override_until = ? where id = ?",
            (now + 3_600_000, &task2.id),
        )?;
        Ok(())
    });
    admit(&daemon.db, &task2.id, now).unwrap();
    seed_quota(
        &daemon,
        &w.id,
        vec![QuotaWindow {
            id: "5h".into(),
            label: "5h".into(),
            percent: 100.0,
            resets_at: Some(now + 3 * 3_600_000),
            group: None,
            duration_ms: Some(5 * 3_600_000),
        }],
        now - 30 * 60_000, // stale (30m ago)
    );
    let blocked_100 = run_tick_once(&daemon.rpc_state).expect("tick blocked 100%");
    assert_eq!(blocked_100.dispatched, 0, "100% stale window must refuse even with override");

    daemon.shutdown().await;
}

#[tokio::test]
async fn routing_e2e_sticky_worker_priority_and_warm_slot_exemption() {
    let tmp = TempDir::new("rt-sticky");
    let repo = TestGitRepo::init(tmp.path(), "repo");
    let daemon = start_test_daemon(&tmp, "rt-sticky").await;
    let now = now_ms();

    let mock = MockCli::create(
        tmp.path(),
        "rt-sticky",
        &[claude_stream_ok("sticky"), claude_stream_ok("p0")],
    );
    set_dispatch_mock(&daemon, &mock);

    let proj = seed_project(&daemon, "sticky-proj", &repo.work);
    let mut w1 = seed_worker(&daemon, &tmp, "StickyOne", "claude-code", "claude-sonnet-5", true);
    w1.max_concurrent = 1;
    daemon.db.update_worker(&w1).unwrap();
    let mut w2 = seed_worker(&daemon, &tmp, "FasterTwo", "claude-code", "claude-opus-5-5", true);
    w2.max_concurrent = 1;
    daemon.db.update_worker(&w2).unwrap();

    // Give w2 better quota so normal score would prefer w2, while w1 holds task's prior session.
    seed_quota(
        &daemon,
        &w1.id,
        vec![QuotaWindow {
            id: "5h".into(),
            label: "5h".into(),
            percent: 70.0,
            resets_at: Some(now + 4 * 3_600_000),
            group: None,
            duration_ms: Some(5 * 3_600_000),
        }],
        now,
    );
    seed_quota(
        &daemon,
        &w2.id,
        vec![QuotaWindow {
            id: "5h".into(),
            label: "5h".into(),
            percent: 5.0,
            resets_at: Some(now + 4 * 3_600_000),
            group: None,
            duration_ms: Some(5 * 3_600_000),
        }],
        now,
    );

    let conv = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Sticky conversation".to_string(),
            project_id: Some(proj.id.clone()),
            kind: "conversation".to_string(),
            priority: "P0".to_string(),
            finish_policy: "report-only".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    admit(&daemon.db, &conv.id, now).unwrap();

    let prev_sess = "sess-sticky-1";
    let prev_run = format!("r-prev-{}", Uuid::new_v4().simple());
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into sessions (id, worker_id, adapter_id, transport, project_id, cwd, model, state, started_at, closed_at, vendor_session_id, purpose)
                 values (?, ?, 'claude-code', 'stream', ?, ?, 'claude-sonnet-5', 'closed', ?, ?, 'vs-sticky-1', 'work')",
                (prev_sess, &w1.id, &proj.id, repo.work.to_string_lossy().as_ref(), now - 60_000, now - 30_000),
            )?;
            tx.execute(
                "insert into runs (id, task_id, project_id, session_id, worker_id, adapter_id, model, started_at, ended_at, outcome, kind)
                 values (?, ?, ?, ?, ?, 'claude-code', 'claude-sonnet-5', ?, ?, 'completed', 'work')",
                (&prev_run, &conv.id, &proj.id, prev_sess, &w1.id, now - 60_000, now - 30_000),
            )?;
            Ok(())
        })
        .unwrap();

    let outcome = run_tick_once(&daemon.rpc_state).expect("sticky tick");
    assert_eq!(outcome.dispatched, 1, "note={}", outcome.note);

    let (chosen_worker, basis): (Option<String>, String) = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select chosen_worker_id, basis from routing_decisions where task_id = ? order by decided_at desc limit 1",
                (&conv.id,),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(chosen_worker.as_deref(), Some(w1.id.as_str()), "conversation must stick to prior worker");
    assert_eq!(basis, "sticky", "basis must be 'sticky', got '{basis}'");

    daemon.shutdown().await;
}
