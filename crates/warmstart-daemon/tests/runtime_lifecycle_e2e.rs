//! Phase 2 Suite C — Live Session, Turn, Delegation, Quality Review & Task Hydration Matrix.

mod common;

use common::{git_cmd, now_ms, rpc_ok, seed_project, seed_worker, start_test_daemon, MockCli, MockCliScenario, TempDir, TestGitRepo};
use serde_json::json;
use uuid::Uuid;
use warmstart_daemon::runtime::review_runner::drain_pending_reviews_once;
use warmstart_daemon::runtime::turn_handler::{handle_runner_event, TurnTracker};
use warmstart_protocol::TaskStatus;
use warmstart_runner::RunnerEvent;
use warmstart_workflow::lifecycle::{create_task, set_status, StatusExtra, TaskCreateInput};

#[tokio::test]
async fn runtime_e2e_clean_exit_without_task_complete_never_completes() {
    let tmp = TempDir::new("rt-no-complete");
    let repo = TestGitRepo::init(tmp.path(), "repo");
    let daemon = start_test_daemon(&tmp, "rt-no-complete").await;
    let proj = seed_project(&daemon, "nc-proj", &repo.work);
    let w = seed_worker(&daemon, &tmp, "Claude", "claude-code", "claude-sonnet-5", false);
    let now = now_ms();

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Clean exit without completion signal".to_string(),
            project_id: Some(proj.id.clone()),
            kind: "work".to_string(),
            finish_policy: "report-only".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let sess_id = "sess-nc-1";
    let run_id = format!("r-{}", Uuid::new_v4().simple());
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into sessions (id, worker_id, adapter_id, transport, project_id, cwd, state, started_at, purpose)
                 values (?, ?, 'claude-code', 'stream', ?, ?, 'live', ?, 'work')",
                (sess_id, &w.id, &proj.id, repo.work.to_string_lossy().as_ref(), now),
            )?;
            tx.execute(
                "insert into runs (id, task_id, project_id, session_id, worker_id, adapter_id, started_at, kind)
                 values (?, ?, ?, ?, ?, 'claude-code', ?, 'work')",
                (&run_id, &task.id, &proj.id, sess_id, &w.id, now),
            )?;
            Ok(())
        })
        .unwrap();
    let _ = set_status(&daemon.db, &task.id, TaskStatus::Running, StatusExtra::default(), now);

    let mut turns = TurnTracker::default();
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sess_id.to_string(),
            event: json!({ "kind": "assistant_text", "text": "I looked around a bit and stopped." }),
        },
        now + 10,
    );
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: sess_id.to_string(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 20,
    );

    let fresh = daemon.db.get_task(&task.id).unwrap().unwrap();
    assert_ne!(
        fresh.status, "completed",
        "clean exit 0 without task_complete must NEVER mark task completed"
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn runtime_e2e_quality_review_executes_and_hydrates_task_get() {
    let tmp = TempDir::new("rt-review");
    let repo = TestGitRepo::init(tmp.path(), "repo");
    let base_sha = git_cmd(&repo.work, &["rev-parse", "HEAD"]);
    std::fs::write(repo.work.join("feature.ts"), "export const answer = 42\n").unwrap();
    git_cmd(&repo.work, &["add", "feature.ts"]);
    git_cmd(&repo.work, &["commit", "-m", "add feature"]);
    let head_sha = git_cmd(&repo.work, &["rev-parse", "HEAD"]);

    let review_json = json!({
        "scores": {
            "requirement_fidelity": { "score": 9, "rationale": "Meets specification." },
            "correctness": { "score": 9, "rationale": "Verified cleanly." },
            "tests": { "score": 8, "rationale": "Covered." },
            "codebase_fit": { "score": 9, "rationale": "Idiomatic." },
            "scope_discipline": { "score": 10, "rationale": "Minimal diff." },
            "maintainability": { "score": 9, "rationale": "Clear." },
            "self_sufficiency": { "score": 8, "rationale": "Standalone." }
        },
        "summary": "Clean peer review completed via mock CLI.",
        "notable": ["small focused diff"]
    });
    let mock = MockCli::create(
        tmp.path(),
        "reviewer",
        &[MockCliScenario {
            stdout_lines: vec![review_json.to_string()],
            ..Default::default()
        }],
    );

    let daemon = start_test_daemon(&tmp, "rt-review").await;
    {
        let mut g = daemon.rpc_state.dispatch_override.lock().unwrap();
        *g = Some(mock.dispatch_options());
    }
    let proj = seed_project(&daemon, "rev-proj", &repo.work);
    let claude = seed_worker(&daemon, &tmp, "AuthorClaude", "claude-code", "claude-sonnet-5", true);
    let codex = seed_worker(&daemon, &tmp, "ReviewerCodex", "openai-compatible", "gpt-5.6-terra", true);
    let now = now_ms();

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Reviewed task".to_string(),
            project_id: Some(proj.id.clone()),
            kind: "work".to_string(),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let work_run = format!("r-work-{}", Uuid::new_v4().simple());
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update tasks set status = 'completed', landed_base_sha = ?, landed_head_sha = ? where id = ?",
                (&base_sha, &head_sha, &task.id),
            )?;
            tx.execute(
                "insert into runs (id, task_id, project_id, worker_id, adapter_id, model, started_at, ended_at, outcome, kind)
                 values (?, ?, ?, ?, 'claude-code', 'claude-sonnet-5', ?, ?, 'completed', 'work')",
                (&work_run, &task.id, &proj.id, &claude.id, now - 5_000, now - 1_000),
            )?;
            Ok(())
        })
        .unwrap();

    // Cross-adapter invariant: same-adapter review MUST be refused.
    let self_rev = rpc_ok(
        &daemon,
        "review.request",
        Some(json!({ "taskId": task.id, "workerId": claude.id })),
    )
    .await;
    assert_eq!(self_rev["ok"], false, "same-adapter self-review must be refused");

    // Cross-adapter request succeeds and enters 'pending'.
    let req = rpc_ok(
        &daemon,
        "review.request",
        Some(json!({ "taskId": task.id, "workerId": codex.id })),
    )
    .await;
    assert_eq!(req["ok"], true, "got: {req}");
    let rev_id = req["review"]["id"].as_str().unwrap().to_string();

    // Execute pending review through the real review_runner!
    let count = drain_pending_reviews_once(&daemon.rpc_state, now + 100);
    assert_eq!(count, 1, "expected 1 pending review to be processed");

    let task_get = rpc_ok(&daemon, "task.get", Some(json!({ "id": task.id }))).await;
    let reviews = task_get["reviews"].as_array().expect("reviews array");
    assert_eq!(reviews.len(), 1, "task.get must hydrate persisted reviews: {task_get}");
    assert_eq!(reviews[0]["id"], rev_id);
    assert_eq!(reviews[0]["status"], "complete", "review failed: {}", reviews[0]);
    assert!(reviews[0]["composite"].as_f64().is_some_and(|s| s > 8.0));
    assert_eq!(reviews[0]["summary"], "Clean peer review completed via mock CLI.");

    // Create a manual review and confirm task.get hydrates manualReviews too.
    let manual = rpc_ok(
        &daemon,
        "review.manual.create",
        Some(json!({ "taskId": task.id, "score": 9, "explanation": "Great minimal fix." })),
    )
    .await;
    assert_eq!(manual["ok"], true, "got: {manual}");
    let task_get_after = rpc_ok(&daemon, "task.get", Some(json!({ "id": task.id }))).await;
    assert_eq!(task_get_after["manualReviews"].as_array().unwrap().len(), 1);

    daemon.shutdown().await;
}
