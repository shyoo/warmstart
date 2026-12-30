//! Exercise watchdog transitions with real session handles and injected process-tree samples.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, watch};
use warmstart_adapters::{AdapterRegistry, StreamDecoder, StreamEvent};
use warmstart_cost::{CostModelCatalog, RunQuotaSnapshot, RunQuotaWindow};
use warmstart_daemon::runtime::turn_handler::{handle_runner_event, TurnTracker};
use warmstart_daemon::runtime::watchdogs::{
    record_polled_quota, run_watchdogs_with_sampler, WatchdogState, STALL_SILENCE_AFTER_MS,
};
use warmstart_daemon::runtime::RuntimeTracker;
use warmstart_daemon::{DaemonServer, RpcState, TimingMetrics};
use warmstart_db::{Db, NewRun, NewWorker};
use warmstart_os::stall::{ProcessSample, TreeSample, MIN_SAMPLE_GAP_MS, STALL_CONFIRM_AFTER_MS};
use warmstart_protocol::TaskStatus;
use warmstart_runner::{
    OutputFraming, RunnerEvent, SessionRegistry, SessionState, StreamSpawnSpec,
};
use warmstart_workflow::lifecycle::{create_task, TaskCreateInput};

const TIMEOUT: Duration = Duration::from_secs(5);

struct TestState {
    state: RpcState,
    _dir: TempDir,
}

struct TempDir(PathBuf);

