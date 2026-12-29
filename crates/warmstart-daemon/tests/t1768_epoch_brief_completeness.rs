//! Regression & completeness tests for task t1768: Epoch Brief & cold-start prompt integrity.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::runtime::epoch::{
    build_daemon_epoch_brief, build_epoch_cold_start_prompt_for_caps, check_pre_dispatch_rollout,
    ensure_active_epoch, manual_rollout_epoch, EpochBriefMode, PreDispatchRollout,
};
use warmstart_daemon::runtime::prompt_dispatch::PromptToolCaps;
use warmstart_daemon::runtime::RuntimeTracker;
use warmstart_daemon::{start_daemon, DaemonConfig};
use warmstart_db::{NewProject, NewRun, NewSession, NewWorker};
use warmstart_workflow::lifecycle::{create_task, TaskCreateInput};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-t1768-{tag}-{}-{}",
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

fn git_cmd(cwd: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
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
    resp.json().await.expect("parse rpc response")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1754_cancelled_epoch1_backfilled_opening_and_git_workspace() {
    let tmp = TempDir::new("t1754");
    let proj_dir = tmp.0.join("repo");
    std::fs::create_dir_all(&proj_dir).unwrap();
    std::fs::write(proj_dir.join("AGENTS.md"), "# Agent rules\n").unwrap();
    std::fs::write(proj_dir.join("HANDOFF.md"), "# Handoff\n").unwrap();
    std::fs::write(proj_dir.join("README.md"), "# Readme\n").unwrap();
    std::fs::write(proj_dir.join("tracked.rs"), "fn main() {}\n").unwrap();

    git_cmd(&proj_dir, &["init", "-b", "main"]);
    git_cmd(&proj_dir, &["config", "user.name", "Test"]);
    git_cmd(&proj_dir, &["config", "user.email", "test@example.invalid"]);
    git_cmd(&proj_dir, &["add", "."]);
    git_cmd(&proj_dir, &["commit", "-m", "initial"]);

    // Task branch ahead of main with one unlanded commit, one modified tracked file, and one untracked file.
    git_cmd(
        &proj_dir,
        &["switch", "-c", "warmstart/t1754-state-forms"],
    );
    std::fs::write(proj_dir.join("az.rs"), "pub fn az() {}\n").unwrap();
    git_cmd(&proj_dir, &["add", "az.rs"]);
    git_cmd(&proj_dir, &["commit", "-m", "feat: add 2026 AZ form"]);
    std::fs::write(proj_dir.join("tracked.rs"), "fn main() { az(); }\n").unwrap();
    std::fs::write(proj_dir.join("nm_notes.md"), "NM unblocked\n").unwrap();

    let daemon = start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        cost_models_dirs: vec![repo_costmodels_dir()],
        ..Default::default()
    })
    .await
    .expect("start daemon");
    let state = &daemon.rpc_state;
    let now = 1_798_507_098_000i64;

    let proj = state
        .db
        .insert_project(&NewProject {
            id: "proj-tax".into(),
            name: "taxreturn4all".into(),
            root: proj_dir.to_string_lossy().into_owned(),
            vcs: "git".into(),
            created_at: now - 10_000,
        })
        .unwrap();

    // Keep worker disabled so scheduler never spawns any real CLI.
    let mut worker = state
        .db
        .insert_worker(&NewWorker {
            id: "w-agy".into(),
            adapter_id: "antigravity-cli".into(),
            label: "Antigravity".into(),
            isolation_root: tmp.0.join("iso").to_string_lossy().into_owned(),
            created_at: now - 10_000,
        })
        .unwrap();
    worker.enabled = false;
    state.db.update_worker(&worker).unwrap();

    let mut task = create_task(
        &state.db,
        TaskCreateInput {
            title: "Check 2026 state return forms and prepare available ones".into(),
            project_id: Some(proj.id.clone()),
            kind: "conversation".into(),
            ..Default::default()
        },
        now - 10_000,
    )
    .unwrap();
    task.branch = Some("warmstart/t1754-state-forms".into());
    state.db.update_task(&task).unwrap();

    let ep1 = ensure_active_epoch(state, &task.id, now - 10_000).unwrap();
    let mut sess = state
        .db
        .insert_session(&NewSession {
            id: "sess-ep1".into(),
            worker_id: worker.id.clone(),
            adapter_id: "antigravity-cli".into(),
            transport: "stream".into(),
            cwd: proj_dir.to_string_lossy().into_owned(),
            state: "closed".into(),
            started_at: now - 9_000,
            project_id: Some(proj.id.clone()),
            model: Some("gemini-4-hydrogen".into()),
            effort: None,
        })
        .unwrap();
    sess.context_tokens = Some(230_985);
    state.db.update_session(&sess).unwrap();

    let run1 = state
        .db
        .insert_run(&NewRun {
            id: "run-ep1-1234".into(),
            worker_id: worker.id.clone(),
            started_at: now - 9_000,
            task_id: Some(task.id.clone()),
            project_id: Some(proj.id.clone()),
            session_id: Some(sess.id.clone()),
            adapter_id: Some("antigravity-cli".into()),
            model: Some("gemini-4-hydrogen".into()),
        })
        .unwrap();
    let activity_json = json!([
        { "text": "Audited AZ and GA 2026 PDFs", "ts": now - 5_000 },
        { "text": "Drafting NM unblock patch", "ts": now - 4_000 }
    ])
    .to_string();
    state
        .db
        .write(|tx| {
            tx.execute(
                "update runs set outcome = 'cancelled', ended_at = ?, epoch_id = ?, activity_json = ? where id = ?",
                (now - 3_000, &ep1.id, &activity_json, &run1.id),
            )?;
            // Record vendor compaction during Epoch 1.
            tx.execute(
                "insert into compactions (session_id, task_id, trigger, reason, pre_tokens, post_tokens, duration_ms, asked_at, landed_at, ts)
                 values (?, ?, 'auto', null, 513242, null, 35455, null, ?, ?)",
                (&sess.id, &task.id, now - 4_000, now - 4_000),
            )?;
            // Simulate real t1754 DB ordering: later `Resume` message has a LOWER `id` than
            // the backfilled opening prompt at `sort_order = 0`.
            tx.execute(
                "insert into task_messages (task_id, role, text, run_id, ts, delivered_at, event, detail, queued, sort_order)
                 values (?, 'human', 'Resume', null, ?, null, null, null, 0, 2)",
                (&task.id, now - 500),
            )?;
            tx.execute(
                "insert into task_messages (task_id, role, text, run_id, ts, delivered_at, event, detail, queued, sort_order)
                 values (?, 'human', 'Multiple states have not published 2026 return forms. Please audit and prepare ready ones.', null, ?, ?, null, null, 0, 0)",
                (&task.id, now - 10_000, now - 10_000),
            )?;
            Ok(())
        })
        .unwrap();

    // Trigger pre-dispatch rollover into Epoch 2.
    let tracker = RuntimeTracker::new();
    let ep2 = match check_pre_dispatch_rollout(state, &tracker, &task, now) {
        PreDispatchRollout::Proceed(ep) => ep,
        PreDispatchRollout::Hold(reason) => panic!("expected proceed with Epoch 2, got hold: {reason}"),
    };
    assert_eq!(ep2.epoch_num, 2);
    assert_eq!(ep2.trigger, "vendor_compact");
    assert_eq!(ep2.handoff_source.as_deref(), Some("daemon"));

    let brief = ep2.handoff_brief.as_deref().expect("epoch 2 brief");
    assert!(brief.contains("## Task Objective"), "missing objective:\n{brief}");
    assert!(
        brief.contains("Multiple states have not published 2026 return forms"),
        "missing backfilled opening prompt:\n{brief}"
    );
    assert!(
        brief.contains("## Workspace & Run State"),
        "missing workspace state:\n{brief}"
    );
    assert!(
        brief.contains("warmstart/t1754-state-forms"),
        "missing branch name:\n{brief}"
    );
    assert!(
        brief.contains("feat: add 2026 AZ form"),
        "missing unlanded commit:\n{brief}"
    );
    assert!(brief.contains("tracked.rs"), "missing dirty file:\n{brief}");
    assert!(brief.contains("nm_notes.md"), "missing untracked file:\n{brief}");
    assert!(
        brief.contains("cancelled") && brief.contains("Drafting NM unblock patch"),
        "missing cancelled run activity summary:\n{brief}"
    );
    // Undelivered triggering message `Resume` must NOT appear inside the brief recap.
    assert!(
        !brief.contains("[human] Resume") && !brief.contains("**[human]** Resume"),
        "undelivered Resume leaked into brief:\n{brief}"
    );

    // Cold-start prompt carries the full shared workspace contract and avoids duplicating orientation docs.
    let ep2_prompt = build_epoch_cold_start_prompt_for_caps(
        state,
        &task,
        Some(&proj),
        &proj_dir,
        false,
        &ep2,
        &["Resume".to_string()],
        &[],
        &[],
        PromptToolCaps {
            mcp: false,
            agent_cli: true,
        },
    );
    assert!(
        ep2_prompt.contains("do not push or modify the main checkout directly"),
        "missing workspace safety rule:\n{ep2_prompt}"
    );
    assert!(
        ep2_prompt.contains("warmstart-agent task_complete"),
        "missing CLI completion contract:\n{ep2_prompt}"
    );
    assert!(
        ep2_prompt.contains("warmstart-agent ask_human"),
        "missing CLI ask_human contract:\n{ep2_prompt}"
    );
    assert!(
        ep2_prompt.contains("warmstart-agent help"),
        "missing CLI help contract:\n{ep2_prompt}"
    );
    assert_eq!(
        ep2_prompt.matches("Read these orientation files first").count(),
        1,
        "orientation docs line duplicated:\n{ep2_prompt}"
    );
    assert_eq!(
        ep2_prompt.matches("Resume").count(),
        1,
        "triggering Resume duplicated:\n{ep2_prompt}"
    );

    // Verify `epoch.rolled_over` row has non-null monotonic sort_order and full detail via RPC.
    let sort_order: Option<i64> = state
        .db
        .read(|conn| {
            conn.query_row(
                "select sort_order from task_messages where task_id = ? and event = 'epoch.rolled_over'",
                (&task.id,),
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .unwrap();
    assert_eq!(sort_order, Some(3), "expected monotonic sort_order > 2");

    let rpc = rpc_call(daemon.port, &daemon.token, "task.get", json!({ "id": task.id })).await;
    assert_eq!(rpc["ok"], true);
    let divider = rpc["result"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["event"] == "epoch.rolled_over")
        .expect("epoch.rolled_over divider in task.get");
    assert_eq!(divider["detail"].as_str(), Some(brief));

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_thread_and_snapshot_preserve_objective_snapshot_and_valid_markdown() {
    let tmp = TempDir::new("budget");
    let proj_dir = tmp.0.join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    std::fs::write(proj_dir.join("AGENTS.md"), "# Rules\n").unwrap();

    let daemon = start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        cost_models_dirs: vec![repo_costmodels_dir()],
        ..Default::default()
    })
    .await
    .expect("start daemon");
    let state = &daemon.rpc_state;
    let now = 1_798_600_000_000i64;

    let proj = state
        .db
        .insert_project(&NewProject {
            id: "proj-long".into(),
            name: "LongProj".into(),
            root: proj_dir.to_string_lossy().into_owned(),
            vcs: "none".into(),
            created_at: now - 20_000,
        })
        .unwrap();
    let parent = create_task(
        &state.db,
        TaskCreateInput {
            title: "Orchestrate large migration".into(),
            project_id: Some(proj.id.clone()),
            kind: "conversation".into(),
            ..Default::default()
        },
        now - 20_000,
    )
    .unwrap();
    let child = create_task(
        &state.db,
        TaskCreateInput {
            title: "Migrate contract tests".into(),
            project_id: Some(proj.id.clone()),
            parent_task_id: Some(parent.id.clone()),
            ..Default::default()
        },
        now - 19_000,
    )
    .unwrap();

    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into task_commits (task_id, sha, subject, recorded_at, source)
                 values (?, 'deadbeef1234', 'fix: wire epoch budget guard', ?, 'landing')",
                (&parent.id, now - 5_000),
            )?;
            tx.execute(
                "insert into delegation_brief_alarms (task_id, enabled, interval_minutes, early_on_settle, next_brief_at, created_at, updated_at)
                 values (?, 1, 10, 1, ?, ?, ?)",
                (&parent.id, now + 600_000, now - 5_000, now - 5_000),
            )?;
            tx.execute(
                "insert into questions (id, session_id, task_id, origin, kind, question, asked_at)
                 values ('q1', 'sess-q1', ?, 'agent', 'ask_human', 'Should we keep legacy API?', ?)",
                (&parent.id, now - 4_000),
            )?;

            // Opening delivered prompt (sort_order = 0).
            tx.execute(
                "insert into task_messages (task_id, role, text, run_id, ts, delivered_at, event, detail, queued, sort_order)
                 values (?, 'human', 'Execute the full zero-token coverage recovery plan.', null, ?, ?, null, null, 0, 0)",
                (&parent.id, now - 20_000, now - 20_000),
            )?;

            // 9 delivered alternating messages including huge multi-line replies, code fences,
            // embedded headings, and an identifier near the 1200-char cutoff.
            for i in 1..=9 {
                let role = if i % 2 == 1 { "agent" } else { "human" };
                let text = if role == "agent" {
                    let filler = "verification step ok; ".repeat(60);
                    format!(
                        "## Embedded Heading {i}\n{filler}`very_long_identifier_name_{i}_tauri_smoke`\n```rust\nlet step_{i} = true;\nlet still_inside_fence = \"{}\";\n```",
                        "x".repeat(200)
                    )
                } else {
                    format!("Follow-up {i} acknowledged.")
                };
                tx.execute(
                    "insert into task_messages (task_id, role, text, run_id, ts, delivered_at, event, detail, queued, sort_order)
                     values (?, ?, ?, null, ?, ?, null, null, 0, ?)",
                    (&parent.id, role, &text, now - 20_000 + i * 1_000, now - 20_000 + i * 1_000, i),
                )?;
            }

            // Undelivered latest human message triggering rollover.
            tx.execute(
                "insert into task_messages (task_id, role, text, run_id, ts, delivered_at, event, detail, queued, sort_order)
                 values (?, 'human', 'Land the work', null, ?, null, null, null, 0, 10)",
                (&parent.id, now - 100),
            )?;
            Ok(())
        })
        .unwrap();

    let brief = build_daemon_epoch_brief(
        state,
        &parent,
        Some(&proj),
        &proj_dir,
        "Run full contract checks before landing.",
        1,
        "vendor_compact",
        Some(294_000),
    );

    // Objective and entire Live Orchestration Snapshot survive intact.
    assert!(
        brief.contains("## Task Objective\nExecute the full zero-token coverage recovery plan."),
        "objective missing:\n{brief}"
    );
    assert!(
        brief.contains("## Live Orchestration Snapshot (daemon-verified)"),
        "snapshot header missing:\n{brief}"
    );
    assert!(
        brief.contains(&format!("t{}", child.seq)),
        "child task missing from snapshot:\n{brief}"
    );
    assert!(
        brief.contains("deadbeef"),
        "commit missing from snapshot:\n{brief}"
    );
    assert!(
        brief.contains("every 10 min"),
        "brief alarm missing from snapshot:\n{brief}"
    );
    assert!(
        brief.contains("Should we keep legacy API?"),
        "open question missing from snapshot:\n{brief}"
    );

    // Embedded headings are demoted; undelivered trigger excluded; omission marker present.
    assert!(
        !brief.contains("\n## Embedded Heading"),
        "embedded heading collided with section headings:\n{brief}"
    );
    assert!(
        !brief.contains("Land the work"),
        "undelivered trigger leaked into brief:\n{brief}"
    );
    assert!(
        brief.contains("earlier thread message(s) omitted"),
        "expected omission marker for trimmed/older messages:\n{brief}"
    );

    // Every fenced code block is balanced, and no unclosed single inline backtick hangs at line end.
    assert_eq!(
        brief.matches("```").count() % 2,
        0,
        "unbalanced code fence in brief:\n{brief}"
    );
    for line in brief.lines() {
        if !line.contains("```") {
            assert_eq!(
                line.chars().filter(|&c| c == '`').count() % 2,
                0,
                "unbalanced inline backtick on line: {line}"
            );
        }
    }

    // Oversized manual human brief must preserve Rollout Instructions & Live Orchestration Snapshot.
    let _ep1 = ensure_active_epoch(state, &parent.id, now).unwrap();
    let tracker = RuntimeTracker::new();
    let huge_brief = format!(
        "Start of human brief.\n{}\nEnd of human brief.",
        "Detailed context paragraph. ".repeat(600)
    );
    let res = manual_rollout_epoch(
        state,
        &tracker,
        &parent,
        Some(&huge_brief),
        Some("Keep tests green."),
        Some(EpochBriefMode::Daemon),
        now + 1_000,
    )
    .expect("manual rollout with oversized brief");
    let combined = res["result"]["epoch"]["handoffBrief"]
        .as_str()
        .or_else(|| res["epoch"]["handoffBrief"].as_str())
        .expect("handoffBrief in manual rollout result");
    assert!(
        combined.contains("## Rollout Instructions\nKeep tests green."),
        "rollout instructions cut off:\n{combined}"
    );
    assert!(
        combined.contains("## Live Orchestration Snapshot (daemon-verified)"),
        "snapshot cut off from oversized human brief:\n{combined}"
    );
    assert!(
        combined.contains("Should we keep legacy API?"),
        "open question cut off from oversized human brief:\n{combined}"
    );
    assert!(
        combined.contains("brief trimmed to fit budget"),
        "expected trim notice:\n{combined}"
    );

    daemon.shutdown().await;
}
