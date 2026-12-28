//! Wave 13 regression tests covering Tauri / Rust daemon runtime bugs reported in `t1683`:
//! 1. `fleet.list` & `session.changed` emit canonical `Session` wire objects (`id`, `purpose: "work"`,
//!    `state`, `cwd`, `statusFacts`) so quota bar dots blink blue when working and footer shows active count.
//! 2. `task.get` populates `sessions` (with `cwd`), live `activity`, `runs[].activity`, and `task.landing`.
//! 3. `task.pendingWork` and `task.land` pass bare target branch name to `commits_only_on` even when
//!    an `origin` remote exists (`landed_ref` returns `"origin/main"`), so Land button appears and merges cleanly.
//! 4. `agent.complete` triggers background `auto_land::land_completed_task` without waiting for `SessionExit`.
//! 5. `project.flow` binds live worktree and trunk sessions (with Windows case-insensitive `same_path`)
//!    and resolves `taskId`/`taskSeq`/`taskTitle`/`workerLabel` instead of `workspace unknown`.
//! 6. Persistent `StreamPrompts::Conversation` stream `result` events settle the turn cleanly:
//!    - clean `result` with no terminal contract -> posts reply, closes run, parks `awaiting_human`, no duplicate on exit
//!    - `TASK COMPLETE:` contract -> completes task & returns `TurnOutcome::NeedsAutoLand`
//!    - `NEEDS DECISION:` contract -> creates & parks question, parks `awaiting_human`
//!    - `is_error: true` -> closes run `failed`, parks `awaiting_human`

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::runtime::prompt_dispatch::DispatchOptions;
use warmstart_daemon::runtime::turn_handler::{handle_runner_event, TurnOutcome, TurnTracker};
use warmstart_daemon::runtime::RuntimeTracker;
use warmstart_daemon::{start_daemon, DaemonConfig};
use warmstart_db::{NewProject, NewSession, NewWorker};
use warmstart_protocol::TaskStatus;
use warmstart_runner::{OutputFraming, RunnerEvent};
use warmstart_workflow::lifecycle::{create_task, TaskCreateInput};
use warmstart_workflow::questions::open_questions;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-w13-{tag}-{}-{}",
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

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Warmstart Test")
        .env("GIT_AUTHOR_EMAIL", "test@warmstart.local")
        .env("GIT_COMMITTER_NAME", "Warmstart Test")
        .env("GIT_COMMITTER_EMAIL", "test@warmstart.local")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_git_repo_with_origin(repo: &Path, bare_origin: &Path) {
    std::fs::create_dir_all(bare_origin).unwrap();
    git_in(bare_origin, &["init", "--bare", "-b", "main"]);

    std::fs::create_dir_all(repo).unwrap();
    git_in(repo, &["init", "-b", "main"]);
    git_in(repo, &["config", "user.email", "test@warmstart.local"]);
    git_in(repo, &["config", "user.name", "Warmstart Test"]);
    std::fs::write(repo.join("README.md"), "# Seed\n").unwrap();
    std::fs::create_dir_all(repo.join(".warmstart")).unwrap();
    std::fs::write(
        repo.join(".warmstart").join("project.json"),
        json!({
            "schema_version": 1,
            "name": "W13Proj",
            "vcs": "git",
            "check": [],
            "landing": { "target": "main", "finish": "commit-and-merge" },
            "workspaces": { "poolSize": 2 }
        })
        .to_string(),
    )
    .unwrap();
    git_in(repo, &["add", "."]);
    git_in(repo, &["commit", "-m", "initial"]);
    git_in(
        repo,
        &["remote", "add", "origin", &bare_origin.to_string_lossy()],
    );
    git_in(repo, &["push", "-u", "origin", "main"]);
}

