//! Wave 8 integration tests for `runtime::turn_handler`.
//!
//! Covers all 6 invariants deterministically with no vendor CLI spawns:
//! 1. Clean exit (`exit_code: Some(0)`) without `task_complete` parks a work task as
//!    `awaiting_human` (never `completed`), and parks a conversation task as `paused_user`.
//! 2. `task_complete` (`complete_by_signal`) + `SessionExit` returns `TurnOutcome::NeedsAutoLand`
//!    and releases open session resource claims.
//! 3. `SessionStream` usage + assistant reply + `result` persists tokens, `ended_at`, closing reply
//!    in `task_messages`, prices known models via `CostModelCatalog`, and leaves unknown models
//!    explicitly unpriced (`list_usd = None`).
//! 4. Queued human follow-up (`queued = 1, delivered_at = null`) requeues the task to `ready`.
//! 5. Open question belonging to the task gets parked (`parked_at`) and keeps task `awaiting_human`.
//! 6. Trunk lease held on `RuntimeTracker` for the task is released on `SessionExit`.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::runtime::turn_handler::{handle_runner_event, TurnOutcome, TurnTracker};
use warmstart_daemon::runtime::RuntimeTracker;
use warmstart_daemon::{start_daemon, DaemonConfig, RunningDaemon};
use warmstart_db::{NewProject, NewWorker};
use warmstart_protocol::TaskStatus;
use warmstart_runner::RunnerEvent;
use warmstart_workflow::lifecycle::{complete_by_signal, create_task, TaskCreateInput};
use warmstart_workflow::questions::{create_question, open_questions, NewQuestionInput};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-w8-turn-{tag}-{}-{}",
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

async fn start_test_daemon(tmp: &TempDir) -> RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.clone()),
        port: 0,
        token: None,
        version: "0.3.18-w8".to_string(),
        cost_models_dirs: vec![repo_costmodels_dir()],
        agent_auth: None,
    })
    .await
    .expect("start daemon")
}

struct SeededRun {
    project_id: String,
    task_id: String,
    session_id: String,
    run_id: String,
}

fn seed_running_task(
    daemon: &RunningDaemon,
    kind: &str,
    adapter_id: &str,
    model: Option<&str>,
    now: i64,
) -> SeededRun {
    let project_id = format!("proj-{}", Uuid::new_v4().simple());
    let worker_id = format!("worker-{}", Uuid::new_v4().simple());
    let session_id = format!("sess-{}", Uuid::new_v4().simple());
    let run_id = format!("run-{}", Uuid::new_v4().simple());
    let root = format!("C:/tmp/{project_id}");

    daemon
        .db
        .insert_project(&NewProject {
            id: project_id.clone(),
            name: "TurnTest".to_string(),
            root: root.clone(),
            vcs: "git".to_string(),
            created_at: now,
        })
        .expect("insert project");

    daemon
        .db
        .insert_worker(&NewWorker {
            id: worker_id.clone(),
            adapter_id: adapter_id.to_string(),
            label: "TestWorker".to_string(),
            isolation_root: format!("C:/tmp/iso-{worker_id}"),
            created_at: now,
        })
        .expect("insert worker");

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Wave 8 turn-end task".to_string(),
            project_id: Some(project_id.clone()),
            kind: kind.to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        now,
    )
    .expect("create task");

    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into sessions (id, worker_id, adapter_id, transport, project_id, cwd, model, state, started_at)
                 values (?, ?, ?, 'stream', ?, ?, ?, 'live', ?)",
                (&session_id, &worker_id, adapter_id, &project_id, &root, model, now),
            )?;
            tx.execute(
                "insert into runs (id, task_id, project_id, session_id, worker_id, started_at, adapter_id, model)
                 values (?, ?, ?, ?, ?, ?, ?, ?)",
                (&run_id, &task.id, &project_id, &session_id, &worker_id, now, adapter_id, model),
            )?;
            Ok(())
        })
        .expect("insert session and run");

    SeededRun {
        project_id,
        task_id: task.id,
        session_id,
        run_id,
    }
}

