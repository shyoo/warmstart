//! Regression tests for t1686:
//! - `pricing_epoch` ignores unrelated writes (`settings`, `routing_decisions`, `task_messages`).
//! - Concurrent RPC misses on a new `pricing_epoch` deduplicate to a single pricing rebuild.
//! - Queued landings run off the scheduler loop / Tokio worker threads so RPCs stay responsive
//!   while a slow check command executes, and the task still lands cleanly.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::runtime::auto_land::spawn_queued_landings;
use warmstart_daemon::{start_daemon, DaemonConfig};
use warmstart_workflow::lifecycle::{create_task, TaskCreateInput};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-t1686-{tag}-{}-{}",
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

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_millis() as i64
}

async fn start_test_daemon(tmp: &TempDir) -> warmstart_daemon::RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.clone()),
        port: 0,
        token: None,
        cost_models_dirs: vec![repo_costmodels_dir()],
        agent_auth: None,
        ..DaemonConfig::default()
    })
    .await
    .expect("start daemon")
}

async fn rpc_ok(
    client: &reqwest::Client,
    port: u16,
    token: &str,
    method: &str,
    params: Option<Value>,
) -> Value {
    let mut body = json!({ "id": Uuid::new_v4().to_string(), "method": method });
    if let Some(p) = params {
        body["params"] = p;
    }
    let resp = client
        .post(format!("http://127.0.0.1:{port}/rpc"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("rpc send");
    assert_eq!(resp.status(), reqwest::StatusCode::OK, "rpc {method}");
    let val: Value = resp.json().await.expect("rpc json");
    assert_eq!(val["ok"], true, "expected ok for {method}, got: {val}");
    val["result"].clone()
}

fn git_cmd(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(repo)
        .args(args)
        .status()
        .expect("run git");
    assert!(status.success(), "git {:?} failed", args);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pricing_epoch_ignores_unrelated_writes_and_deduplicates_concurrent_rebuilds() {
    let tmp = TempDir::new("pricing-singleflight");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = now_ms() - 3_600_000;

    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into workers (id, adapter_id, label, isolation_root, identity_json, created_at)
                 values ('w-1', 'openai-compatible', 'Codex Test', ?, '{\"subscriptionType\":\"Plus\"}', ?)",
                (tmp.0.join("w-1").to_string_lossy().as_ref(), base),
            )?;
            Ok(())
        })
        .expect("insert worker");

    create_task(
        &daemon.db,
        TaskCreateInput {
            id: Some("task-1".to_string()),
            title: "Singleflight test".to_string(),
            ..Default::default()
        },
        base,
    )
    .expect("create task");

    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into runs (id, task_id, worker_id, adapter_id, cost_model_id, kind, started_at, ended_at, outcome)
                 values ('run-1', 'task-1', 'w-1', 'codex', 'openai.codex.2026-08', 'work', ?, ?, 'completed')",
                (base + 1_000, base + 60_000),
            )?;
            Ok(())
        })
        .expect("insert run");

    // Warm the cache once.
    let _ = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.list",
        Some(json!({})),
    )
    .await;
    let epoch_after_warm = daemon.db.pricing_epoch();
    let rebuilds_after_warm = daemon.rpc_state.pricing_cache.rebuild_count();
    assert!(rebuilds_after_warm >= 1);

    // 10 unrelated writes (settings + task_messages) must NOT bump pricing_epoch or rebuild.
    for i in 0..10 {
        daemon
            .db
            .write(|tx| {
                tx.execute(
                    "insert or replace into settings (key, value, updated_at) values (?, ?, ?)",
                    (format!("unrelated.{i}"), json!(i).to_string(), base + i),
                )?;
                tx.execute(
                    "insert into task_messages (task_id, role, text, ts) values ('task-1', 'system', ?, ?)",
                    (format!("note {i}"), base + i),
                )?;
                Ok(())
            })
            .expect("unrelated write");
    }
    assert_eq!(daemon.db.pricing_epoch(), epoch_after_warm);

    let _ = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.list",
        Some(json!({})),
    )
    .await;
    assert_eq!(daemon.rpc_state.pricing_cache.rebuild_count(), rebuilds_after_warm);

    // Inserting a new quota_samples row MUST bump pricing_epoch.
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into quota_samples (worker_id, window_id, label, percent, source, sampled_at)
                 values ('w-1', '7d', '7d', 10.0, 'cli', ?)",
                (base + 500,),
            )?;
            Ok(())
        })
        .expect("insert quota sample");
    assert_eq!(daemon.db.pricing_epoch(), epoch_after_warm + 1);

    // Fire 8 concurrent RPCs; singleflight must coalesce them into EXACTLY 1 rebuild.
    let mut handles = Vec::new();
    for i in 0..8 {
        let c = client.clone();
        let tok = daemon.token.clone();
        let port = daemon.port;
        handles.push(tokio::spawn(async move {
            let method = if i % 2 == 0 { "task.list" } else { "task.get" };
            let params = if i % 2 == 0 {
                json!({})
            } else {
                json!({ "id": "task-1" })
            };
            rpc_ok(&c, port, &tok, method, Some(params)).await
        }));
    }
    for h in handles {
        let _ = h.await.expect("join rpc");
    }
    assert_eq!(
        daemon.rpc_state.pricing_cache.rebuild_count(),
        rebuilds_after_warm + 1
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_landing_does_not_block_rpcs_or_scheduler() {
    let tmp = TempDir::new("async-landing");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).expect("create repo dir");

    git_cmd(&repo, &["init", "-b", "main"]);
    git_cmd(&repo, &["config", "user.email", "test@example.com"]);
    git_cmd(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "base\n").unwrap();
    git_cmd(&repo, &["add", "."]);
    git_cmd(&repo, &["commit", "-m", "initial"]);

    // Task branch with one real commit to land.
    let branch = "warmstart/t1-slow-check";
    git_cmd(&repo, &["checkout", "-b", branch]);
    std::fs::write(repo.join("feature.txt"), "hello\n").unwrap();
    git_cmd(&repo, &["add", "."]);
    git_cmd(&repo, &["commit", "-m", "feature commit"]);
    git_cmd(&repo, &["checkout", "main"]);

    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let now = now_ms();

    let slow_check = if cfg!(windows) {
        "powershell -NoProfile -Command \"Start-Sleep -Milliseconds 1200\""
    } else {
        "sleep 1.2"
    };

    let cfg_json = json!({
        "landing": { "finishPolicy": "commit-and-merge" },
        "checkCommands": [slow_check],
    });
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into projects (id, name, root, vcs, config_json, created_at)
                 values ('proj-slow', 'slow', ?, 'git', ?, ?)",
                (repo.to_string_lossy().as_ref(), cfg_json.to_string(), now),
            )?;
            Ok(())
        })
        .expect("insert project");

    create_task(
        &daemon.db,
        TaskCreateInput {
            id: Some("task-land".to_string()),
            project_id: Some("proj-slow".to_string()),
            title: "Slow check task".to_string(),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        now,
    )
    .expect("create task");

    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update tasks set status = 'landing_queued', branch = ?, updated_at = ? where id = 'task-land'",
                (branch, now),
            )?;
            Ok(())
        })
        .expect("mark landing_queued");

    let spawned = spawn_queued_landings(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &daemon.rpc_state.check_cache,
        15_000,
        now,
    );
    assert_eq!(spawned, 1);

    // While the 1.2s check runs, health and task.get must answer well under 250ms.
    let health_start = Instant::now();
    let h = client
        .get(format!("http://127.0.0.1:{}/health", daemon.port))
        .bearer_auth(&daemon.token)
        .send()
        .await
        .expect("health");
    assert_eq!(h.status(), reqwest::StatusCode::OK);
    let health_ms = health_start.elapsed();
    assert!(
        health_ms < Duration::from_millis(250),
        "health took {health_ms:?} while landing was running"
    );

    let get_start = Instant::now();
    let _ = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": "task-land" })),
    )
    .await;
    let get_ms = get_start.elapsed();
    assert!(
        get_ms < Duration::from_millis(250),
        "task.get took {get_ms:?} while landing was running"
    );

    // Wait for the background landing to finish and confirm it landed.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut final_status = String::new();
    while Instant::now() < deadline {
        if let Ok(Some(t)) = daemon.db.get_task("task-land") {
            final_status = t.status.clone();
            if final_status == "completed" {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(final_status, "completed", "queued landing should finish and mark task completed");
    assert!(
        !daemon.rpc_state.runtime_tracker.is_task_landing("task-land"),
        "landing slot should be cleared after exit"
    );

    daemon.shutdown().await;
}
