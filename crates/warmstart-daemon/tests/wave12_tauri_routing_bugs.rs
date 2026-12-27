//! Wave 12 regression tests for Tauri/Rust daemon UI-routing bugs:
//! - resource.list returning active claims (preventing Project -> Settings blank-screen crash)
//! - task.create / task.update / task.setModel / task.setWorker supporting custom orchestrator presets
//!   (including renamed presets such as `orchestrator:carbon-high-orchestrator`) & discoveredModels
//! - git-described dev build version (`WARMSTART_APP_VERSION`)
//! - concurrent UI-route RPC contract smoke test across every screen (`task.page`, `project.flow`,
//!   `project.inspect`, `scratchpad.get`, `doctor.run`, `statistics.report`, `quality.queue`, etc.)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::{start_daemon, DaemonConfig};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-w12-{tag}-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo_costmodels_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels")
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

async fn rpc(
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
    resp.json::<Value>().await.expect("rpc json")
}

async fn rpc_ok(
    client: &reqwest::Client,
    port: u16,
    token: &str,
    method: &str,
    params: Option<Value>,
) -> Value {
    let val = rpc(client, port, token, method, params).await;
    assert_eq!(val["ok"], true, "expected ok for {method}, got: {val}");
    val["result"].clone()
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir repo");
    fs::write(dir.join("README.md"), "# Test Repo\n").expect("write README");
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@warmstart.local"][..],
        &["config", "user.name", "Warmstart Test"][..],
        &["add", "."][..],
        &["commit", "-m", "initial"][..],
    ] {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resource_list_includes_open_claims_for_project_settings() {
    let tmp = TempDir::new("claims");
    let repo = tmp.0.join("repo-claims");
    init_git_repo(&repo);

    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let proj = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "project.add",
        Some(json!({ "root": repo, "name": "ClaimsProject" })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    // Ensure workspace resource exists and insert one open claim + one released claim.
    let res_id = format!("workspace:{pid}");
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert or ignore into resources (id, project_id, kind, label, capacity, members_json, meta_json)
                 values (?, ?, 'pool', 'Workspace pool', 3, '[\"ws1\",\"ws2\",\"ws3\"]', '{}')",
                (&res_id, &pid),
            )?;
            tx.execute(
                "insert into resource_claims (id, resource_id, member, holder, amount, acquired_at, released_at)
                 values ('claim-open', ?, 'ws1', 'task-1679', 1, 1000, null)",
                (&res_id,),
            )?;
            tx.execute(
                "insert into resource_claims (id, resource_id, member, holder, amount, acquired_at, released_at)
                 values ('claim-closed', ?, 'ws2', 'task-old', 1, 900, 950)",
                (&res_id,),
            )?;
            Ok(())
        })
        .expect("seed resource claims");

    let list = rpc_ok(&client, daemon.port, &daemon.token, "resource.list", None).await;
    let items = list.as_array().expect("resource.list array");
    let pool = items
        .iter()
        .find(|r| r["resource"]["id"] == res_id)
        .expect("workspace resource entry");
    assert_eq!(pool["inUse"], 1);
    assert_eq!(pool["free"], 2);
    let claims = pool["claims"]
        .as_array()
        .expect("resource.list must include claims array");
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0]["id"], "claim-open");
    assert_eq!(claims[0]["resourceId"], res_id);
    assert_eq!(claims[0]["member"], "ws1");
    assert_eq!(claims[0]["holder"], "task-1679");
    assert_eq!(claims[0]["amount"], 1);
    assert!(claims[0]["releasedAt"].is_null());

    let _ = rpc_ok(&client, daemon.port, &daemon.token, "daemon.stop", None).await;
    daemon.wait_for_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_orchestrator_presets_and_discovered_models_work_across_task_rpcs() {
    let tmp = TempDir::new("presets");
    let repo = tmp.0.join("repo-presets");
    init_git_repo(&repo);
    let iso_agy = tmp.0.join("iso-agy");
    let iso_claude = tmp.0.join("iso-claude");
    fs::create_dir_all(&iso_agy).unwrap();
    fs::create_dir_all(&iso_claude).unwrap();

    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let proj = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "project.add",
        Some(json!({ "root": repo, "name": "PresetProject" })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    let agy_worker = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "worker.create",
        Some(json!({
            "adapterId": "antigravity-cli",
            "label": "Antigravity",
            "isolationRoot": iso_agy,
            "role": "worker",
        })),
    )
    .await;
    let agy_id = agy_worker["id"].as_str().unwrap().to_string();

    let claude_worker = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "worker.create",
        Some(json!({
            "adapterId": "claude-code",
            "label": "Claude",
            "isolationRoot": iso_claude,
            "role": "worker",
        })),
    )
    .await;
    let claude_id = claude_worker["id"].as_str().unwrap().to_string();

    // Configure renamed preset keeping its stable `orchestrator:carbon-high-orchestrator` id
    // (the exact real-world preset id from t1492) and inject a CLI-discovered model.
    let updated = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "worker.update",
        Some(json!({
            "id": agy_id,
            "orchestratorPresets": [{
                "id": "orchestrator:carbon-high-orchestrator",
                "label": "Neon XHigh Orchestrator",
                "plannerModel": "claude-opus-4-6-thinking",
                "plannerEffort": null,
                "executorModel": "claude-sonnet-4-6",
                "executorEffort": null
            }]
        })),
    )
    .await;
    assert_eq!(
        updated["orchestratorPresets"][0]["id"],
        "orchestrator:carbon-high-orchestrator"
    );

    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update workers set identity_json = ? where id = ?",
                (
                    r#"{"discoveredModels":[{"id":"gemini-4-neon","label":"Gemini 4 Neon","effortLevels":[]}]}"#,
                    &agy_id,
                ),
            )?;
            Ok(())
        })
        .expect("inject discovered model");

    // 1. model.options exposes renamed label while keeping id.
    let opts = rpc_ok(&client, daemon.port, &daemon.token, "model.options", None).await;
    let agy_opt = opts
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["adapterId"] == "antigravity-cli")
        .expect("antigravity model options");
    assert!(
        agy_opt["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "orchestrator:carbon-high-orchestrator"
                && m["label"] == "Neon XHigh Orchestrator")
    );
    assert!(
        agy_opt["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "gemini-4-neon")
    );

    // 2. task.create accepts custom orchestrator preset and discovered model.
    let created = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.create",
        Some(json!({
            "projectId": pid,
            "title": "Run Neon XHigh Orchestrator",
            "constraints": {
                "workerId": agy_id,
                "adapterId": "antigravity-cli",
                "model": "orchestrator:carbon-high-orchestrator"
            }
        })),
    )
    .await;
    let tid = created["id"].as_str().unwrap().to_string();
    assert_eq!(
        created["constraints"]["model"],
        "orchestrator:carbon-high-orchestrator"
    );

    let created_disc = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.create",
        Some(json!({
            "projectId": pid,
            "title": "Run Discovered Model",
            "constraints": {
                "workerId": agy_id,
                "model": "gemini-4-neon"
            }
        })),
    )
    .await;
    assert_eq!(created_disc["constraints"]["model"], "gemini-4-neon");

    // 3. Reject preset on an adapter without customOrchestrator or unknown preset id.
    let wrong_adapter = rpc(
        &client,
        daemon.port,
        &daemon.token,
        "task.create",
        Some(json!({
            "projectId": pid,
            "title": "Wrong adapter",
            "constraints": {
                "workerId": claude_id,
                "model": "orchestrator:carbon-high-orchestrator"
            }
        })),
    )
    .await;
    assert_eq!(wrong_adapter["ok"], false);

    let bogus = rpc(
        &client,
        daemon.port,
        &daemon.token,
        "task.create",
        Some(json!({
            "projectId": pid,
            "title": "Bogus preset",
            "constraints": {
                "workerId": agy_id,
                "model": "orchestrator:does-not-exist"
            }
        })),
    )
    .await;
    assert_eq!(bogus["ok"], false);

    // 4. task.setModel switches from claude sonnet (with effort) to orchestrator preset & clears stale effort.
    let task2 = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.create",
        Some(json!({
            "projectId": pid,
            "title": "Switch model to preset",
            "constraints": {
                "workerId": claude_id,
                "model": "claude-sonnet-5-5",
                "effort": "high"
            }
        })),
    )
    .await;
    let tid2 = task2["id"].as_str().unwrap().to_string();

    let reassigned = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.setWorker",
        Some(json!({
            "id": tid2,
            "workerId": agy_id,
            "model": "orchestrator:carbon-high-orchestrator"
        })),
    )
    .await;
    assert_eq!(
        reassigned["constraints"]["model"],
        "orchestrator:carbon-high-orchestrator"
    );
    assert!(reassigned["constraints"]["effort"].is_null());

    // 5. task.update preserves valid preset constraint.
    let edited = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.update",
        Some(json!({
            "id": tid,
            "constraints": {
                "workerId": agy_id,
                "adapterId": "antigravity-cli",
                "model": "orchestrator:carbon-high-orchestrator"
            }
        })),
    )
    .await;
    assert_eq!(
        edited["constraints"]["model"],
        "orchestrator:carbon-high-orchestrator"
    );

    let _ = rpc_ok(&client, daemon.port, &daemon.token, "daemon.stop", None).await;
    daemon.wait_for_shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_ui_route_rpcs_resolve_cleanly_and_dev_version_is_embedded() {
    let tmp = TempDir::new("routes");
    let repo_a = tmp.0.join("repo-a");
    let repo_b = tmp.0.join("repo-b");
    init_git_repo(&repo_a);
    init_git_repo(&repo_b);

    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // Verify embedded dev version matches WARMSTART_APP_VERSION (carried through /health).
    let health = client
        .get(format!("http://127.0.0.1:{}/health", daemon.port))
        .bearer_auth(&daemon.token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let health_ver = health["version"].as_str().unwrap_or("");
    assert!(!health_ver.is_empty());
    assert!(
        health_ver == env!("WARMSTART_APP_VERSION"),
        "expected health version '{}' to equal WARMSTART_APP_VERSION '{}'",
        health_ver,
        env!("WARMSTART_APP_VERSION")
    );

    let proj_a = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "project.add",
        Some(json!({ "root": repo_a, "name": "Alpha" })),
    )
    .await;
    let proj_b = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "project.add",
        Some(json!({ "root": repo_b, "name": "Beta" })),
    )
    .await;
    let pid_a = proj_a["id"].as_str().unwrap().to_string();
    let pid_b = proj_b["id"].as_str().unwrap().to_string();

    for i in 1..=15 {
        let _ = rpc_ok(
            &client,
            daemon.port,
            &daemon.token,
            "task.create",
            Some(json!({
                "projectId": if i % 2 == 0 { &pid_a } else { &pid_b },
                "title": format!("Route test task #{i}"),
            })),
        )
        .await;
    }

    // Exercise every screen/tab RPC concurrently so blocking dispatch_rpc paths are verified safe.
    let (
        page_a,
        page_b,
        list_all,
        flow_a,
        inspect_a,
        scratch_a,
        resources,
        fleet,
        model_opts,
        convos,
        doctor,
        stats,
        quality_q,
        ctrl_report,
        routing_dec,
        routing_models,
        routing_vel,
        settings,
        deliveries,
        remote_st,
        log_tail,
        log_files,
    ) = tokio::join!(
        rpc_ok(
            &client,
            daemon.port,
            &daemon.token,
            "task.page",
            Some(json!({ "projectId": pid_a, "views": [], "sort": "updated", "asc": false, "limit": 25, "offset": 0 })),
        ),
        rpc_ok(
            &client,
            daemon.port,
            &daemon.token,
            "task.page",
            Some(json!({ "projectId": pid_b, "views": [], "sort": "seq", "asc": true, "limit": 25, "offset": 0 })),
        ),
        rpc_ok(&client, daemon.port, &daemon.token, "task.list", Some(json!({}))),
        rpc_ok(&client, daemon.port, &daemon.token, "project.flow", Some(json!({ "projectId": pid_a }))),
        rpc_ok(&client, daemon.port, &daemon.token, "project.inspect", Some(json!({ "root": repo_a }))),
        rpc_ok(&client, daemon.port, &daemon.token, "scratchpad.get", Some(json!({ "projectId": pid_a }))),
        rpc_ok(&client, daemon.port, &daemon.token, "resource.list", None),
        rpc_ok(&client, daemon.port, &daemon.token, "fleet.list", None),
        rpc_ok(&client, daemon.port, &daemon.token, "model.options", None),
        rpc_ok(&client, daemon.port, &daemon.token, "conversation.list", Some(json!({ "projectId": pid_a }))),
        rpc_ok(&client, daemon.port, &daemon.token, "doctor.run", None),
        rpc_ok(&client, daemon.port, &daemon.token, "statistics.report", Some(json!({ "window": "recent" }))),
        rpc_ok(&client, daemon.port, &daemon.token, "quality.queue", Some(json!({ "filter": "none", "limit": 25, "offset": 0, "gradableOnly": false }))),
        rpc_ok(&client, daemon.port, &daemon.token, "controller.report", Some(json!({ "limit": 20, "offset": 0 }))),
        rpc_ok(&client, daemon.port, &daemon.token, "routing.decisions", Some(json!({ "limit": 20, "offset": 0 }))),
        rpc_ok(&client, daemon.port, &daemon.token, "routing.models", None),
        rpc_ok(&client, daemon.port, &daemon.token, "routing.velocity", None),
        rpc_ok(&client, daemon.port, &daemon.token, "settings.get", None),
        rpc_ok(&client, daemon.port, &daemon.token, "delivery.pending", None),
        rpc_ok(&client, daemon.port, &daemon.token, "remote.status", None),
        rpc_ok(&client, daemon.port, &daemon.token, "log.tail", Some(json!({ "limit": 50, "level": "debug" }))),
        rpc_ok(&client, daemon.port, &daemon.token, "log.files", None),
    );

    assert_eq!(page_a["total"], 7);
    assert_eq!(page_b["total"], 8);
    assert_eq!(list_all.as_array().unwrap().len(), 15);
    assert!(flow_a.is_array());
    assert_eq!(inspect_a["exists"], true);
    assert!(scratch_a.get("text").is_some());
    assert!(resources.is_array());
    assert!(fleet.is_array());
    assert!(model_opts.is_array());
    assert!(convos.is_array());
    assert!(doctor["daemon"]["version"].is_string());
    assert!(stats.is_object());
    assert!(quality_q.is_object());
    assert!(ctrl_report.is_object());
    assert!(routing_dec["decisions"].is_array());
    assert!(routing_models.is_object());
    assert!(routing_vel.is_object());
    assert!(settings.is_object());
    assert!(deliveries.is_array());
    assert!(remote_st.get("enabled").is_some());
    assert!(log_tail.is_array());
    assert!(log_files["files"].is_array());

    // Invalid task.page view returns structured ok: false error rather than hanging.
    let bad_view = rpc(
        &client,
        daemon.port,
        &daemon.token,
        "task.page",
        Some(json!({ "projectId": pid_a, "views": ["bogus_view"] })),
    )
    .await;
    assert_eq!(bad_view["ok"], false);

    let _ = rpc_ok(&client, daemon.port, &daemon.token, "daemon.stop", None).await;
    daemon.wait_for_shutdown().await;
}