#[tokio::test]
async fn clean_exit_without_task_complete_never_completes_work_task() {
    let tmp = TempDir::new("clean-exit");
    let daemon = start_test_daemon(&tmp).await;
    let tracker = RuntimeTracker::new();
    let mut turns = TurnTracker::new();
    let mut rx = daemon.rpc_state.events_tx.subscribe();
    let now = 1_700_000_000_000i64;

    // 1. Work task parks as awaiting_human (never completed).
    let work = seed_running_task(&daemon, "work", "claude-code", None, now);
    let outcome = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: work.session_id.clone(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 5_000,
    );
    assert_eq!(
        outcome,
        TurnOutcome::Parked {
            task_id: work.task_id.clone(),
            status: "awaiting_human".to_string(),
        }
    );
    let work_task = daemon.db.get_task(&work.task_id).unwrap().unwrap();
    assert_eq!(work_task.status, "awaiting_human");
    assert_ne!(work_task.status, "completed");

    let broadcast_raw = rx.try_recv().expect("task.changed broadcast");
    let broadcast: Value = serde_json::from_str(&broadcast_raw).unwrap();
    assert_eq!(broadcast["type"], "task.changed");
    assert_eq!(broadcast["task"]["id"], work.task_id);
    assert_eq!(broadcast["task"]["status"], "awaiting_human");

    let sys_note: Option<String> = daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select text from task_messages where task_id = ? and role = 'system' order by id desc limit 1",
            )?;
            let mut rows = stmt.query((&work.task_id,))?;
            Ok(rows.next()?.map(|r| r.get(0)).transpose()?)
        })
        .unwrap();
    assert!(sys_note.unwrap_or_default().contains("task_complete"));

    // 2. Conversation task parks as paused_user.
    let conv = seed_running_task(&daemon, "conversation", "claude-code", None, now);
    let conv_outcome = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: conv.session_id,
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 6_000,
    );
    assert_eq!(
        conv_outcome,
        TurnOutcome::Parked {
            task_id: conv.task_id,
            status: "paused_user".to_string(),
        }
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn task_complete_plus_exit_returns_needs_auto_land_and_releases_claim() {
    let tmp = TempDir::new("autoland");
    let daemon = start_test_daemon(&tmp).await;
    let tracker = RuntimeTracker::new();
    let mut turns = TurnTracker::new();
    let now = 1_700_000_010_000i64;

    let seeded = seed_running_task(&daemon, "work", "claude-code", None, now);
    let resource_id = format!("workspace:{}", seeded.project_id);
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into resources (id, project_id, kind, label, capacity, members_json, meta_json)
                 values (?, ?, 'workspace', 'ws', 1, '[\"ws1\"]', '{}')",
                (&resource_id, &seeded.project_id),
            )?;
            tx.execute(
                "insert into resource_claims (id, resource_id, member, holder, amount, acquired_at)
                 values ('claim-1', ?, 'ws1', ?, 1, ?)",
                (&resource_id, &seeded.session_id, now),
            )?;
            Ok(())
        })
        .unwrap();

    // Agent calls task_complete before process exit.
    complete_by_signal(&daemon.db, &seeded.task_id, Some(&seeded.run_id), "All done", now + 1_000)
        .expect("complete_by_signal");

    let outcome = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: seeded.session_id,
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 2_000,
    );
    assert_eq!(
        outcome,
        TurnOutcome::NeedsAutoLand {
            task_id: seeded.task_id.clone()
        }
    );

    let released_at: Option<i64> = daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select released_at from resource_claims where id = 'claim-1'")?;
            let mut rows = stmt.query(())?;
            Ok(rows.next()?.map(|r| r.get(0)).transpose()?.flatten())
        })
        .unwrap();
    assert_eq!(released_at, Some(now + 2_000));

    daemon.shutdown().await;
}

#[tokio::test]
async fn stream_usage_and_reply_persist_with_catalog_pricing_and_honest_unpriced() {
    let tmp = TempDir::new("usage");
    let daemon = start_test_daemon(&tmp).await;
    let tracker = RuntimeTracker::new();
    let mut turns = TurnTracker::new();
    let now = 1_700_000_020_000i64;

    // Pick a real priced model from the loaded bundled catalog.
    let (known_model, known_adapter) = daemon
        .rpc_state
        .cost_models
        .all()
        .into_iter()
        .find_map(|cm| {
            cm.list_price_usd(
                "claude-sonnet-4-6",
                warmstart_cost::RunUsage {
                    input_tokens: 1_000,
                    output_tokens: 500,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
            )
            .is_priced()
            .then(|| ("claude-sonnet-4-6".to_string(), cm.provider().to_string()))
        })
        .unwrap_or_else(|| ("unknown-model".to_string(), "unknown".to_string()));

    // 1. Unknown model stays explicitly unpriced (`list_usd = None`).
    let unknown = seed_running_task(&daemon, "work", "custom-adapter", Some("no-such-model-xyz"), now);
    handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: unknown.session_id.clone(),
            event: json!({
                "kind": "usage",
                "input_tokens": 1200,
                "output_tokens": 300,
                "cache_read_tokens": 400,
                "cache_write_tokens": 50
            }),
        },
        now + 500,
    );
    handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: unknown.session_id.clone(),
            event: json!({
                "type": "assistant",
                "text": "Finished inspecting the module."
            }),
        },
        now + 800,
    );
    handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: unknown.session_id.clone(),
            event: json!({
                "type": "result",
                "is_error": false
            }),
        },
        now + 900,
    );
    handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: unknown.session_id,
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 1_000,
    );

    let (inp, out, cr, cw, ended_at, list_usd): (i64, i64, i64, i64, Option<i64>, Option<f64>) = daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, ended_at, list_usd
                   from runs where id = ?",
            )?;
            let mut rows = stmt.query((&unknown.run_id,))?;
            let r = rows.next()?.expect("run row");
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })
        .unwrap();
    assert_eq!((inp, out, cr, cw), (1200, 300, 400, 50));
    assert_eq!(ended_at, Some(now + 1_000));
    assert!(list_usd.is_none(), "unknown model must stay unpriced");

    let reply: Option<String> = daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select text from task_messages where task_id = ? and role = 'agent' limit 1",
            )?;
            let mut rows = stmt.query((&unknown.task_id,))?;
            Ok(rows.next()?.map(|r| r.get(0)).transpose()?)
        })
        .unwrap();
    assert_eq!(reply.as_deref(), Some("Finished inspecting the module."));

    // 2. When a priced model is present in the bundled catalog, verify list_usd is populated via catalog.
    if known_model != "unknown-model" {
        let priced = seed_running_task(&daemon, "work", &known_adapter, Some(&known_model), now);
        handle_runner_event(
            &daemon.rpc_state,
            &tracker,
            &mut turns,
            &RunnerEvent::SessionStream {
                session_id: priced.session_id.clone(),
                event: json!({
                    "kind": "result",
                    "usage": { "input_tokens": 10000, "output_tokens": 2000 }
                }),
            },
            now + 1_200,
        );
        let priced_usd: Option<f64> = daemon
            .db
            .read(|conn| {
                let mut stmt = conn.prepare("select list_usd from runs where id = ?")?;
                let mut rows = stmt.query((&priced.run_id,))?;
                Ok(rows.next()?.map(|r| r.get(0)).transpose()?.flatten())
            })
            .unwrap();
        assert!(priced_usd.is_some_and(|v| v > 0.0));
    }

    daemon.shutdown().await;
}

