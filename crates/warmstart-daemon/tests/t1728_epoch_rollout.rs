//! Integration tests for task t1728: Auto Rollout / Epoch feature + Phase 1 stream metering.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::runtime::epoch::{
    build_daemon_epoch_brief, build_epoch_cold_start_prompt, build_live_orchestration_snapshot,
    check_pre_dispatch_rollout, complete_epoch_wrapup, effective_threshold_tokens,
    ensure_active_epoch, finalize_epoch_rollout, manual_rollout_epoch, resolve_epoch_policy,
    should_auto_rollout, EpochBriefMode, EpochStrategy, PreDispatchRollout,
};
use warmstart_daemon::runtime::turn_handler::{handle_runner_event, TurnTracker};
use warmstart_daemon::runtime::{PendingEpochWrapup, RuntimeTracker};
use warmstart_daemon::{start_daemon, DaemonConfig};
use warmstart_db::{NewProject, NewRun, NewSession, NewWorker};
use warmstart_runner::RunnerEvent;
use warmstart_workflow::lifecycle::create_task;
use warmstart_workflow::lifecycle::TaskCreateInput;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-t1728-{tag}-{}-{}",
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

fn repo_costmodels_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels")
}

async fn rpc_call(port: u16, token: &str, method: &str, params: Value) -> Value {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://127.0.0.1:{port}/rpc"))
        .bearer_auth(token)
        .json(&json!({ "id": "1", "method": method, "params": params }))
        .send()
        .await
        .expect("send rpc");
    let body: Value = resp.json().await.expect("parse rpc response");
    body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epoch_policy_resolution_and_threshold_clamping() {
    let tmp = TempDir::new("policy");
    let proj_dir = tmp.0.join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let daemon = start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        cost_models_dirs: vec![repo_costmodels_dir()],
        ..Default::default()
    })
    .await
    .expect("start daemon");
    let state = &daemon.rpc_state;
    let now = 1_700_000_000_000i64;

    let proj = state
        .db
        .insert_project(&NewProject {
            id: "proj-1".into(),
            name: "EpochProj".into(),
            root: proj_dir.to_string_lossy().into_owned(),
            vcs: "none".into(),
            created_at: now,
        })
        .unwrap();

    // Conversation defaults to Epoch strategy at fleet tier.
    let conv = create_task(
        &state.db,
        TaskCreateInput {
            title: "Orchestrator".into(),
            project_id: Some(proj.id.clone()),
            kind: "conversation".into(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let p_conv = resolve_epoch_policy(state, &conv);
    assert_eq!(p_conv.strategy, EpochStrategy::Epoch);
    assert_eq!(p_conv.strategy_source, "fleet");
    assert_eq!(p_conv.threshold_tokens, 500_000);
    assert_eq!(p_conv.effective_threshold_tokens, 500_000);
    assert_eq!(p_conv.context_window, None);
    assert!(p_conv.threshold_basis.contains("unknown"));

    // Work task defaults to Compact (autoCompact: true) at fleet tier.
    let work = create_task(
        &state.db,
        TaskCreateInput {
            title: "Work item".into(),
            project_id: Some(proj.id.clone()),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let p_work = resolve_epoch_policy(state, &work);
    assert_eq!(p_work.strategy, EpochStrategy::Compact);
    assert_eq!(p_work.strategy_source, "fleet");

    // Threshold clamps cleanly to min(configured, pct * window) when window is known.
    let (eff, basis) = effective_threshold_tokens(500_000, 0.65, Some(200_000));
    assert_eq!(eff, 130_000);
    assert!(basis.contains("130k"));

    // Project tier overrides fleet.
    let r = rpc_call(
        daemon.port,
        &daemon.token,
        "project.setPolicy",
        json!({
            "id": proj.id,
            "epoch": {
                "mode": "epoch",
                "thresholdTokens": 300_000,
                "briefMode": "daemon",
                "instructions": "Read HANDOFF.md first."
            }
        }),
    )
    .await;
    assert_eq!(r["ok"], true);
    let p_work_proj = resolve_epoch_policy(state, &work);
    assert_eq!(p_work_proj.strategy, EpochStrategy::Epoch);
    assert_eq!(p_work_proj.strategy_source, "project");
    assert_eq!(p_work_proj.threshold_tokens, 300_000);
    assert_eq!(p_work_proj.brief_mode, EpochBriefMode::Daemon);
    assert_eq!(p_work_proj.instructions, "Read HANDOFF.md first.");
    assert_eq!(p_work_proj.instructions_source, "project");

    // Task tier overrides project.
    let r = rpc_call(
        daemon.port,
        &daemon.token,
        "task.setEpochPolicy",
        json!({
            "id": work.id,
            "policy": {
                "strategy": "off",
                "thresholdTokens": 600_000,
                "instructions": "Custom task guidance."
            }
        }),
    )
    .await;
    assert_eq!(r["ok"], true);
    let work_reloaded = state.db.get_task(&work.id).unwrap().unwrap();
    let p_work_task = resolve_epoch_policy(state, &work_reloaded);
    assert_eq!(p_work_task.strategy, EpochStrategy::Off);
    assert_eq!(p_work_task.strategy_source, "task");
    assert_eq!(p_work_task.threshold_tokens, 600_000);
    assert_eq!(p_work_task.instructions, "Custom task guidance.");
    assert_eq!(p_work_task.instructions_source, "task");

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_init_usage_compact_persist_and_return_in_task_get() {
    let tmp = TempDir::new("stream-metering");
    let proj_dir = tmp.0.join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let daemon = start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        cost_models_dirs: vec![repo_costmodels_dir()],
        ..Default::default()
    })
    .await
    .expect("start daemon");
    let state = &daemon.rpc_state;
    let now = 1_700_000_000_000i64;

    state
        .db
        .insert_worker(&NewWorker {
            id: "w-agy".into(),
            adapter_id: "antigravity-cli".into(),
            label: "Agy".into(),
            isolation_root: tmp.0.join("iso").to_string_lossy().into_owned(),
            created_at: now,
        })
        .unwrap();
    let task = create_task(
        &state.db,
        TaskCreateInput {
            title: "Stream metering".into(),
            kind: "conversation".into(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    state
        .db
        .insert_session(&NewSession {
            id: "sess-1".into(),
            worker_id: "w-agy".into(),
            adapter_id: "antigravity-cli".into(),
            transport: "stream".into(),
            cwd: proj_dir.to_string_lossy().into_owned(),
            state: "live".into(),
            started_at: now,
            project_id: None,
            model: Some("gemini-4-hydrogen".into()),
            effort: None,
        })
        .unwrap();
    state
        .db
        .insert_run(&NewRun {
            id: "run-1".into(),
            worker_id: "w-agy".into(),
            started_at: now,
            task_id: Some(task.id.clone()),
            project_id: None,
            session_id: Some("sess-1".into()),
            adapter_id: Some("antigravity-cli".into()),
            model: Some("gemini-4-hydrogen".into()),
        })
        .unwrap();

    let tracker = RuntimeTracker::new();
    let mut turns = TurnTracker::new();

    // 1. Init saves vendor_session_id.
    handle_runner_event(
        state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-1".into(),
            event: json!({
                "kind": "init",
                "session_id": "agy-conv-abc",
                "model": "gemini-4-hydrogen"
            }),
        },
        now + 100,
    );
    let sess = state.db.get_session("sess-1").unwrap().unwrap();
    assert_eq!(sess.vendor_session_id.as_deref(), Some("agy-conv-abc"));

    // 2. Non-final step Usage updates context_tokens & cache_expires_at.
    handle_runner_event(
        state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-1".into(),
            event: json!({
                "kind": "usage",
                "final": false,
                "usage": { "input": 120_000, "output": 500, "cacheRead": 80_000, "cacheWrite": 0 }
            }),
        },
        now + 200,
    );
    let sess = state.db.get_session("sess-1").unwrap().unwrap();
    assert_eq!(sess.context_tokens, Some(200_000));
    assert!(sess.last_request_started_at.is_some());

    // Final cumulative Usage MUST NOT overwrite step-level context_tokens on Agy!
    handle_runner_event(
        state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-1".into(),
            event: json!({
                "kind": "usage",
                "final": true,
                "usage": { "input": 900_000, "output": 2000, "cacheRead": 800_000, "cacheWrite": 0 }
            }),
        },
        now + 300,
    );
    let sess = state.db.get_session("sess-1").unwrap().unwrap();
    assert_eq!(sess.context_tokens, Some(200_000));

    // 3. Compact event persists into compactions and resets tokens_since_compact.
    handle_runner_event(
        state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-1".into(),
            event: json!({
                "kind": "compact",
                "pre_tokens": 258_000,
                "duration_ms": 1400,
                "trigger": "checkpoint"
            }),
        },
        now + 400,
    );
    let sess = state.db.get_session("sess-1").unwrap().unwrap();
    assert_eq!(sess.tokens_since_compact, 0);
    assert!(turns.get("sess-1").unwrap().vendor_compact_seen);

    // 4. task.get returns the persisted compaction row and epoch policy fields.
    let res = rpc_call(daemon.port, &daemon.token, "task.get", json!({ "id": task.id })).await;
    assert_eq!(res["ok"], true);
    let comps = res["result"]["compactions"].as_array().unwrap();
    assert_eq!(comps.len(), 1);
    assert_eq!(comps[0]["preTokens"], 258_000);
    assert_eq!(comps[0]["trigger"], "checkpoint");
    assert_eq!(res["result"]["resolvedEpochPolicy"]["strategy"], "epoch");

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollout_lifecycle_anti_loop_snapshot_and_manual_rpc() {
    let tmp = TempDir::new("lifecycle");
    let proj_dir = tmp.0.join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    std::fs::write(proj_dir.join("AGENTS.md"), "# Rules").unwrap();
    std::fs::write(proj_dir.join("HANDOFF.md"), "# Handoff").unwrap();
    let daemon = start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        cost_models_dirs: vec![repo_costmodels_dir()],
        ..Default::default()
    })
    .await
    .expect("start daemon");
    let state = &daemon.rpc_state;
    let now = 1_700_000_000_000i64;

    let proj = state
        .db
        .insert_project(&NewProject {
            id: "p1".into(),
            name: "OrchProj".into(),
            root: proj_dir.to_string_lossy().into_owned(),
            vcs: "none".into(),
            created_at: now,
        })
        .unwrap();
    let parent = create_task(
        &state.db,
        TaskCreateInput {
            title: "Parent orchestrator".into(),
            project_id: Some(proj.id.clone()),
            kind: "conversation".into(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let child = create_task(
        &state.db,
        TaskCreateInput {
            title: "Child worker task".into(),
            project_id: Some(proj.id.clone()),
            parent_task_id: Some(parent.id.clone()),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into task_commits (task_id, sha, subject, recorded_at, source)
                 values (?, 'abcdef123456', 'feat: wire epochs', ?, 'landing')",
                (&parent.id, now),
            )?;
            tx.execute(
                "insert into delegation_brief_alarms (task_id, enabled, interval_minutes, early_on_settle, next_brief_at, created_at, updated_at)
                 values (?, 1, 15, 1, ?, ?, ?)",
                (&parent.id, now + 900_000, now, now),
            )?;
            Ok(())
        })
        .unwrap();

    // Live orchestration snapshot includes child, alarm, and commit.
    let snap = build_live_orchestration_snapshot(state, &parent);
    assert!(snap.contains(&format!("t{}", child.seq)));
    assert!(snap.contains("abcdef12"));
    assert!(snap.contains("every 15 min"));

    // Epoch 1 created lazily.
    let ep1 = ensure_active_epoch(state, &parent.id, now).unwrap();
    assert_eq!(ep1.epoch_num, 1);

    // Threshold & anti-loop guard checks.
    state
        .db
        .insert_worker(&NewWorker {
            id: "w1".into(),
            adapter_id: "claude-code".into(),
            label: "Claude".into(),
            isolation_root: tmp.0.join("iso").to_string_lossy().into_owned(),
            created_at: now,
        })
        .unwrap();
    let mut sess = state
        .db
        .insert_session(&NewSession {
            id: "s1".into(),
            worker_id: "w1".into(),
            adapter_id: "claude-code".into(),
            transport: "stream".into(),
            cwd: proj_dir.to_string_lossy().into_owned(),
            state: "live".into(),
            started_at: now,
            project_id: Some(proj.id.clone()),
            model: None,
            effort: None,
        })
        .unwrap();
    sess.context_tokens = Some(520_000);
    state.db.update_session(&sess).unwrap();
    let tracker = RuntimeTracker::new();
    let decision = should_auto_rollout(state, &tracker, &parent, &ep1, Some(&sess), false, now);
    assert_eq!(decision.as_ref().map(|d| d.trigger.as_str()), Some("threshold"));

    // Anti-loop: rolling_out epoch refuses a second trigger.
    let mut ep1_rolling = ep1.clone();
    ep1_rolling.status = "rolling_out".into();
    assert!(should_auto_rollout(state, &tracker, &parent, &ep1_rolling, Some(&sess), true, now).is_none());

    // Finalize Epoch 2 with Daemon Brief and assert idempotency.
    let daemon_brief = build_daemon_epoch_brief(
        state,
        &parent,
        Some(&proj),
        &proj_dir,
        "Verify tests.",
        1,
        "threshold",
        Some(520_000),
    );
    assert!(daemon_brief.contains("AGENTS.md"));
    assert!(daemon_brief.contains("HANDOFF.md"));
    assert!(daemon_brief.contains("Verify tests."));
    let ep2 = finalize_epoch_rollout(
        state,
        &parent.id,
        &ep1.id,
        Some("s1"),
        "threshold",
        Some(520_000),
        Some(500_000),
        &daemon_brief,
        "daemon",
        false,
        now + 1000,
    )
    .unwrap()
    .expect("first finalize creates Epoch 2");
    assert_eq!(ep2.epoch_num, 2);
    // Re-running finalize on closed ep1 is a no-op!
    assert!(finalize_epoch_rollout(
        state,
        &parent.id,
        &ep1.id,
        Some("s1"),
        "threshold",
        Some(520_000),
        Some(500_000),
        "duplicate",
        "daemon",
        false,
        now + 2000,
    )
    .unwrap()
    .is_none());

    // Cold-start prompt for Epoch 2 includes brief & snapshot, no stale Prior run summary.
    let ep2_prompt = build_epoch_cold_start_prompt(
        state,
        &parent,
        Some(&proj),
        &proj_dir,
        false,
        &ep2,
        &["Continue orchestration".into()],
        &[],
        &[],
    );
    assert!(ep2_prompt.contains("(Epoch 2)"));
    assert!(ep2_prompt.contains("## Epoch 2 Brief"));
    assert!(!ep2_prompt.contains("## Prior run summary"));

    // Warm wrap-up completion prefers fresh handoff_note over reply text.
    let mut parent_fresh = state.db.get_task(&parent.id).unwrap().unwrap();
    parent_fresh.handoff_note = Some("Fresh handoff_note brief.".into());
    parent_fresh.updated_at = now + 5000;
    state.db.update_task(&parent_fresh).unwrap();
    complete_epoch_wrapup(
        state,
        &tracker,
        "s-wrap",
        PendingEpochWrapup {
            task_id: parent.id.clone(),
            closing_epoch_id: ep2.id.clone(),
            closing_epoch_num: 2,
            trigger: "manual".into(),
            trigger_context_tokens: Some(410_000),
            threshold_tokens: Some(500_000),
            instructions: String::new(),
            workspace_path: proj_dir.clone(),
            requested_at: now + 4000,
            requeue_after_rollout: false,
            is_dedicated_wrapup_session: false,
            original_session_id: "s1".into(),
        },
        "Fallback reply text.",
        false,
        now + 6000,
    );
    let ep3 = state.db.active_task_epoch(&parent.id).unwrap().unwrap();
    assert_eq!(ep3.epoch_num, 3);
    assert_eq!(ep3.handoff_source.as_deref(), Some("agent"));
    assert!(ep3
        .handoff_brief
        .as_deref()
        .unwrap()
        .contains("Fresh handoff_note brief."));

    // manual_rollout_epoch refuses while task is running.
    let mut parent_running = state.db.get_task(&parent.id).unwrap().unwrap();
    parent_running.status = "running".into();
    state.db.update_task(&parent_running).unwrap();
    let refused = manual_rollout_epoch(
        state,
        &tracker,
        &parent_running,
        Some("should fail"),
        None,
        Some(EpochBriefMode::Daemon),
        now + 7000,
    );
    assert!(refused.is_err());

    // manual_rollout_epoch via RPC succeeds when resting and posts epoch.rolled_over divider.
    parent_running.status = "paused_user".into();
    state.db.update_task(&parent_running).unwrap();
    let rpc_res = rpc_call(
        daemon.port,
        &daemon.token,
        "task.rolloutEpoch",
        json!({ "id": parent.id, "brief": "Human curated brief for Epoch 4." }),
    )
    .await;
    assert_eq!(rpc_res["ok"], true);
    assert_eq!(rpc_res["result"]["epoch"]["epochNum"], 4);
    assert_eq!(rpc_res["result"]["epoch"]["handoffSource"], "human");

    let get_res = rpc_call(daemon.port, &daemon.token, "task.get", json!({ "id": parent.id })).await;
    let divider_count = get_res["result"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["event"] == "epoch.rolled_over")
        .count();
    assert_eq!(divider_count, 3);

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_final_cumulative_usage_does_not_trigger_spurious_rollout() {
    let tmp = TempDir::new("codex-ctx");
    let data_dir = tmp.0.join("data");
    let proj_dir = tmp.0.join("proj");
    let codex_home = tmp.0.join("codex-home");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&proj_dir).unwrap();
    let rollout_dir = codex_home.join("sessions/2026/12/28");
    std::fs::create_dir_all(&rollout_dir).unwrap();

    let vendor_sid = "01a2bf98-9112-7761-9d40-8ca4b233c240";
    let rollout_path = rollout_dir.join(format!("rollout-2026-12-28T18-19-36-{vendor_sid}.jsonl"));
    let write_rollout = |total_in: u64, last_in: u64| {
        let rec = json!({
            "timestamp": "2026-12-29T02:24:01.818Z",
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": total_in,
                        "cached_input_tokens": total_in.saturating_sub(86_931),
                        "cache_write_input_tokens": 0,
                        "output_tokens": 8_898
                    },
                    "last_token_usage": {
                        "input_tokens": last_in,
                        "cached_input_tokens": last_in.saturating_sub(500),
                        "cache_write_input_tokens": 0,
                        "output_tokens": 456
                    },
                    "model_context_window": 475_000
                }
            }
        });
        std::fs::write(&rollout_path, format!("{rec}\n")).unwrap();
    };
    write_rollout(2_030_437, 98_252);

    let daemon = start_daemon(DaemonConfig {
        data_dir: Some(data_dir.clone()),
        port: 0,
        cost_models_dirs: vec![repo_costmodels_dir()],
        ..Default::default()
    })
    .await
    .expect("start daemon");

    let state = &daemon.rpc_state;
    let tracker = RuntimeTracker::new();
    let mut turns = TurnTracker::new();
    let now = 1_798_511_000_000_i64;

    state
        .db
        .insert_worker(&NewWorker {
            id: "w-codex".into(),
            label: "CodexFirst".into(),
            adapter_id: "openai-compatible".into(),
            isolation_root: codex_home.to_string_lossy().into_owned(),
            created_at: now,
        })
        .unwrap();
    let project = state
        .db
        .insert_project(&NewProject {
            id: "p-codex".into(),
            name: "awardtracker".into(),
            root: proj_dir.to_string_lossy().into_owned(),
            vcs: "git".into(),
            created_at: now,
        })
        .unwrap();
    let task = create_task(
        &state.db,
        TaskCreateInput {
            project_id: Some(project.id.clone()),
            title: "t1747 regression".into(),
            kind: "conversation".into(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let ep1 = ensure_active_epoch(state, &task.id, now).unwrap();

    state
        .db
        .insert_session(&NewSession {
            id: "sess-codex".into(),
            worker_id: "w-codex".into(),
            adapter_id: "openai-compatible".into(),
            transport: "stream".into(),
            project_id: Some(project.id.clone()),
            cwd: proj_dir.to_string_lossy().into_owned(),
            state: "live".into(),
            model: Some("gpt-6.2-sol".into()),
            effort: Some("high".into()),
            started_at: now,
        })
        .unwrap();
    state
        .db
        .insert_run(&NewRun {
            id: "run-codex".into(),
            task_id: Some(task.id.clone()),
            project_id: Some(project.id.clone()),
            session_id: Some("sess-codex".into()),
            worker_id: "w-codex".into(),
            adapter_id: Some("openai-compatible".into()),
            model: Some("gpt-6.2-sol".into()),
            started_at: now,
        })
        .unwrap();
    state
        .db
        .write(|tx| {
            tx.execute(
                "update runs set epoch_id = ? where id = 'run-codex'",
                (&ep1.id,),
            )?;
            Ok(())
        })
        .unwrap();

    // 1. Codex Init records vendor_session_id.
    handle_runner_event(
        state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-codex".into(),
            event: json!({
                "kind": "init",
                "session_id": vendor_sid,
                "model": "gpt-6.2-sol"
            }),
        },
        now + 100,
    );

    // 2. Codex turn.completed emits ONLY final: true cumulative Usage (86,931 + 1,943,506 = 2,030,437).
    handle_runner_event(
        state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-codex".into(),
            event: json!({
                "kind": "usage",
                "final": true,
                "usage": {
                    "input": 86_931,
                    "output": 8_898,
                    "cacheRead": 1_943_506,
                    "cacheWrite": 0
                }
            }),
        },
        now + 200,
    );
    let sess = state.db.get_session("sess-codex").unwrap().unwrap();
    assert_eq!(
        sess.context_tokens, None,
        "cumulative final Usage must never populate sessions.context_tokens"
    );
    assert!(sess.tokens_since_compact > 0);
    assert!(sess.last_request_started_at.is_some());

    // 3. Refreshing from the Codex rollout JSONL populates real last_token_usage (98,252).
    let refreshed =
        warmstart_daemon::runtime::transcript_tailer::refresh_session_context_from_adapter(
            state,
            "sess-codex",
        );
    assert_eq!(refreshed, Some(98_252));
    let sess = state.db.get_session("sess-codex").unwrap().unwrap();
    assert_eq!(sess.context_tokens, Some(98_252));

    // Must NOT trigger auto-rollout at 98,252 < 500,000.
    let task_fresh = state.db.get_task(&task.id).unwrap().unwrap();
    assert_eq!(
        resolve_epoch_policy(state, &task_fresh).strategy,
        EpochStrategy::Epoch
    );
    assert!(
        should_auto_rollout(state, &tracker, &task_fresh, &ep1, Some(&sess), false, now + 300)
            .is_none()
    );

    // 4. When real single-request context reaches 512,000 >= 500,000, auto-rollout triggers cleanly.
    write_rollout(8_000_000, 512_000);
    let refreshed_high =
        warmstart_daemon::runtime::transcript_tailer::refresh_session_context_from_adapter(
            state,
            "sess-codex",
        );
    assert_eq!(refreshed_high, Some(512_000));
    let sess_high = state.db.get_session("sess-codex").unwrap().unwrap();
    let decision = should_auto_rollout(
        state,
        &tracker,
        &task_fresh,
        &ep1,
        Some(&sess_high),
        false,
        now + 400,
    )
    .expect("threshold rollout should fire on real context size");
    assert_eq!(decision.trigger, "threshold");
    assert_eq!(decision.trigger_context_tokens, Some(512_000));
    assert_eq!(decision.threshold_tokens, 500_000);

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1795_rollout_waits_for_next_user_message_instead_of_parking_turn_end() {
    let tmp = TempDir::new("t1795-lazy-rollout");
    let proj_dir = tmp.0.join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let daemon = start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        cost_models_dirs: vec![repo_costmodels_dir()],
        ..Default::default()
    })
    .await
    .expect("start daemon");
    let state = &daemon.rpc_state;
    let now = 1_798_600_000_000_i64;

    let mut worker = state
        .db
        .insert_worker(&NewWorker {
            id: "w-agy".into(),
            adapter_id: "antigravity-cli".into(),
            label: "Antigravity".into(),
            isolation_root: tmp.0.join("iso").to_string_lossy().into_owned(),
            created_at: now,
        })
        .unwrap();
    worker.enabled = false;
    state.db.update_worker(&worker).unwrap();

    let proj = state
        .db
        .insert_project(&NewProject {
            id: "p-t1795".into(),
            name: "taxreturn4all".into(),
            root: proj_dir.to_string_lossy().into_owned(),
            vcs: "none".into(),
            created_at: now,
        })
        .unwrap();
    let mut task = create_task(
        &state.db,
        TaskCreateInput {
            title: "Plan IRS assurance testing".into(),
            project_id: Some(proj.id.clone()),
            kind: "conversation".into(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    task.status = "running".into();
    state.db.update_task(&task).unwrap();
    let ep1 = ensure_active_epoch(state, &task.id, now).unwrap();

    // Seed an opening prompt and run/session in Epoch 1.
    state
        .db
        .insert_session(&NewSession {
            id: "sess-t1795-1".into(),
            worker_id: worker.id.clone(),
            adapter_id: "antigravity-cli".into(),
            transport: "stream".into(),
            cwd: proj_dir.to_string_lossy().into_owned(),
            state: "live".into(),
            started_at: now,
            project_id: Some(proj.id.clone()),
            model: Some("gemini-4-hydrogen".into()),
            effort: None,
        })
        .unwrap();
    state
        .db
        .insert_run(&NewRun {
            id: "run-t1795-1".into(),
            worker_id: worker.id.clone(),
            started_at: now,
            task_id: Some(task.id.clone()),
            project_id: Some(proj.id.clone()),
            session_id: Some("sess-t1795-1".into()),
            adapter_id: Some("antigravity-cli".into()),
            model: Some("gemini-4-hydrogen".into()),
        })
        .unwrap();
    state
        .db
        .write(|tx| {
            tx.execute(
                "update runs set epoch_id = ? where id = 'run-t1795-1'",
                (&ep1.id,),
            )?;
            tx.execute(
                "insert into task_messages (task_id, role, text, run_id, ts, delivered_at, queued, sort_order)
                 values (?, 'human', 'Plan the IRS assurance integration.', null, ?, ?, 0, 0)",
                (&task.id, now, now),
            )?;
            Ok(())
        })
        .unwrap();

    let tracker = RuntimeTracker::new();
    let mut turns = TurnTracker::new();

    // 1. Vendor auto-compact occurs during Turn 1 (post-compact context = 36k).
    handle_runner_event(
        state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-t1795-1".into(),
            event: json!({
                "kind": "compact",
                "pre_tokens": 258_000,
                "duration_ms": 1_200,
                "trigger": "auto"
            }),
        },
        now + 100,
    );
    handle_runner_event(
        state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-t1795-1".into(),
            event: json!({
                "kind": "usage",
                "final": false,
                "usage": { "input": 36_000, "output": 200, "cacheRead": 0, "cacheWrite": 0 }
            }),
        },
        now + 200,
    );

    // 2. Turn 1 finishes normally with NO queued user message.
    handle_runner_event(
        state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-t1795-1".into(),
            event: json!({
                "kind": "result",
                "result": "How would you like to proceed?"
            }),
        },
        now + 300,
    );

    // Task parks idle; Epoch 1 MUST remain active with zero epoch.rolled_over dividers.
    let parked = state.db.get_task(&task.id).unwrap().unwrap();
    assert_eq!(parked.status, "idle");
    let active_after_turn = state.db.active_task_epoch(&task.id).unwrap().unwrap();
    assert_eq!(active_after_turn.id, ep1.id);
    assert_eq!(active_after_turn.epoch_num, 1);
    let get_before = rpc_call(daemon.port, &daemon.token, "task.get", json!({ "id": task.id })).await;
    assert_eq!(get_before["ok"], true);
    let dividers_before = get_before["result"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["event"] == "epoch.rolled_over")
        .count();
    assert_eq!(dividers_before, 0, "epoch must not roll over while task parks");

    // 3. User now types a follow-up message.
    let msg_res = rpc_call(
        daemon.port,
        &daemon.token,
        "task.message",
        json!({ "id": task.id, "text": "Start with Stage 1." }),
    )
    .await;
    assert_eq!(msg_res["ok"], true);

    // Pre-dispatch rollout (invoked when the user's message is dispatched) now starts Epoch 2.
    let ep2 = match check_pre_dispatch_rollout(state, &tracker, &parked, now + 10_000) {
        PreDispatchRollout::Proceed(ep) => ep,
        PreDispatchRollout::Hold(reason) => panic!("expected Epoch 2 proceed, got hold: {reason}"),
    };
    assert_eq!(ep2.epoch_num, 2);
    assert_eq!(ep2.trigger, "vendor_compact");
    assert_eq!(ep2.trigger_context_tokens, Some(36_000));
    let brief = ep2.handoff_brief.as_deref().expect("epoch 2 brief");
    assert!(!brief.contains("Start with Stage 1."), "undelivered user message should not leak into brief");

    let get_after = rpc_call(daemon.port, &daemon.token, "task.get", json!({ "id": task.id })).await;
    assert_eq!(get_after["ok"], true);
    let dividers_after: Vec<&Value> = get_after["result"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["event"] == "epoch.rolled_over")
        .collect();
    assert_eq!(dividers_after.len(), 1);
    assert!(dividers_after[0]["text"]
        .as_str()
        .unwrap()
        .starts_with("Epoch 2 started"));

    // 4. Clean SessionExit without result (and no queued follow-up) also stays in Epoch 2.
    let mut task_running2 = state.db.get_task(&task.id).unwrap().unwrap();
    task_running2.status = "running".into();
    state.db.update_task(&task_running2).unwrap();
    state
        .db
        .insert_session(&NewSession {
            id: "sess-t1795-2".into(),
            worker_id: worker.id.clone(),
            adapter_id: "antigravity-cli".into(),
            transport: "stream".into(),
            cwd: proj_dir.to_string_lossy().into_owned(),
            state: "live".into(),
            started_at: now + 11_000,
            project_id: Some(proj.id.clone()),
            model: Some("gemini-4-hydrogen".into()),
            effort: None,
        })
        .unwrap();
    state
        .db
        .insert_run(&NewRun {
            id: "run-t1795-2".into(),
            worker_id: worker.id.clone(),
            started_at: now + 11_000,
            task_id: Some(task.id.clone()),
            project_id: Some(proj.id.clone()),
            session_id: Some("sess-t1795-2".into()),
            adapter_id: Some("antigravity-cli".into()),
            model: Some("gemini-4-hydrogen".into()),
        })
        .unwrap();
    state
        .db
        .write(|tx| {
            tx.execute(
                "update runs set epoch_id = ? where id = 'run-t1795-2'",
                (&ep2.id,),
            )?;
            Ok(())
        })
        .unwrap();
    handle_runner_event(
        state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-t1795-2".into(),
            event: json!({
                "kind": "usage",
                "final": false,
                "usage": { "input": 520_000, "output": 100, "cacheRead": 0, "cacheWrite": 0 }
            }),
        },
        now + 11_100,
    );
    handle_runner_event(
        state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: "sess-t1795-2".into(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 11_200,
    );
    let active_after_exit = state.db.active_task_epoch(&task.id).unwrap().unwrap();
    assert_eq!(active_after_exit.epoch_num, 2, "clean exit must not eagerly start Epoch 3");

    // 5. Queued human follow-up already waiting at turn end DOES roll over immediately.
    let mut task_running3 = state.db.get_task(&task.id).unwrap().unwrap();
    task_running3.status = "running".into();
    state.db.update_task(&task_running3).unwrap();
    state
        .db
        .insert_session(&NewSession {
            id: "sess-t1795-3".into(),
            worker_id: worker.id.clone(),
            adapter_id: "antigravity-cli".into(),
            transport: "stream".into(),
            cwd: proj_dir.to_string_lossy().into_owned(),
            state: "live".into(),
            started_at: now + 11_250,
            project_id: Some(proj.id.clone()),
            model: Some("gemini-4-hydrogen".into()),
            effort: None,
        })
        .unwrap();
    state
        .db
        .insert_run(&NewRun {
            id: "run-t1795-3".into(),
            worker_id: worker.id.clone(),
            started_at: now + 11_250,
            task_id: Some(task.id.clone()),
            project_id: Some(proj.id.clone()),
            session_id: Some("sess-t1795-3".into()),
            adapter_id: Some("antigravity-cli".into()),
            model: Some("gemini-4-hydrogen".into()),
        })
        .unwrap();
    state
        .db
        .write(|tx| {
            tx.execute(
                "update runs set epoch_id = ? where id = 'run-t1795-3'",
                (&ep2.id,),
            )?;
            tx.execute(
                "insert into task_messages (task_id, role, text, run_id, ts, delivered_at, queued, sort_order)
                 values (?, 'human', 'Queued follow-up while running.', null, ?, null, 1, 10)",
                (&task.id, now + 11_300),
            )?;
            Ok(())
        })
        .unwrap();
    handle_runner_event(
        state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-t1795-3".into(),
            event: json!({
                "kind": "usage",
                "final": false,
                "usage": { "input": 520_000, "output": 100, "cacheRead": 0, "cacheWrite": 0 }
            }),
        },
        now + 11_350,
    );
    handle_runner_event(
        state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: "sess-t1795-3".into(),
            event: json!({
                "kind": "result",
                "result": "Finished turn 3."
            }),
        },
        now + 11_400,
    );
    let active_after_queued = state.db.active_task_epoch(&task.id).unwrap().unwrap();
    assert_eq!(
        active_after_queued.epoch_num, 3,
        "queued follow-up at turn end should roll over before dispatching next turn"
    );

    daemon.shutdown().await;
}