impl TestState {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("warmstart-w8-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let db = Arc::new(Db::open(dir.join("warmstart.db")).unwrap());
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_tx, _) = watch::channel(false);
        let state = RpcState::new(
            db,
            Arc::new(CostModelCatalog::new()),
            Arc::new(AdapterRegistry::builtin()),
            Arc::new(SessionRegistry::default()),
            Arc::new(TimingMetrics::new(16, 16)),
            events_tx,
            "watchdog-test".into(),
            0,
            shutdown_tx,
            dir.clone(),
        );
        Self {
            state,
            _dir: TempDir(dir),
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Close SQLite before removing its files on Windows.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn seed_task(state: &RpcState, id: &str, status: TaskStatus, not_before: Option<i64>) {
    create_task(
        &state.db,
        TaskCreateInput {
            id: Some(id.into()),
            title: id.into(),
            status: Some(status),
            not_before,
            ..TaskCreateInput::default()
        },
        0,
    )
    .unwrap();
}

fn seed_worker(state: &RpcState) {
    state
        .db
        .insert_worker(&NewWorker {
            id: "worker".into(),
            adapter_id: "claude-code".into(),
            label: "Local fixture".into(),
            isolation_root: state.data_dir.to_str().unwrap().into(),
            created_at: 0,
        })
        .unwrap();
}

fn status(state: &RpcState, id: &str) -> String {
    state.db.get_task(id).unwrap().unwrap().status
}

fn system_notes(state: &RpcState, task: &str) -> Vec<String> {
    state
        .db
        .read(|conn| {
            let mut query = conn.prepare(
                "select text from task_messages where task_id = ? and role = 'system' order by id",
            )?;
            let rows = query.query_map([task], |row| row.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap()
}

struct QuietDecoder;

impl StreamDecoder for QuietDecoder {
    fn decode(&mut self, _: &Map<String, Value>) -> Vec<StreamEvent> {
        Vec::new()
    }
}

fn spawn_session(state: &RpcState, task_id: &str) -> String {
    // Keep a shell blocked on its own input. The registry owns the child handle.
    let (command, args) = if cfg!(windows) {
        ("cmd.exe", vec!["/d", "/c", "set /p _="])
    } else {
        ("sh", vec!["-c", "read -r line"])
    };
    state
        .sessions
        .spawn_stream(StreamSpawnSpec {
            session_id: None,
            worker_id: "worker".into(),
            adapter_id: "claude-code".into(),
            command: command.into(),
            args: args.into_iter().map(str::to_owned).collect(),
            cwd: state.data_dir.clone(),
            env_overrides: Default::default(),
            task_id: Some(task_id.into()),
            run_id: None,
            output_framing: OutputFraming::Message,
            decoder: Box::new(QuietDecoder),
            agent_url: None,
        })
        .unwrap()
}

fn idle_tree(at: i64, pid: u32) -> TreeSample {
    TreeSample::from_processes(
        at,
        pid,
        vec![ProcessSample {
            pid,
            ppid: 0,
            name: "fixture".into(),
            command: None,
            cpu_ms: 1000,
        }],
    )
}

#[tokio::test]
async fn confirmed_stall_closes_session_parks_task_and_releases_trunk() {
    let TestState { ref state, .. } = TestState::new();
    seed_task(state, "stalled", TaskStatus::Running, None);
    let mut session_events = state.sessions.subscribe();
    let mut events = state.events_tx.subscribe();
    let session = spawn_session(state, "stalled");
    let started_at = state.sessions.get(&session).unwrap().started_at;
    let pid = state.sessions.get(&session).unwrap().pid.unwrap();
    let tracker = RuntimeTracker::new();
    tracker.try_acquire_trunk("project", "stalled").unwrap();
    let mut wd = WatchdogState::default();
    let baseline = started_at + STALL_SILENCE_AFTER_MS;
    let suspect = baseline + MIN_SAMPLE_GAP_MS;
    let confirmation = suspect + STALL_CONFIRM_AFTER_MS;

    // Before the silence window expires, watchdog must not sample, warn, or close.
    for now in [started_at, started_at + MIN_SAMPLE_GAP_MS, baseline - 1] {
        let report = run_watchdogs_with_sampler(state, &tracker, &mut wd, now, |_| {
            panic!("must not sample before stall silence window expires")
        });
        assert!(report.suspected_stalls.is_empty());
        assert!(report.stalled_sessions.is_empty());
        assert!(system_notes(state, "stalled").is_empty());
        assert_eq!(status(state, "stalled"), "running");
    }

    // First sample at the silence boundary sets baseline only.
    let base_report = run_watchdogs_with_sampler(state, &tracker, &mut wd, baseline, |sampled_pid| {
        assert_eq!(sampled_pid, pid);
        Some(idle_tree(baseline, pid))
    });
    assert!(base_report.suspected_stalls.is_empty());
    assert!(base_report.stalled_sessions.is_empty());
    assert!(system_notes(state, "stalled").is_empty());

    // First flat post-gap sample posts a single warning and leaves the session running.
    let warn_report = run_watchdogs_with_sampler(state, &tracker, &mut wd, suspect, |sampled_pid| {
        assert_eq!(sampled_pid, pid);
        Some(idle_tree(suspect, pid))
    });
    assert_eq!(warn_report.suspected_stalls, std::slice::from_ref(&session));
    assert!(warn_report.stalled_sessions.is_empty());
    assert_eq!(status(state, "stalled"), "running");
    assert_eq!(
        state.sessions.get(&session).unwrap().state,
        SessionState::Live
    );
    let warn_notes = system_notes(state, "stalled");
    assert_eq!(warn_notes.len(), 1);
    assert!(warn_notes[0].contains("Possible stall:"));
    assert!(warn_notes[0].contains("Leaving it running"));
    let warn_event: Value = serde_json::from_str(&events.try_recv().unwrap()).unwrap();
    assert_eq!(warn_event["type"], "task.changed");
    assert_eq!(warn_event["task"]["status"], "running");

    // Subsequent samples before confirmation must not duplicate the warning or close early.
    for now in [suspect + 10_000, confirmation - MIN_SAMPLE_GAP_MS] {
        let report = run_watchdogs_with_sampler(state, &tracker, &mut wd, now, |sampled_pid| {
            assert_eq!(sampled_pid, pid);
            Some(idle_tree(now, pid))
        });
        assert!(report.suspected_stalls.is_empty());
        assert!(report.stalled_sessions.is_empty());
        assert_eq!(system_notes(state, "stalled").len(), 1);
        assert_eq!(status(state, "stalled"), "running");
    }

    let report = run_watchdogs_with_sampler(state, &tracker, &mut wd, confirmation, |pid| {
        Some(idle_tree(confirmation, pid))
    });
    assert_eq!(report.stalled_sessions, std::slice::from_ref(&session));
    assert_eq!(
        state.sessions.get(&session).unwrap().state,
        SessionState::Closing
    );
    assert_eq!(status(state, "stalled"), "awaiting_human");
    assert_eq!(tracker.trunk_holder("project"), None);
    let notes = system_notes(state, "stalled");
    assert_eq!(notes.len(), 2);
    assert!(notes[1].contains("closed the stalled session"));
    let changed: Value = serde_json::from_str(&events.try_recv().unwrap()).unwrap();
    assert_eq!(changed["type"], "task.changed");
    assert_eq!(changed["task"]["status"], "awaiting_human");
    let next = run_watchdogs_with_sampler(state, &tracker, &mut wd, confirmation + 1, |_| {
        panic!("a closing session must be skipped")
    });
    assert!(next.stalled_sessions.is_empty());
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if let RunnerEvent::SessionExit {
                session_id,
                deliberate_close,
                ..
            } = session_events.recv().await.unwrap()
            {
                assert_eq!(session_id, session);
                assert!(deliberate_close);
                break;
            }
        }
    })
    .await
    .expect("owned child exited");
    assert!(state.sessions.get(&session).is_none());
}

#[tokio::test]
async fn landing_task_is_exempt_even_when_stall_would_be_confirmed() {
    let TestState { ref state, .. } = TestState::new();
    seed_task(state, "landing", TaskStatus::Running, None);
    let session = spawn_session(state, "landing");
    let baseline = state.sessions.get(&session).unwrap().started_at + STALL_SILENCE_AFTER_MS;
    let tracker = RuntimeTracker::new();
    let mut wd = WatchdogState::default();
    for now in [baseline, baseline + MIN_SAMPLE_GAP_MS] {
        run_watchdogs_with_sampler(state, &tracker, &mut wd, now, |pid| {
            Some(idle_tree(now, pid))
        });
    }
    tracker.mark_landing("landing");
    let now = baseline + MIN_SAMPLE_GAP_MS + STALL_CONFIRM_AFTER_MS;
    let report = run_watchdogs_with_sampler(state, &tracker, &mut wd, now, |_| {
        panic!("a landing session must be skipped")
    });
    assert_eq!(report.skipped_landing_tasks, ["landing"]);
    assert!(report.stalled_sessions.is_empty());
    assert_eq!(status(state, "landing"), "running");
    assert_eq!(
        state.sessions.get(&session).unwrap().state,
        SessionState::Live
    );
    tracker.clear_landing("landing");
    let report = run_watchdogs_with_sampler(state, &tracker, &mut wd, now + 1, |pid| {
        Some(idle_tree(now + 1, pid))
    });
    assert!(
        report.stalled_sessions.is_empty(),
        "start a fresh baseline after landing"
    );
    assert!(state.sessions.close_and_wait(&session, TIMEOUT).await);
}

#[test]
fn runless_grace_restarts_if_an_open_run_appears() {
    let TestState { ref state, .. } = TestState::new();
    seed_task(state, "runless", TaskStatus::Running, None);
    let tracker = RuntimeTracker::new();
    let mut wd = WatchdogState::with_runless_after_ms(100);
    let mut tick = |now| {
        run_watchdogs_with_sampler(state, &tracker, &mut wd, now, |_| panic!("no live session"))
    };
    assert!(tick(0).parked_runless_tasks.is_empty());
    let mut run = state
        .db
        .insert_run(&NewRun {
            id: "run".into(),
            worker_id: "worker".into(),
            started_at: 10,
            task_id: Some("runless".into()),
            project_id: None,
            session_id: None,
            adapter_id: None,
            model: None,
        })
        .unwrap();
    assert!(tick(100).parked_runless_tasks.is_empty());
    assert_eq!(status(state, "runless"), "running");
    run.ended_at = Some(110);
    state.db.update_run(&run).unwrap();
    assert!(tick(110).parked_runless_tasks.is_empty());
    assert!(tick(209).parked_runless_tasks.is_empty());
    assert_eq!(status(state, "runless"), "running");
    assert_eq!(tick(210).parked_runless_tasks, ["runless"]);
    assert_eq!(status(state, "runless"), "awaiting_human");
    assert!(tick(211).parked_runless_tasks.is_empty());
    assert_eq!(system_notes(state, "runless").len(), 1);
}

#[tokio::test]
async fn quota_resume_requires_an_explicit_due_timestamp() {
    let TestState { ref state, .. } = TestState::new();
    for (id, deadline) in [
        ("expired", Some(90)),
        ("due", Some(100)),
        ("unknown", None),
        ("future", Some(101)),
    ] {
        seed_task(state, id, TaskStatus::PausedQuota, deadline);
        let mut task = state.db.get_task(id).unwrap().unwrap();
        task.hold_reason = Some("Quota hold".into());
        task.hold_until = deadline;
        state.db.update_task(&task).unwrap();
    }
    let mut events = state.events_tx.subscribe();
    let report = run_watchdogs_with_sampler(
        state,
        &RuntimeTracker::new(),
        &mut WatchdogState::default(),
        100,
        |_| unreachable!(),
    );
    assert_eq!(report.resumed_quota_tasks, ["expired", "due"]);
    for id in ["expired", "due"] {
        let task = state.db.get_task(id).unwrap().unwrap();
        assert_eq!(task.status, "ready");
        assert_eq!(task.not_before, None);
        assert_eq!(task.hold_reason, None);
        assert_eq!(task.hold_until, None);
        assert!(system_notes(state, id)[0].contains("recorded quota reset time"));
        let event: Value = serde_json::from_str(&events.try_recv().unwrap()).unwrap();
        assert_eq!(event["type"], "task.changed");
        assert_eq!(event["task"]["id"], id);
        assert_eq!(event["task"]["status"], "ready");
    }
    for id in ["unknown", "future"] {
        assert_eq!(status(state, id), "paused_quota");
        assert!(system_notes(state, id).is_empty());
    }
    assert!(events.try_recv().is_err());
    tokio::time::timeout(TIMEOUT, state.scheduler_notify.notified())
        .await
        .expect("scheduler nudged");
}

#[tokio::test]
async fn polled_quota_persists_and_broadcasts_a_flat_snapshot() {
    let TestState { ref state, .. } = TestState::new();
    seed_worker(state);
    let server = DaemonServer::bind(
        "127.0.0.1:0".parse().unwrap(),
        "test-token",
        state.clone(),
        None,
        state.shutdown_tx.clone(),
    )
    .await
    .unwrap();
    let event = tokio::time::timeout(TIMEOUT, async {
        let mut socket = TcpStream::connect(server.addr).await.unwrap();
        let request = format!(
            "GET /events HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer test-token\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            server.addr,
        );
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut handshake = Vec::new();
        while !handshake.ends_with(b"\r\n\r\n") {
            handshake.push(socket.read_u8().await.unwrap());
        }
        assert!(handshake.starts_with(b"HTTP/1.1 101"));

        let snapshot = RunQuotaSnapshot {
            sampled_at: 1_000,
            stale: true,
            windows: vec![RunQuotaWindow {
                id: "5h".into(),
                label: "Five hours".into(),
                percent: 23.0,
                group: Some("default".into()),
            }],
        };
        let flat = record_polled_quota(state, "worker", &snapshot, "cli", 3_000).unwrap();
        let stored = state.db.latest_quota_snapshot("worker").unwrap().unwrap();
        assert_eq!(stored.sampled_at, 1_000);
        assert_eq!(stored.source, warmstart_protocol::QuotaSource::Cli);
        assert_eq!(stored.windows.len(), 1);
        assert_eq!(stored.windows[0].id, "5h");
        assert_eq!(stored.windows[0].percent, 23.0);
        assert_eq!(stored.windows[0].group.as_deref(), Some("default"));
        assert_eq!(flat["ageMs"], 2_000);
        assert_eq!(flat["stale"], true);
        assert_eq!(flat["basis"], "stale reading (cli, 2s old)");
        assert!(flat.get("snapshot").is_none());

        assert_eq!(socket.read_u8().await.unwrap(), 0x81);
        let len = match socket.read_u8().await.unwrap() {
            126 => usize::from(socket.read_u16().await.unwrap()),
            n @ 0..=125 => usize::from(n),
            n => panic!("unexpected frame length marker {n}"),
        };
        let mut body = vec![0; len];
        socket.read_exact(&mut body).await.unwrap();
        let event = serde_json::from_slice::<Value>(&body).unwrap();
        assert_eq!(event, json!({"type": "quota.changed", "workerId": "worker", "quota": flat}));
        event
    }).await.expect("receive quota event over /events");
    assert_eq!(event["quota"]["windows"][0]["percent"], 23.0);
    tokio::time::timeout(TIMEOUT, server.shutdown())
        .await
        .expect("server shut down");
}

#[tokio::test]
async fn sampling_jitter_and_run_closure_preserve_stall_confirmation_without_duplicate_exit() {
    let TestState { ref state, .. } = TestState::new();
    seed_worker(state);
    seed_task(state, "jitter", TaskStatus::Running, None);
    let session = spawn_session(state, "jitter");
    let pid = state.sessions.get(&session).unwrap().pid.unwrap();
    state
        .db
        .insert_run(&NewRun {
            id: "jitter-run".into(),
            worker_id: "worker".into(),
            started_at: 0,
            task_id: Some("jitter".into()),
            project_id: None,
            session_id: Some(session.clone()),
            adapter_id: Some("claude-code".into()),
            model: None,
        })
        .unwrap();
    let tracker = RuntimeTracker::new();
    let mut wd = WatchdogState::default();
    let t0 = state.sessions.get(&session).unwrap().started_at + STALL_SILENCE_AFTER_MS;

    // Baseline at t0 (sample completes at t0+5ms).
    let r0 = run_watchdogs_with_sampler(state, &tracker, &mut wd, t0, |p| {
        Some(idle_tree(t0 + 5, p))
    });
    assert!(r0.suspected_stalls.is_empty());
    assert!(r0.stalled_sessions.is_empty());

    // First post-gap tick after baseline's sample.at_ms=t0+5; reported sample completes at t_report+20.
    let t_report = t0 + MIN_SAMPLE_GAP_MS + 5;
    let reported_at = t_report + 20;
    let r1 = run_watchdogs_with_sampler(state, &tracker, &mut wd, t_report, |p| {
        Some(idle_tree(reported_at, p))
    });
    assert_eq!(r1.suspected_stalls, std::slice::from_ref(&session));
    assert!(r1.stalled_sessions.is_empty());
    assert_eq!(system_notes(state, "jitter").len(), 1);

    // Next eligible tick fires at reported_at + MIN_SAMPLE_GAP_MS, but simulate a sample timestamp
    // arriving 10ms early relative to `reported_at`: confirmation must NOT reset.
    let t_jitter = reported_at + MIN_SAMPLE_GAP_MS;
    let r2 = run_watchdogs_with_sampler(state, &tracker, &mut wd, t_jitter, |p| {
        Some(idle_tree(reported_at + MIN_SAMPLE_GAP_MS - 10, p))
    });
    assert!(r2.suspected_stalls.is_empty());
    assert!(r2.stalled_sessions.is_empty());
    assert_eq!(system_notes(state, "jitter").len(), 1);

    // At confirmation deadline relative to the reported sample, the stall is confirmed.
    let t_confirm = reported_at + STALL_CONFIRM_AFTER_MS;
    let r3 = run_watchdogs_with_sampler(state, &tracker, &mut wd, t_confirm, |p| {
        assert_eq!(p, pid);
        Some(idle_tree(t_confirm, p))
    });
    assert_eq!(r3.stalled_sessions, std::slice::from_ref(&session));

    let task = state.db.get_task("jitter").unwrap().unwrap();
    assert_eq!(task.status, "awaiting_human");
    assert!(
        task.hold_reason
            .as_deref()
            .is_some_and(|r| r.contains("closed the stalled session")),
        "expected stall note in hold_reason, got {:?}",
        task.hold_reason
    );

    let (ended_at, outcome, note): (Option<i64>, Option<String>, Option<String>) = state
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select ended_at, outcome, note from runs where id = 'jitter-run'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        })
        .unwrap();
    assert_eq!(ended_at, Some(t_confirm));
    assert_eq!(outcome.as_deref(), Some("blocked"));
    assert!(note
        .as_deref()
        .is_some_and(|n| n.contains("closed the stalled session")));