#[tokio::test]
async fn queued_human_followup_requeues_task_to_ready_on_turn_end() {
    let tmp = TempDir::new("requeue");
    let daemon = start_test_daemon(&tmp).await;
    let tracker = RuntimeTracker::new();
    let mut turns = TurnTracker::new();
    let mut rx = daemon.rpc_state.events_tx.subscribe();
    let now = 1_700_000_030_000i64;

    let seeded = seed_running_task(&daemon, "work", "claude-code", None, now);
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into task_messages (task_id, role, text, ts, queued, delivered_at)
                 values (?, 'human', 'Please also update docs', ?, 1, null)",
                (&seeded.task_id, now + 500),
            )?;
            Ok(())
        })
        .unwrap();

    let outcome = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: seeded.session_id,
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 1_000,
    );
    assert_eq!(
        outcome,
        TurnOutcome::Requeued {
            task_id: seeded.task_id.clone()
        }
    );
    assert_eq!(
        daemon.db.get_task(&seeded.task_id).unwrap().unwrap().status,
        "ready"
    );

    let broadcast: Value = serde_json::from_str(&rx.try_recv().expect("broadcast")).unwrap();
    assert_eq!(broadcast["type"], "task.changed");
    assert_eq!(broadcast["task"]["status"], "ready");

    daemon.shutdown().await;
}

#[tokio::test]
async fn open_question_is_parked_and_keeps_task_awaiting_human() {
    let tmp = TempDir::new("question");
    let daemon = start_test_daemon(&tmp).await;
    let tracker = RuntimeTracker::new();
    let mut turns = TurnTracker::new();
    let now = 1_700_000_040_000i64;

    let seeded = seed_running_task(&daemon, "work", "claude-code", None, now);
    let q = create_question(
        &daemon.db,
        NewQuestionInput {
            id: None,
            session_id: seeded.session_id.clone(),
            run_id: Some(seeded.run_id.clone()),
            task_id: Some(seeded.task_id.clone()),
            project_id: Some(seeded.project_id.clone()),
            origin: "mcp".to_string(),
            kind: "choice".to_string(),
            question: "Which target branch?".to_string(),
            header: None,
            options_json: None,
            wait_ms: None,
            action_json: None,
        },
        now + 100,
    )
    .expect("create question");

    let outcome = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: seeded.session_id,
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 2_000,
    );
    assert_eq!(
        outcome,
        TurnOutcome::Parked {
            task_id: seeded.task_id.clone(),
            status: "awaiting_human".to_string(),
        }
    );

    let qs = open_questions(&daemon.db, Some(&seeded.task_id)).unwrap();
    assert_eq!(qs.len(), 1);
    assert_eq!(qs[0].id, q.id);
    assert_eq!(qs[0].parked_at, Some(now + 2_000));

    daemon.shutdown().await;
}

#[tokio::test]
async fn trunk_lease_on_runtime_tracker_is_released_on_session_exit() {
    let tmp = TempDir::new("trunk");
    let daemon = start_test_daemon(&tmp).await;
    let tracker = RuntimeTracker::new();
    let mut turns = TurnTracker::new();
    let now = 1_700_000_050_000i64;

    let seeded = seed_running_task(&daemon, "work", "claude-code", None, now);
    tracker
        .try_acquire_trunk(&seeded.project_id, &seeded.task_id)
        .expect("acquire trunk");
    assert_eq!(
        tracker.trunk_holder(&seeded.project_id).as_deref(),
        Some(seeded.task_id.as_str())
    );

    let _ = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: seeded.session_id,
            exit_code: Some(0),
            deliberate_close: false,
        },
        now + 1_000,
    );

    assert_eq!(tracker.trunk_holder(&seeded.project_id), None);
    assert!(tracker.try_acquire_trunk(&seeded.project_id, "other-task").is_ok());

    daemon.shutdown().await;
}