async fn start_test_daemon(tmp: &TempDir) -> warmstart_daemon::RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        token: None,
        version: "0.3.18-w13".to_string(),
        cost_models_dirs: vec![repo_costmodels_dir()],
        agent_auth: None,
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fleet_list_session_changed_and_task_get_expose_live_session_wire_fields() {
    let tmp = TempDir::new("fleet-taskget");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut ev_rx = daemon.rpc_state.events_tx.subscribe();

    let repo = tmp.0.join("repo");
    let origin = tmp.0.join("origin.git");
    init_git_repo_with_origin(&repo, &origin);
    let iso = tmp.0.join("iso");
    std::fs::create_dir_all(&iso).unwrap();

    let proj = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy(), "name": "FleetProj" })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    let worker = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "worker.create",
        Some(json!({
            "adapterId": "antigravity-cli",
            "label": "Agy",
            "enabled": true,
            "isolationRoot": iso.to_string_lossy(),
        })),
    )
    .await;
    let wid = worker["id"].as_str().unwrap().to_string();

    let task = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.create",
        Some(json!({ "projectId": pid, "title": "Check live session fields" })),
    )
    .await;
    let tid = task["id"].as_str().unwrap().to_string();

    let out = warmstart_daemon::runtime::prompt_dispatch::dispatch_planned_task(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &tid,
        &wid,
        None,
        None,
        DispatchOptions {
            binary_override: Some(PathBuf::from("node")),
            extra_args: vec![
                "-e".to_string(),
                "setTimeout(() => process.exit(0), 30000)".to_string(),
                "--".to_string(),
            ],
            is_trunk_override: Some(false),
        },
    )
    .expect("dispatch mock session");

    // 1. `session.changed` event carries canonical `session` object.
    let mut saw_session_changed = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), ev_rx.recv()).await {
            Ok(Ok(raw)) => {
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    if v["type"] == "session.changed"
                        && v["session"]["id"] == out.session_id
                        && v["session"]["purpose"] == "work"
                    {
                        saw_session_changed = true;
                        break;
                    }
                }
            }
            _ => break,
        }
    }
    assert!(
        saw_session_changed,
        "session.changed broadcast must include canonical session object with id & purpose='work'"
    );

    // 2. `fleet.list` exposes `id`, `purpose: "work"`, `state: "live"`, `cwd`, and `statusFacts`.
    let fleet = rpc_ok(&client, daemon.port, &daemon.token, "fleet.list", None).await;
    let entry = fleet
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["worker"]["id"] == wid)
        .expect("worker entry");
    let sess = entry["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == out.session_id)
        .expect("live session in fleet.list");
    assert_eq!(sess["purpose"], "work");
    assert_eq!(sess["state"], "live");
    assert_eq!(sess["cwd"], out.workspace_path.to_string_lossy().as_ref());
    assert_eq!(entry["statusFacts"]["quotaProbe"], "cli");
    assert_eq!(entry["statusFacts"]["loginKind"], "external");

    // 3. `task.get` exposes `sessions` (with `cwd`), `activity`, `runs[].activity`, and `task.landing`.
    let _ = daemon.rpc_state.sessions.peephole.note_activity(
        &tid,
        "[Tool: read_file]\n",
        Some(&out.run_id),
        OutputFraming::Message,
        1_700_000_000_123,
    );
    daemon.rpc_state.runtime_tracker.mark_landing(&tid);
    let detail = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": tid })),
    )
    .await;
    daemon.rpc_state.runtime_tracker.clear_landing(&tid);
    assert_eq!(detail["task"]["landing"], true);
    assert_eq!(
        detail["sessions"][0]["cwd"],
        out.workspace_path.to_string_lossy().as_ref()
    );
    assert_eq!(detail["sessions"][0]["id"], out.session_id);
    assert_eq!(detail["activity"][0]["text"], "[Tool: read_file]");
    assert_eq!(detail["runs"][0]["activity"][0]["text"], "[Tool: read_file]");

    // 4. `project.flow` binds the running worktree session even with mismatched Windows drive case.
    if cfg!(windows) {
        let ws_res = format!("workspace:{pid}");
        let orig_path = out.workspace_path.to_string_lossy().into_owned();
        let lower_drive = if orig_path.len() > 1 && orig_path.as_bytes()[1] == b':' {
            format!("{}{}", orig_path[..1].to_ascii_lowercase(), &orig_path[1..])
        } else {
            orig_path.clone()
        };
        daemon
            .db
            .write(|tx| {
                tx.execute(
                    "update resource_claims set member = ? where resource_id = ? and holder = ?",
                    (&lower_drive, &ws_res, &out.session_id),
                )?;
                Ok(())
            })
            .unwrap();
    }
    let flow = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "project.flow",
        Some(json!({ "projectId": pid })),
    )
    .await;
    let bound = flow
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["taskId"] == tid)
        .expect("project.flow must bind running task to its workspace");
    assert_eq!(bound["holding"], "session");
    assert_eq!(bound["workerLabel"], "Agy");
    assert_eq!(bound["sessionId"], out.session_id);
    assert_eq!(bound["taskStatus"], "running");

    daemon.rpc_state.sessions.close_session(&out.session_id);
    let _ = rpc_ok(&client, daemon.port, &daemon.token, "daemon.stop", None).await;
    daemon.wait_for_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_work_and_task_land_work_with_origin_remote_present() {
    let tmp = TempDir::new("origin-land");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let repo = tmp.0.join("repo");
    let origin = tmp.0.join("origin.git");
    init_git_repo_with_origin(&repo, &origin);

    let proj = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy(), "name": "OriginProj" })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    // Create a branch with 1 unlanded commit while `origin/main` exists!
    let branch = "warmstart/t1-origin-land-test";
    git_in(&repo, &["checkout", "-b", branch]);
    std::fs::write(repo.join("feature.txt"), "hello origin\n").unwrap();
    git_in(&repo, &["add", "feature.txt"]);
    git_in(&repo, &["commit", "-m", "feat: add feature"]);
    git_in(&repo, &["checkout", "main"]);

    let now = 1_700_000_010_000i64;
    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Land with origin remote".to_string(),
            project_id: Some(pid),
            kind: "work".to_string(),
            status: Some(TaskStatus::AwaitingHuman),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let mut t = task;
    t.branch = Some(branch.to_string());
    daemon.db.update_task(&t).unwrap();

    let pending = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.pendingWork",
        Some(json!({ "id": t.id })),
    )
    .await;
    assert_eq!(pending["supported"], true);
    assert_eq!(
        pending["unlandedCommits"], 1,
        "commits_only_on must receive bare target 'main', not 'origin/main'"
    );

    let landed = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.land",
        Some(json!({ "id": t.id })),
    )
    .await;
    assert_eq!(landed["landed"], true);
    assert_eq!(landed["task"]["status"], "completed");
    assert!(repo.join("feature.txt").exists());

    let _ = rpc_ok(&client, daemon.port, &daemon.token, "daemon.stop", None).await;
    daemon.wait_for_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_complete_triggers_auto_land_without_session_exit() {
    let tmp = TempDir::new("agent-autoland");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let repo = tmp.0.join("repo");
    let origin = tmp.0.join("origin.git");
    init_git_repo_with_origin(&repo, &origin);
    let iso = tmp.0.join("iso");
    std::fs::create_dir_all(&iso).unwrap();

    let proj = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy(), "name": "AutoLandProj" })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    let worker = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "worker.create",
        Some(json!({
            "adapterId": "antigravity-cli",
            "label": "Agy",
            "enabled": true,
            "isolationRoot": iso.to_string_lossy(),
        })),
    )
    .await;
    let wid = worker["id"].as_str().unwrap().to_string();

    let branch = "warmstart/t1-agent-complete-land";
    git_in(&repo, &["checkout", "-b", branch]);
    std::fs::write(repo.join("auto.txt"), "auto landed\n").unwrap();
    git_in(&repo, &["add", "auto.txt"]);
    git_in(&repo, &["commit", "-m", "feat: auto land"]);
    git_in(&repo, &["checkout", "main"]);

    let now = 1_700_000_020_000i64;
    let mut task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Auto land on agent.complete".to_string(),
            project_id: Some(pid.clone()),
            kind: "work".to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    task.branch = Some(branch.to_string());
    daemon.db.update_task(&task).unwrap();

    let sid = "sess-persistent-agy";
    let rid = "run-persistent-agy";
    daemon
        .db
        .insert_session(&NewSession {
            id: sid.to_string(),
            worker_id: wid.clone(),
            adapter_id: "antigravity-cli".to_string(),
            transport: "stream".to_string(),
            cwd: repo.to_string_lossy().into_owned(),
            state: "live".to_string(),
            started_at: now,
            project_id: Some(pid.clone()),
            model: None,
            effort: None,
        })
        .unwrap();
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into runs (id, task_id, project_id, session_id, worker_id, started_at, adapter_id)
                 values (?, ?, ?, ?, ?, ?, 'antigravity-cli')",
                (rid, &task.id, &pid, sid, &wid, now),
            )?;
            Ok(())
        })
        .unwrap();

    let mut events_rx = daemon.rpc_state.events_tx.subscribe();

    // Call agent.complete WITHOUT emitting SessionExit.
    let res = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "agent.complete",
        Some(json!({ "sessionId": sid, "summary": "All done" })),
    )
    .await;
    assert_eq!(res["ok"], true);

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut landed = false;
    while Instant::now() < deadline {
        if let Ok(Some(fresh)) = daemon.db.get_task(&task.id) {
            if fresh.landed_head_sha.is_some() {
                landed = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        landed,
        "agent.complete must trigger background auto_land without waiting for SessionExit"
    );
    assert!(repo.join("auto.txt").exists());

    let mut landing_states = Vec::new();
    let collect_deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < collect_deadline {
        match events_rx.try_recv() {
            Ok(raw) => {
                if let Ok(ev) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if ev["type"] == "task.changed" && ev["task"]["id"] == task.id {
                        if let Some(flag) = ev["task"]["landing"].as_bool() {
                            landing_states.push(flag);
                        }
                    }
                }
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                if landing_states.contains(&true) && landing_states.last() == Some(&false) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
        }
    }
    assert!(
        landing_states.contains(&true),
        "expected a task.changed broadcast with landing=true, got: {landing_states:?}"
    );
    assert_eq!(
        landing_states.last().copied(),
        Some(false),
        "final task.changed broadcast must report landing=false after guard drop, got: {landing_states:?}"
    );

    let detail = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": task.id })),
    )
    .await;
    let events: Vec<&str> = detail["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["event"].as_str())
        .collect();
    assert!(
        !events.contains(&"landing.started"),
        "auto-land must not emit a duplicate landing.started message, got: {events:?}"
    );
    assert!(events.contains(&"landing.landed"), "got events: {events:?}");

    let _ = rpc_ok(&client, daemon.port, &daemon.token, "daemon.stop", None).await;
    daemon.wait_for_shutdown().await;
}

#[tokio::test]
async fn conversation_stream_result_settles_turn_without_hanging() {
    let tmp = TempDir::new("conv-result");
    let daemon = start_test_daemon(&tmp).await;
    let tracker = RuntimeTracker::new();
    let mut turns = TurnTracker::new();
    let now = 1_700_000_030_000i64;

    let seed = |tag: &str, kind: &str| {
        let pid = format!("proj-{tag}");
        let wid = format!("worker-{tag}");
        let sid = format!("sess-{tag}");
        let rid = format!("run-{tag}");
        let root = format!("C:/tmp/{pid}");
        daemon
            .db
            .insert_project(&NewProject {
                id: pid.clone(),
                name: format!("P-{tag}"),
                root: root.clone(),
                vcs: "git".to_string(),
                created_at: now,
            })
            .unwrap();
        daemon
            .db
            .insert_worker(&NewWorker {
                id: wid.clone(),
                adapter_id: "antigravity-cli".to_string(),
                label: "Agy".to_string(),
                isolation_root: format!("C:/tmp/iso-{tag}"),
                created_at: now,
            })
            .unwrap();
        let task = create_task(
            &daemon.db,
            TaskCreateInput {
                title: format!("Conv result {tag}"),
                project_id: Some(pid.clone()),
                kind: kind.to_string(),
                status: Some(TaskStatus::Running),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        daemon
            .db
            .insert_session(&NewSession {
                id: sid.clone(),
                worker_id: wid.clone(),
                adapter_id: "antigravity-cli".to_string(),
                transport: "stream".to_string(),
                cwd: root,
                state: "live".to_string(),
                started_at: now,
                project_id: Some(pid.clone()),
                model: None,
                effort: None,
            })
            .unwrap();
        daemon
            .db
            .write(|tx| {
                tx.execute(
                    "insert into runs (id, task_id, project_id, session_id, worker_id, started_at, adapter_id)
                     values (?, ?, ?, ?, ?, ?, 'antigravity-cli')",
                    (&rid, &task.id, &pid, &sid, &wid, now),
                )?;
                Ok(())
            })
            .unwrap();
        (task.id, sid, rid)
    };

    // Case 1: clean reply with no terminal contract closes run and parks awaiting_human without duplicate on exit.
    let (tid1, sid1, rid1) = seed("plain", "work");
    let out1 = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sid1.clone(),
            event: json!({ "kind": "result", "text": "Here is the answer." }),
        },
        now + 1_000,
    );
    assert_eq!(
        out1,
        TurnOutcome::Parked {
            task_id: tid1.clone(),
            status: "awaiting_human".to_string()
        }
    );
    assert!(daemon.db.get_run(&rid1).unwrap().unwrap().ended_at.is_some());
    let exit1 = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: sid1,
            exit_code: Some(0),
            deliberate_close: true,
        },
        now + 1_100,
    );
    assert_eq!(
        exit1,
        TurnOutcome::Parked {
            task_id: tid1.clone(),
            status: "awaiting_human".to_string()
        }
    );
    let sys_count1: i64 = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select count(*) from task_messages where task_id = ? and role = 'system'",
                (&tid1,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(
        sys_count1, 0,
        "exit after settled conversation stream result must not append duplicate system message"
    );

    // Case 2: TASK COMPLETE contract completes task and requests auto-land; SessionExit appends no duplicate.
    let (tid2, sid2, _rid2) = seed("complete", "work");
    let out2 = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sid2.clone(),
            event: json!({
                "kind": "result",
                "text": "Implemented the fix.\nTASK COMPLETE: Done and verified"
            }),
        },
        now + 2_000,
    );
    // Branchless work tasks complete directly without invoking auto-land (t1717).
    assert_eq!(out2, TurnOutcome::Updated);
    assert_eq!(daemon.db.get_task(&tid2).unwrap().unwrap().status, "completed");
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: sid2,
            exit_code: Some(0),
            deliberate_close: true,
        },
        now + 2_100,
    );
    let agent_msgs2: Vec<(String, Option<String>)> = daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select text, event from task_messages where task_id = ? and role = 'agent' order by id",
            )?;
            let mut rows = stmt.query((&tid2,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((r.get(0)?, r.get(1)?));
            }
            Ok(out)
        })
        .unwrap();
    assert_eq!(agent_msgs2.len(), 2, "expected prose + task_complete only, got: {agent_msgs2:?}");
    assert_eq!(agent_msgs2[0].1, None);
    assert_eq!(agent_msgs2[1].1.as_deref(), Some("task_complete"));

    // Case 3: NEEDS DECISION contract creates parked question and parks task awaiting_human; SessionExit appends no duplicate.
    let (tid3, sid3, _rid3) = seed("decision", "work");
    let out3 = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sid3.clone(),
            event: json!({
                "kind": "result",
                "text": "Investigated both options.\nNEEDS DECISION: Which approach?\n- A — fast\n- B — safe"
            }),
        },
        now + 3_000,
    );
    assert_eq!(
        out3,
        TurnOutcome::Parked {
            task_id: tid3.clone(),
            status: "awaiting_human".to_string()
        }
    );
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: sid3,
            exit_code: Some(0),
            deliberate_close: true,
        },
        now + 3_100,
    );
    let qs = open_questions(&daemon.db, Some(&tid3)).unwrap();
    assert_eq!(qs.len(), 1);
    assert!(qs[0].parked_at.is_some());
    assert!(qs[0].question.contains("Which approach?"));
    let agent_count3: i64 = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select count(*) from task_messages where task_id = ? and role = 'agent'",
                (&tid3,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(agent_count3, 1, "expected single prose message on NEEDS DECISION + exit");

    // Case 4: errored result closes run as failed and parks task awaiting_human; SessionExit appends no duplicate.
    let (tid4, sid4, rid4) = seed("err", "work");
    let out4 = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sid4.clone(),
            event: json!({
                "kind": "result",
                "is_error": true,
                "text": "API error 500"
            }),
        },
        now + 4_000,
    );
    assert_eq!(
        out4,
        TurnOutcome::Parked {
            task_id: tid4.clone(),
            status: "awaiting_human".to_string()
        }
    );
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: sid4,
            exit_code: Some(1),
            deliberate_close: false,
        },
        now + 4_100,
    );
    assert_eq!(
        daemon.db.get_run(&rid4).unwrap().unwrap().outcome.as_deref(),
        Some("failed")
    );
    let (agent_count4, sys_count4): (i64, i64) = daemon
        .db
        .read(|conn| {
            Ok((
                conn.query_row(
                    "select count(*) from task_messages where task_id = ? and role = 'agent'",
                    (&tid4,),
                    |r| r.get(0),
                )?,
                conn.query_row(
                    "select count(*) from task_messages where task_id = ? and role = 'system'",
                    (&tid4,),
                    |r| r.get(0),
                )?,
            ))
        })
        .unwrap();
    assert_eq!(agent_count4, 0, "errored result must not append an agent bubble on exit");
    assert_eq!(sys_count4, 1, "expected single system failure message");

    // Case 5: >8,500-byte reply ending in TASK COMPLETE: + SessionExit produces no truncated duplicate (t1685 regression).
    let (tid5, sid5, _rid5) = seed("long", "work");
    let long_prose = format!("Summary header.\n\n{}", "Long diagnostic detail line.\n".repeat(310));
    assert!(long_prose.len() > 8_500);
    let full_text5 = format!("{long_prose}\nTASK COMPLETE: Finished long run");
    let out5 = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sid5.clone(),
            event: json!({
                "kind": "assistant_text",
                "text": full_text5
            }),
        },
        now + 5_000,
    );
    assert_eq!(out5, TurnOutcome::Updated);
    let res5 = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sid5.clone(),
            event: json!({
                "kind": "result",
                "text": full_text5
            }),
        },
        now + 5_100,
    );
    assert_eq!(res5, TurnOutcome::Updated);
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: sid5,
            exit_code: Some(0),
            deliberate_close: true,
        },
        now + 5_200,
    );
    let agent_msgs5: Vec<(String, Option<String>)> = daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select text, event from task_messages where task_id = ? and role = 'agent' order by id",
            )?;
            let mut rows = stmt.query((&tid5,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((r.get(0)?, r.get(1)?));
            }
            Ok(out)
        })
        .unwrap();
    assert_eq!(agent_msgs5.len(), 2, "expected 1 untruncated prose + 1 task_complete, got {} msgs", agent_msgs5.len());
    assert_eq!(agent_msgs5[0].0, long_prose.trim());
    assert_eq!(agent_msgs5[0].1, None);
    assert_eq!(agent_msgs5[1].1.as_deref(), Some("task_complete"));

    // Case 6: agent.complete (ended run) + >8,500-byte SessionStream(result) with TASK COMPLETE: tail + SessionExit (t1689/t1694 regression).
    let (tid6, sid6, _rid6) = seed("helper", "work");
    let long_prose6 = format!("Helper reply start.\n\n{}", "Analysis output line.\n".repeat(400));
    assert!(long_prose6.len() > 8_500);
    let full_text6 = format!("{long_prose6}\nTASK COMPLETE: Done via helper");
    let client = reqwest::Client::new();
    let complete6 = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "agent.complete",
        Some(json!({ "sessionId": sid6, "summary": "Done via helper" })),
    )
    .await;
    assert_eq!(complete6["ok"], true);
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sid6.clone(),
            event: json!({
                "kind": "assistant_text",
                "text": full_text6
            }),
        },
        now + 6_050,
    );
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionStream {
            session_id: sid6.clone(),
            event: json!({
                "kind": "result",
                "text": full_text6
            }),
        },
        now + 6_100,
    );
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: sid6,
            exit_code: Some(0),
            deliberate_close: true,
        },
        now + 6_200,
    );
    let agent_msgs6: Vec<(String, Option<String>)> = daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select text, event from task_messages where task_id = ? and role = 'agent' order by id",
            )?;
            let mut rows = stmt.query((&tid6,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((r.get(0)?, r.get(1)?));
            }
            Ok(out)
        })
        .unwrap();
    assert_eq!(agent_msgs6.len(), 2, "expected task_complete + 1 stripped prose msg, got {} msgs", agent_msgs6.len());
    assert_eq!(agent_msgs6[0].1.as_deref(), Some("task_complete"));
    assert_eq!(agent_msgs6[1].1, None);
    assert_eq!(agent_msgs6[1].0, long_prose6.trim());

    // Case 7: task.get orders messages by causal sort_order/insertion order even when timestamps move backwards,
    // and keeps pending queued messages last.
    let (tid7, _sid7, _rid7) = seed("order", "work");
    warmstart_workflow::lifecycle::append_task_message(
        &daemon.db,
        &tid7,
        "human",
        "First message",
        None,
        None,
        None,
        now + 7_500,
    )
    .unwrap();
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into task_messages (task_id, role, text, ts, queued, delivered_at, sort_order)
                 values (?, 'human', 'Queued follow-up', ?, 1, null, 2)",
                (&tid7, now + 7_100),
            )?;
            Ok(())
        })
        .unwrap();
    warmstart_workflow::lifecycle::append_task_message(
        &daemon.db,
        &tid7,
        "agent",
        "Reply before queued",
        None,
        None,
        None,
        now + 7_000,
    )
    .unwrap();
    let detail7 = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": tid7 })),
    )
    .await;
    let texts7: Vec<&str> = detail7["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["text"].as_str())
        .collect();
    assert_eq!(
        texts7,
        vec!["First message", "Reply before queued", "Queued follow-up"]
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flow_reconciles_claims_ignores_stale_claims_emits_events_and_binds_landing() {
    let tmp = TempDir::new("flow-sync");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut ev_rx = daemon.rpc_state.events_tx.subscribe();

    let repo = tmp.0.join("repo");
    let origin = tmp.0.join("origin.git");
    init_git_repo_with_origin(&repo, &origin);
    let iso = tmp.0.join("iso");
    std::fs::create_dir_all(&iso).unwrap();

    let proj = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "project.add",
        Some(json!({ "root": repo.to_string_lossy(), "name": "FlowSync" })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    let worker = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "worker.create",
        Some(json!({
            "adapterId": "antigravity-cli",
            "label": "Agy",
            "enabled": true,
            "isolationRoot": iso.to_string_lossy(),
        })),
    )
    .await;
    let wid = worker["id"].as_str().unwrap().to_string();

    // 1. Seed a leftover open claim from a closed session (simulating stale pre-restart state).
    let old_task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Completed task holding stale claim".to_string(),
            project_id: Some(pid.clone()),
            kind: "work".to_string(),
            status: Some(TaskStatus::Completed),
            ..Default::default()
        },
        1_700_000_000_000,
    )
    .unwrap();
    let old_sid = Uuid::new_v4().to_string();
    let old_rid = Uuid::new_v4().to_string();
    let live_task = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.create",
        Some(json!({ "projectId": pid, "title": "Running task in ws1" })),
    )
    .await;
    let live_tid = live_task["id"].as_str().unwrap().to_string();

    let out = warmstart_daemon::runtime::prompt_dispatch::dispatch_planned_task(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &live_tid,
        &wid,
        None,
        None,
        DispatchOptions {
            binary_override: Some(PathBuf::from("node")),
            extra_args: vec![
                "-e".to_string(),
                "setTimeout(() => process.exit(0), 30000)".to_string(),
                "--".to_string(),
            ],
            is_trunk_override: Some(false),
        },
    )
    .expect("dispatch live task");

    let ws_res = format!("workspace:{pid}");
    let ws_path_str = out.workspace_path.to_string_lossy().into_owned();
    let swapped_case_path = if cfg!(windows) && ws_path_str.len() > 1 && ws_path_str.as_bytes()[1] == b':' {
        let ch = ws_path_str.chars().next().unwrap();
        let toggled = if ch.is_ascii_lowercase() {
            ch.to_ascii_uppercase()
        } else {
            ch.to_ascii_lowercase()
        };
        format!("{toggled}{}", &ws_path_str[1..])
    } else {
        ws_path_str.clone()
    };

    // Insert an OLDER stale claim (with toggled Windows drive case) whose closed session ran a completed task.
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into sessions (id, worker_id, adapter_id, transport, project_id, purpose, state, cwd, started_at, closed_at)
                 values (?, ?, 'antigravity-cli', 'stream', ?, 'work', 'closed', ?, 1700000000000, 1700000000500)",
                (&old_sid, &wid, &pid, &swapped_case_path),
            )?;
            tx.execute(
                "insert into runs (id, task_id, worker_id, session_id, kind, started_at, ended_at, outcome)
                 values (?, ?, ?, ?, 'work', 1700000000000, 1700000000500, 'completed')",
                (&old_rid, &old_task.id, &wid, &old_sid),
            )?;
            tx.execute(
                "insert into resource_claims (id, resource_id, member, holder, amount, acquired_at, released_at)
                 values ('stale-claim', ?, ?, ?, 1, 1000, null)",
                (&ws_res, &swapped_case_path, &old_sid),
            )?;
            Ok(())
        })
        .unwrap();

    // `dispatch_planned_task` must have emitted `resource.changed` when acquiring the workspace claim.
    let mut saw_resource_acquire = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), ev_rx.recv()).await {
            Ok(Ok(raw)) => {
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    if v["type"] == "resource.changed"
                        && v["availability"]["resource"]["id"] == ws_res
                    {
                        saw_resource_acquire = true;
                        break;
                    }
                }
            }
            _ => break,
        }
    }
    assert!(
        saw_resource_acquire,
        "acquire_workspace_claim must broadcast resource.changed"
    );

    // 2. `project.flow` skips the older stale/terminal claim and binds the live running task to ws1.
    let flow = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "project.flow",
        Some(json!({ "projectId": pid })),
    )
    .await;
    let bound = flow
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["taskId"] == live_tid)
        .expect("project.flow must bind live task despite older stale claim");
    assert_eq!(bound["holding"], "session");
    assert_eq!(bound["sessionId"], out.session_id);
    assert_eq!(bound["workerLabel"], "Agy");

    // 3. Startup reconciliation releases all open claims.
    let released = warmstart_daemon::lifecycle::reconcile_claims_on_startup(&daemon.db, 1_700_000_010_000);
    assert!(released >= 2, "expected stale + live claims released, got {released}");
    let open_after: i64 = daemon
        .db
        .read(|conn| {
            let count = conn.query_row(
                "select count(*) from resource_claims where released_at is null",
                [],
                |r| r.get(0),
            )?;
            Ok(count)
        })
        .unwrap();
    assert_eq!(open_after, 0);

    // 4. Even with no claims left, active trunk lease + mark_landing binds the task to trunk with holding='landing',
    // and deduplicates if a worktree claim also references the same task.
    let land_task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Task landing on trunk".to_string(),
            project_id: Some(pid.clone()),
            kind: "work".to_string(),
            status: Some(TaskStatus::AwaitingHuman),
            ..Default::default()
        },
        1_700_000_011_000,
    )
    .unwrap();
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into resource_claims (id, resource_id, member, holder, amount, acquired_at, released_at)
                 values ('dup-wt-claim', ?, ?, ?, 1, 2000, null)",
                (&ws_res, &ws_path_str, &land_task.id),
            )?;
            Ok(())
        })
        .unwrap();
    daemon
        .rpc_state
        .runtime_tracker
        .try_acquire_trunk(&pid, &land_task.id)
        .unwrap();
    daemon
        .rpc_state
        .runtime_tracker
        .mark_landing(&land_task.id);
    let flow_land = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "project.flow",
        Some(json!({ "projectId": pid })),
    )
    .await;
    daemon
        .rpc_state
        .runtime_tracker
        .clear_landing(&land_task.id);
    daemon
        .rpc_state
        .runtime_tracker
        .release_trunk(&pid, &land_task.id);

    let land_rows: Vec<&Value> = flow_land
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| w["taskId"] == land_task.id)
        .collect();
    assert_eq!(
        land_rows.len(),
        1,
        "project.flow must deduplicate a task across trunk and worktree rows"
    );
    assert_eq!(land_rows[0]["holding"], "landing");

    // 5. SessionExit releases remaining session claims and broadcasts `resource.changed`.
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into resource_claims (id, resource_id, member, holder, amount, acquired_at, released_at)
                 values ('exit-claim', ?, ?, ?, 1, 3000, null)",
                (&ws_res, &ws_path_str, &out.session_id),
            )?;
            Ok(())
        })
        .unwrap();
    let mut ev_rx2 = daemon.rpc_state.events_tx.subscribe();
    let mut turns = TurnTracker::new();
    let _ = handle_runner_event(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &mut turns,
        &RunnerEvent::SessionExit {
            session_id: out.session_id.clone(),
            exit_code: Some(0),
            deliberate_close: false,
        },
        1_700_000_020_000,
    );
    let mut saw_resource_release = false;
    let deadline2 = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline2 {
        match tokio::time::timeout(Duration::from_millis(200), ev_rx2.recv()).await {
            Ok(Ok(raw)) => {
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    if v["type"] == "resource.changed"
                        && v["availability"]["resource"]["id"] == ws_res
                    {
                        saw_resource_release = true;
                        break;
                    }
                }
            }
            _ => break,
        }
    }
    assert!(
        saw_resource_release,
        "release_session_claims must broadcast resource.changed"
    );

    daemon.rpc_state.sessions.close_session(&out.session_id);
    daemon.shutdown().await;
}