    let before_notes = system_notes(state, "jitter");
    assert_eq!(before_notes.len(), 2);
    assert!(before_notes[0].contains("Possible stall:"));
    assert!(before_notes[1].contains("closed the stalled session"));

    // Subsequent deliberate SessionExit must not duplicate the system note or overwrite hold_reason.
    let mut turns = TurnTracker::default();
    let _ = handle_runner_event(
        state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: session.clone(),
            exit_code: Some(1),
            deliberate_close: true,
        },
        t_confirm + 100,
    );
    let after_notes = system_notes(state, "jitter");
    assert_eq!(after_notes, before_notes);
    let after_task = state.db.get_task("jitter").unwrap().unwrap();
    assert_eq!(after_task.status, "awaiting_human");
    assert_eq!(after_task.hold_reason, task.hold_reason);

    assert!(state.sessions.close_and_wait(&session, TIMEOUT).await);
}

#[tokio::test]
async fn db_activity_floor_resets_suspected_stall_and_warning() {
    let TestState { ref state, .. } = TestState::new();
    seed_worker(state);
    seed_task(state, "ci-wait", TaskStatus::Running, None);
    let session = spawn_session(state, "ci-wait");
    let started_at = state.sessions.get(&session).unwrap().started_at;
    let pid = state.sessions.get(&session).unwrap().pid.unwrap();
    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into sessions (id, worker_id, adapter_id, transport, state, cwd, started_at, last_request_started_at)
                 values (?1, 'worker', 'claude-code', 'stream', 'live', '.', ?2, ?2)",
                (&session, started_at),
            )?;
            Ok(())
        })
        .unwrap();
    let tracker = RuntimeTracker::new();
    let mut wd = WatchdogState::default();

    // At 13m (where t1792 was previously killed silently), only warn and stay live.
    let baseline = started_at + STALL_SILENCE_AFTER_MS;
    let suspect = baseline + MIN_SAMPLE_GAP_MS;
    run_watchdogs_with_sampler(state, &tracker, &mut wd, baseline, |p| {
        Some(idle_tree(baseline, p))
    });
    let warned = run_watchdogs_with_sampler(state, &tracker, &mut wd, suspect, |p| {
        Some(idle_tree(suspect, p))
    });
    assert_eq!(warned.suspected_stalls, std::slice::from_ref(&session));
    assert!(warned.stalled_sessions.is_empty());
    assert_eq!(status(state, "ci-wait"), "running");

    // Advancing DB `last_request_started_at` resets the silence window and clears the warning.
    let refreshed_at = suspect + MIN_SAMPLE_GAP_MS;
    state
        .db
        .write(|tx| {
            tx.execute(
                "update sessions set last_request_started_at = ? where id = ?",
                (refreshed_at, &session),
            )?;
            Ok(())
        })
        .unwrap();
    let reset = run_watchdogs_with_sampler(state, &tracker, &mut wd, refreshed_at + 1_000, |_| {
        panic!("must not sample after DB activity refreshed the silence window")
    });
    assert!(reset.suspected_stalls.is_empty());
    assert!(reset.stalled_sessions.is_empty());

    // Passing the original confirm deadline must not close the session.
    let old_confirm = suspect + STALL_CONFIRM_AFTER_MS;
    let still_waiting = run_watchdogs_with_sampler(state, &tracker, &mut wd, old_confirm, |_| {
        panic!("must stay quiet until the refreshed silence window expires")
    });
    assert!(still_waiting.stalled_sessions.is_empty());
    assert_eq!(status(state, "ci-wait"), "running");

    // After a fresh 12m silence + 1m flat sample, a new warning is posted cleanly.
    let next_base = refreshed_at + STALL_SILENCE_AFTER_MS;
    let next_suspect = next_base + MIN_SAMPLE_GAP_MS;
    run_watchdogs_with_sampler(state, &tracker, &mut wd, next_base, |p| {
        assert_eq!(p, pid);
        Some(idle_tree(next_base, p))
    });
    let rewarned = run_watchdogs_with_sampler(state, &tracker, &mut wd, next_suspect, |p| {
        Some(idle_tree(next_suspect, p))
    });
    assert_eq!(rewarned.suspected_stalls, std::slice::from_ref(&session));
    assert!(rewarned.stalled_sessions.is_empty());
    assert_eq!(system_notes(state, "ci-wait").len(), 2);

    assert!(state.sessions.close_and_wait(&session, TIMEOUT).await);
}
