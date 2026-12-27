//! Regression tests for t1684: orchestrator models (custom presets and built-in orchestrator
//! slugs) must never inherit, persist, transmit, or expose a thinking/effort level.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::runtime::prompt_dispatch::{dispatch_planned_task, DispatchOptions};
use warmstart_daemon::scheduler_loop::run_tick_once;
use warmstart_daemon::{start_daemon, DaemonConfig};
use warmstart_db::{NewRun, NewSession};
use warmstart_protocol::TaskStatus;
use warmstart_workflow::lifecycle::{create_task, set_status, StatusExtra, TaskCreateInput};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-t1684-{tag}-{}-{}",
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

async fn start_test_daemon(tmp: &TempDir) -> warmstart_daemon::RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.join("data")),
        port: 0,
        token: None,
        version: "0.3.18-t1684".to_string(),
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

fn find_node_bin() -> PathBuf {
    warmstart_os::which("node").expect("node must be on PATH for mock dispatch")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orchestrator_dispatch_persists_null_effort_and_omits_effort_flag() {
    let tmp = TempDir::new("dispatch");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let iso = tmp.0.join("iso");
    std::fs::create_dir_all(&iso).unwrap();

    let worker = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "worker.create",
        Some(json!({
            "adapterId": "antigravity-cli",
            "label": "Antigravity",
            "enabled": true,
            "isolationRoot": iso.to_string_lossy(),
        })),
    )
    .await;
    let wid = worker["id"].as_str().unwrap().to_string();

    let presets = json!([
        {
            "id": "orchestrator:neon-high-orchestrator",
            "label": "Neon High Orchestrator",
            "plannerModel": "gemini-4-neon",
            "plannerEffort": "high",
            "executorModel": "gemini-4-hydrogen",
            "executorEffort": "high"
        }
    ]);
    let identity = json!({
        "loggedIn": true,
        "discoveredModels": [
            { "id": "gemini-4-neon", "label": "Gemini 4 Neon", "effortLevels": ["low", "medium", "high", "xhigh"] },
            { "id": "gemini-pro-orchestrator", "label": "Orchestrator (Carbon)", "effortLevels": [] }
        ]
    });
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update workers set default_model = ?, default_effort = ?, orchestrator_presets_json = ?, identity_json = ? where id = ?",
                (
                    "claude-opus-5-5",
                    "medium",
                    presets.to_string(),
                    identity.to_string(),
                    &wid,
                ),
            )?;
            Ok(())
        })
        .expect("configure worker");

    let node = find_node_bin();

    // 1. Custom orchestrator preset: must NOT inherit worker.default_effort ("medium") and must omit --effort.
    let args_preset_file = tmp.0.join("preset-args.json");
    let task_preset = create_task(
        &daemon.db,
        TaskCreateInput {
            project_id: None,
            title: "Custom orchestrator preset task".to_string(),
            constraints_json: json!({
                "workerId": wid,
                "adapterId": "antigravity-cli",
                "model": "orchestrator:neon-high-orchestrator"
            })
            .to_string(),
            ..Default::default()
        },
        1_700_000_000_100,
    )
    .expect("create preset task");

    let script_preset = format!(
        "require('fs').writeFileSync({}, JSON.stringify(process.argv.slice(1))); process.exit(0);",
        serde_json::to_string(&args_preset_file.to_string_lossy().into_owned()).unwrap()
    );
    let out_preset = dispatch_planned_task(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &task_preset.id,
        &wid,
        Some("orchestrator:neon-high-orchestrator"),
        None,
        DispatchOptions {
            binary_override: Some(node.clone()),
            extra_args: vec!["-e".to_string(), script_preset, "--".to_string()],
            is_trunk_override: None,
        },
    )
    .expect("dispatch custom orchestrator preset");

    let sess_effort: Option<String> = daemon
        .db
        .read(|conn| {
            Ok(conn
                .query_row(
                    "select effort from sessions where id = ?",
                    (&out_preset.session_id,),
                    |r| r.get(0),
                )?)
        })
        .expect("read preset session effort");
    assert_eq!(sess_effort, None, "custom orchestrator session effort must be NULL");

    let detail = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": task_preset.id })),
    )
    .await;
    assert!(detail["task"]["ranEffort"].is_null());
    assert!(detail["sessions"][0]["effort"].is_null());

    // Wait briefly for the mock node process to finish writing argv.
    for _ in 0..40 {
        if args_preset_file.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let spawned_preset_args: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(&args_preset_file).expect("read preset argv"))
            .expect("parse preset argv");
    assert!(
        !spawned_preset_args.iter().any(|a| a == "--effort"),
        "custom orchestrator spawn args must not include --effort: {spawned_preset_args:?}"
    );
    assert!(
        spawned_preset_args.iter().any(|a| a == "--settings"),
        "custom orchestrator spawn args must include --settings: {spawned_preset_args:?}"
    );

    // 2. Built-in discovered orchestrator slug: must NOT inherit worker.default_effort ("medium").
    let args_builtin_file = tmp.0.join("builtin-args.json");
    let task_builtin = create_task(
        &daemon.db,
        TaskCreateInput {
            project_id: None,
            title: "Built-in orchestrator task".to_string(),
            constraints_json: json!({
                "workerId": wid,
                "adapterId": "antigravity-cli",
                "model": "gemini-pro-orchestrator"
            })
            .to_string(),
            ..Default::default()
        },
        1_700_000_000_200,
    )
    .expect("create builtin task");

    let script_builtin = format!(
        "require('fs').writeFileSync({}, JSON.stringify(process.argv.slice(1))); process.exit(0);",
        serde_json::to_string(&args_builtin_file.to_string_lossy().into_owned()).unwrap()
    );
    let out_builtin = dispatch_planned_task(
        &daemon.rpc_state,
        &daemon.rpc_state.runtime_tracker,
        &task_builtin.id,
        &wid,
        Some("gemini-pro-orchestrator"),
        Some("medium"),
        DispatchOptions {
            binary_override: Some(node),
            extra_args: vec!["-e".to_string(), script_builtin, "--".to_string()],
            is_trunk_override: None,
        },
    )
    .expect("dispatch builtin orchestrator");

    let builtin_effort: Option<String> = daemon
        .db
        .read(|conn| {
            Ok(conn
                .query_row(
                    "select effort from sessions where id = ?",
                    (&out_builtin.session_id,),
                    |r| r.get(0),
                )?)
        })
        .expect("read builtin session effort");
    assert_eq!(builtin_effort, None, "built-in orchestrator session effort must be NULL");

    let detail_builtin = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": task_builtin.id })),
    )
    .await;
    assert!(detail_builtin["task"]["ranEffort"].is_null());
    assert!(detail_builtin["sessions"][0]["effort"].is_null());

    for _ in 0..40 {
        if args_builtin_file.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let spawned_builtin_args: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(&args_builtin_file).expect("read builtin argv"))
            .expect("parse builtin argv");
    assert!(
        !spawned_builtin_args.iter().any(|a| a == "--effort"),
        "built-in orchestrator spawn args must not include --effort: {spawned_builtin_args:?}"
    );

    // 3. Historical stale session with effort='medium' on an orchestrator model must still report ranEffort=null.
    let task_stale = create_task(
        &daemon.db,
        TaskCreateInput {
            project_id: None,
            title: "Stale orchestrator session task".to_string(),
            constraints_json: json!({
                "workerId": wid,
                "adapterId": "antigravity-cli",
                "model": "orchestrator:neon-high-orchestrator"
            })
            .to_string(),
            ..Default::default()
        },
        1_700_000_000_300,
    )
    .expect("create stale task");
    let stale_sid = format!("stale-sess-{}", Uuid::new_v4().simple());
    daemon
        .db
        .insert_session(&NewSession {
            id: stale_sid.clone(),
            worker_id: wid.clone(),
            adapter_id: "antigravity-cli".to_string(),
            transport: "stream".to_string(),
            cwd: iso.to_string_lossy().into_owned(),
            state: "closed".to_string(),
            started_at: 1_700_000_000_310,
            project_id: None,
            model: Some("orchestrator:neon-high-orchestrator".to_string()),
            effort: Some("medium".to_string()),
        })
        .expect("insert stale session");
    daemon
        .db
        .insert_run(&NewRun {
            id: format!("stale-run-{}", Uuid::new_v4().simple()),
            worker_id: wid.clone(),
            started_at: 1_700_000_000_310,
            task_id: Some(task_stale.id.clone()),
            project_id: None,
            session_id: Some(stale_sid),
            adapter_id: Some("antigravity-cli".to_string()),
            model: Some("orchestrator:neon-high-orchestrator".to_string()),
        })
        .expect("insert stale run");

    let stale_detail = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": task_stale.id })),
    )
    .await;
    assert!(
        stale_detail["task"]["ranEffort"].is_null(),
        "stale historical orchestrator session effort must not surface as ranEffort"
    );
    assert!(
        stale_detail["sessions"][0]["effort"].is_null(),
        "stale historical orchestrator session effort must not surface on session wire json"
    );
    // Mark earlier tasks completed so run_tick_once only evaluates the two pinned-effort tasks below.
    for tid in [&task_preset.id, &task_builtin.id, &task_stale.id] {
        set_status(
            &daemon.db,
            tid,
            TaskStatus::Completed,
            StatusExtra::default(),
            1_700_000_000_350,
        )
        .expect("mark completed");
    }

    // 4. Scheduler tick must refuse an explicit pinned effort on both custom and built-in orchestrators,
    //    and dispatch with effort=None when no effort is pinned.
    for (idx, model) in [
        "orchestrator:neon-high-orchestrator",
        "gemini-pro-orchestrator",
    ]
    .into_iter()
    .enumerate()
    {
        let t_bad = create_task(
            &daemon.db,
            TaskCreateInput {
                project_id: None,
                title: format!("Bad pinned effort {idx}"),
                constraints_json: json!({
                    "workerId": wid,
                    "adapterId": "antigravity-cli",
                    "model": model,
                    "effort": "medium"
                })
                .to_string(),
                ..Default::default()
            },
            1_700_000_000_400 + idx as i64,
        )
        .expect("create bad effort task");
        set_status(
            &daemon.db,
            &t_bad.id,
            TaskStatus::Ready,
            StatusExtra::default(),
            1_700_000_000_450 + idx as i64,
        )
        .expect("mark ready");
    }

    // Increase worker max_concurrent so both bad tasks are evaluated even without capacity holding one.
    daemon
        .db
        .write(|tx| {
            tx.execute("update workers set max_concurrent = 4 where id = ?", (&wid,))?;
            Ok(())
        })
        .expect("raise max_concurrent");
    let outcome = run_tick_once(&daemon.rpc_state).expect("run tick");
    assert_eq!(
        outcome.dispatched, 0,
        "orchestrator tasks with pinned effort must not dispatch, note: {}",
        outcome.note
    );
    assert!(
        outcome.held >= 2,
        "expected both orchestrator tasks with pinned effort to be held, got: {}",
        outcome.note
    );

    daemon.shutdown().await;
}
