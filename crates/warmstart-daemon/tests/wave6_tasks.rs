//! Wave 6 integration tests covering all 30 extended `task.*` RPC handlers in `tasks_ext.rs`.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use tokio::sync::broadcast;
use uuid::Uuid;
use warmstart_daemon::{start_daemon, DaemonConfig, RunningDaemon};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-w6-{tag}-{}-{}",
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
        .unwrap()
        .as_millis() as i64
}

async fn start_test_daemon(tmp: &TempDir) -> RunningDaemon {
    start_daemon(DaemonConfig {
        data_dir: Some(tmp.0.clone()),
        port: 0,
        token: None,
        version: "0.3.18-w6".to_string(),
        cost_models_dirs: vec![repo_costmodels_dir()],
        agent_auth: None,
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

fn drain_events(rx: &mut broadcast::Receiver<std::sync::Arc<str>>) -> Vec<Value> {
    let mut out = Vec::new();
    while let Ok(raw) = rx.try_recv() {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            out.push(v);
        }
    }
    out
}

fn git_cmd(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("mkdir repo");
    std::fs::write(dir.join("README.md"), "hello\n").expect("write readme");
    git_cmd(dir, &["init", "-b", "main"]);
    git_cmd(dir, &["config", "user.email", "test@example.com"]);
    git_cmd(dir, &["config", "user.name", "Test"]);
    git_cmd(dir, &["add", "."]);
    git_cmd(dir, &["commit", "-m", "initial commit"]);
}

#[tokio::test]
async fn task_page_filtering_counts_sorting_and_search() {
    let tmp = TempDir::new("page");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let (port, tok) = (daemon.port, daemon.token.clone());

    let proj_dir = tmp.0.join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let proj = rpc_ok(
        &client,
        port,
        &tok,
        "project.add",
        Some(json!({ "root": proj_dir.to_string_lossy(), "name": "PageProj" })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    let t_ready = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Alpha feature", "projectId": pid, "branch": "warmstart/alpha" })),
    )
    .await;
    let t_paused = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Beta paused", "projectId": pid })),
    )
    .await;
    rpc_ok(
        &client,
        port,
        &tok,
        "task.cancel",
        Some(json!({ "id": t_paused["id"] })),
    )
    .await;
    let t_blocked = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Gamma waiting", "projectId": pid, "dependsOn": [t_ready["id"]] })),
    )
    .await;
    let t_done = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Delta done", "projectId": pid })),
    )
    .await;
    rpc_ok(
        &client,
        port,
        &tok,
        "task.resolve",
        Some(json!({ "id": t_done["id"] })),
    )
    .await;

    // Unfiltered counts stay accurate even when filtering by a single view.
    let page = rpc_ok(
        &client,
        port,
        &tok,
        "task.page",
        Some(json!({ "projectId": pid, "views": ["needs_you"], "sort": "seq", "asc": true })),
    )
    .await;
    assert_eq!(page["total"], 1);
    assert_eq!(page["tasks"][0]["id"], t_paused["id"]);
    assert_eq!(page["counts"]["active"], 1);
    assert_eq!(page["counts"]["needs_you"], 1);
    assert_eq!(page["counts"]["blocked"], 1);
    assert_eq!(page["counts"]["done"], 1);
    assert_eq!(page["counts"]["failed"], 0);

    // Search matches branch and t<seq>.
    let by_branch = rpc_ok(
        &client,
        port,
        &tok,
        "task.page",
        Some(json!({ "projectId": pid, "query": "warmstart/alpha" })),
    )
    .await;
    assert_eq!(by_branch["total"], 1);
    assert_eq!(by_branch["tasks"][0]["id"], t_ready["id"]);

    let by_seq = rpc_ok(
        &client,
        port,
        &tok,
        "task.page",
        Some(json!({ "projectId": pid, "query": format!("t{}", t_blocked["seq"]) })),
    )
    .await;
    assert_eq!(by_seq["total"], 1);
    assert_eq!(by_seq["tasks"][0]["id"], t_blocked["id"]);

    // Pagination + sort title ascending.
    let sliced = rpc_ok(
        &client,
        port,
        &tok,
        "task.page",
        Some(json!({ "projectId": pid, "sort": "title", "asc": true, "limit": 2, "offset": 1 })),
    )
    .await;
    assert_eq!(sliced["total"], 4);
    assert_eq!(sliced["tasks"].as_array().unwrap().len(), 2);
    assert_eq!(sliced["tasks"][0]["title"], "Beta paused");
    assert_eq!(sliced["tasks"][1]["title"], "Delta done");

    // Unknown view rejected.
    let bad = rpc(
        &client,
        port,
        &tok,
        "task.page",
        Some(json!({ "views": ["not_a_view"] })),
    )
    .await;
    assert_eq!(bad["ok"], false);

    daemon.shutdown().await;
}

#[tokio::test]
async fn task_took_uses_work_runs_and_excludes_human_waits() {
    let tmp = TempDir::new("took");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let (port, tok) = (daemon.port, daemon.token.clone());
    let base = now_ms() - 60_000;
    let mut ids = Vec::new();
    for title in ["Long", "Short", "Untimed", "Live"] {
        let task = rpc_ok(
            &client,
            port,
            &tok,
            "task.create",
            Some(json!({ "title": title, "notBefore": base + 3_600_000 })),
        )
        .await;
        ids.push(task["id"].as_str().unwrap().to_owned());
    }
    let [long, short, untimed, live] = ids.as_slice() else {
        unreachable!()
    };
    daemon.db.write(|tx| {
        for (run, task, start, end, kind) in [
            ("long-1", long, 0, Some(10_000), "work"),
            ("long-2", long, 18_000, Some(22_000), "work"),
            ("long-review", long, 23_000, Some(50_000), "quality_review"),
            ("short-1", short, 0, Some(5_000), "work"),
            ("live-1", live, 25_000, None, "work"),
        ] {
            tx.execute(
                "insert into runs (id, task_id, worker_id, started_at, ended_at, kind)
                 values (?, ?, 'test-worker', ?, ?, ?)",
                (run, task, base + start, end.map(|end| base + end), kind),
            )?;
        }
        tx.execute(
            "insert into questions
                (id, session_id, run_id, task_id, origin, kind, question, asked_at, answered_at, parked_at)
             values ('answered', 'session', 'long-1', ?, 'agent', 'text', 'Question', ?, ?, ?),
                    ('pending', 'session', 'live-1', ?, 'agent', 'text', 'Question', ?, null, null)",
            (long, base + 2_000, base + 9_000, base + 5_000, live, base + 28_000),
        )?;
        tx.execute(
            "insert into approvals
                (id, session_id, run_id, task_id, origin, tool, summary, policy_result,
                 asked_at, answered_at, escalate_after_ms)
             values ('approval', 'session', 'long-1', ?, 'agent', 'test', 'Approval', 'ask', ?, ?, 0)",
            (long, base + 4_000, base + 6_000),
        )?;
        Ok(())
    }).unwrap();

    let list = rpc_ok(&client, port, &tok, "task.list", None).await;
    let items = list.as_array().unwrap();
    assert_eq!(items.len(), 4);
    assert_eq!(items[0]["activeMs"], 10_000);
    assert_eq!(items[0]["activeSince"], Value::Null);
    assert_eq!(items[0]["lastRunEndedAt"], base + 22_000);
    assert_eq!(items[2]["firstRunAt"], Value::Null);
    assert_eq!(items[3]["activeMs"], 3_000);
    assert_eq!(items[3]["activeSince"], Value::Null);

    let detail = rpc_ok(&client, port, &tok, "task.get", Some(json!({ "id": long }))).await;
    assert_eq!(detail["task"]["activeMs"], 10_000);
    let runs = detail["runs"].as_array().unwrap();
    let first_run = runs.iter().find(|run| run["id"] == "long-1").unwrap();
    assert_eq!(first_run["blockedMs"], 4_000);

    for (asc, expected) in [(true, [live, short, long]), (false, [long, short, live])] {
        let page = rpc_ok(
            &client,
            port,
            &tok,
            "task.page",
            Some(json!({ "sort": "took", "asc": asc, "limit": 3 })),
        )
        .await;
        let sorted_ids: Vec<_> = page["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|task| task["id"].as_str().unwrap())
            .collect();
        assert_eq!(sorted_ids, expected.map(String::as_str));
    }
    let last = rpc_ok(
        &client,
        port,
        &tok,
        "task.page",
        Some(json!({ "sort": "took", "asc": true, "offset": 3 })),
    )
    .await;
    assert_eq!(last["tasks"][0]["id"], untimed.as_str());

    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update questions set answered_at = ? where id = 'pending'",
                (base + 35_000,),
            )?;
            Ok(())
        })
        .unwrap();
    let detail = rpc_ok(&client, port, &tok, "task.get", Some(json!({ "id": live }))).await;
    assert_eq!(detail["task"]["activeMs"], 0);
    assert_eq!(detail["task"]["activeSince"], base + 32_000);
    assert_eq!(detail["runs"][0]["blockedMs"], 7_000);

    daemon.shutdown().await;
}

#[tokio::test]
async fn task_page_status_sort_order() {
    let tmp = TempDir::new("status_sort");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let (port, tok) = (daemon.port, daemon.token.clone());

    let proj_dir = tmp.0.join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let proj = rpc_ok(
        &client,
        port,
        &tok,
        "project.add",
        Some(json!({ "root": proj_dir.to_string_lossy(), "name": "SortProj" })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    let descending = [
        "running",
        "assigned",
        "landing_queued",
        "cancelling",
        "ready",
        "awaiting_human",
        "paused_user",
        "paused_quota",
        "blocked",
        "scheduled",
        "failed",
        "cancelled",
        "completed",
    ];
    let create_order = [
        "completed",
        "blocked",
        "running",
        "paused_quota",
        "cancelled",
        "awaiting_human",
        "scheduled",
        "failed",
        "paused_user",
        "ready",
        "cancelling",
        "landing_queued",
        "assigned",
        "running",
    ];

    let mut running_seqs = Vec::new();
    for (idx, status) in create_order.iter().enumerate() {
        let created = rpc_ok(
            &client,
            port,
            &tok,
            "task.create",
            Some(json!({ "title": format!("status-{status}-{idx}"), "projectId": pid })),
        )
        .await;
        let tid = created["id"].as_str().unwrap().to_string();
        if *status == "running" {
            running_seqs.push(created["seq"].as_i64().unwrap());
        }
        daemon
            .db
            .write(|tx| {
                tx.execute("update tasks set status = ? where id = ?", (*status, &tid))?;
                Ok(())
            })
            .unwrap();
    }
    running_seqs.sort_unstable();

    let desc_page = rpc_ok(
        &client,
        port,
        &tok,
        "task.page",
        Some(json!({ "projectId": pid, "sort": "status", "asc": false, "limit": 50 })),
    )
    .await;
    let desc_items = desc_page["tasks"].as_array().unwrap();
    let desc_statuses: Vec<&str> = desc_items
        .iter()
        .map(|t| t["status"].as_str().unwrap())
        .collect();
    let mut expected_desc = vec!["running"];
    expected_desc.extend_from_slice(&descending);
    assert_eq!(desc_statuses, expected_desc);
    assert_eq!(desc_items[0]["seq"].as_i64().unwrap(), running_seqs[1]);
    assert_eq!(desc_items[1]["seq"].as_i64().unwrap(), running_seqs[0]);

    let asc_page = rpc_ok(
        &client,
        port,
        &tok,
        "task.page",
        Some(json!({ "projectId": pid, "sort": "status", "asc": true, "limit": 50 })),
    )
    .await;
    let asc_items = asc_page["tasks"].as_array().unwrap();
    let asc_statuses: Vec<&str> = asc_items
        .iter()
        .map(|t| t["status"].as_str().unwrap())
        .collect();
    let mut expected_asc: Vec<&str> = descending.iter().rev().copied().collect();
    expected_asc.push("running");
    assert_eq!(asc_statuses, expected_asc);
    assert_eq!(
        asc_items[asc_items.len() - 2]["seq"].as_i64().unwrap(),
        running_seqs[0]
    );
    assert_eq!(
        asc_items[asc_items.len() - 1]["seq"].as_i64().unwrap(),
        running_seqs[1]
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn task_lifecycle_controls_and_dependency_dag() {
    let tmp = TempDir::new("lifecycle");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let (port, tok) = (daemon.port, daemon.token.clone());
    let mut events_rx = daemon.rpc_state.events_tx.subscribe();

    let t1 = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Prereq" })),
    )
    .await;
    let t1_id = t1["id"].as_str().unwrap().to_string();

    let t2 = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Follower" })),
    )
    .await;
    let t2_id = t2["id"].as_str().unwrap().to_string();

    // Soft-delete then restore re-admits cleanly.
    rpc_ok(&client, port, &tok, "task.delete", Some(json!({ "id": t2_id }))).await;
    let _ = drain_events(&mut events_rx);
    let restored = rpc_ok(&client, port, &tok, "task.restore", Some(json!({ "id": t2_id }))).await;
    assert!(restored["deletedAt"].is_null());
    assert_eq!(restored["status"], "ready");
    assert!(drain_events(&mut events_rx)
        .iter()
        .any(|e| e["type"] == "task.changed" && e["task"]["id"] == t2_id));

    // addDependency blocks t2; self-edge & cycle are rejected.
    let added = rpc_ok(
        &client,
        port,
        &tok,
        "task.addDependency",
        Some(json!({ "id": t2_id, "dependsOn": t1_id })),
    )
    .await;
    assert_eq!(added["task"]["status"], "blocked");
    assert_eq!(added["dependencies"].as_array().unwrap().len(), 1);

    let self_err = rpc(
        &client,
        port,
        &tok,
        "task.addDependency",
        Some(json!({ "id": t1_id, "dependsOn": t1_id })),
    )
    .await;
    assert_eq!(self_err["ok"], false);

    let cycle_err = rpc(
        &client,
        port,
        &tok,
        "task.addDependency",
        Some(json!({ "id": t1_id, "dependsOn": t2_id })),
    )
    .await;
    assert_eq!(cycle_err["ok"], false);
    assert!(cycle_err["error"]["message"]
        .as_str()
        .unwrap()
        .contains("cycle"));

    // startNow on scheduled task promotes to ready; on blocked scheduled task keeps blocked without clock.
    let future = now_ms() + 3_600_000;
    let sched = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Future work", "notBefore": future })),
    )
    .await;
    assert_eq!(sched["status"], "scheduled");
    let started = rpc_ok(
        &client,
        port,
        &tok,
        "task.startNow",
        Some(json!({ "id": sched["id"] })),
    )
    .await;
    assert_eq!(started["status"], "ready");
    assert!(started["notBefore"].is_null());

    rpc_ok(
        &client,
        port,
        &tok,
        "task.update",
        Some(json!({ "id": t2_id, "notBefore": future })),
    )
    .await;
    let still_blocked = rpc_ok(
        &client,
        port,
        &tok,
        "task.startNow",
        Some(json!({ "id": t2_id })),
    )
    .await;
    assert_eq!(still_blocked["status"], "blocked");
    assert!(still_blocked["notBefore"].is_null());

    // removeDependency unblocks t2 via admit().
    let removed = rpc_ok(
        &client,
        port,
        &tok,
        "task.removeDependency",
        Some(json!({ "id": t2_id, "dependsOn": t1_id })),
    )
    .await;
    assert_eq!(removed["task"]["status"], "ready");
    assert!(removed["dependencies"].as_array().unwrap().is_empty());

    // overrideQuota: grant + resume from paused_quota, withdraw, and live preemption validation.
    let t_q = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Quota held", "status": "paused_quota" })),
    )
    .await;
    let t_q_id = t_q["id"].as_str().unwrap().to_string();
    let granted = rpc_ok(
        &client,
        port,
        &tok,
        "task.overrideQuota",
        Some(json!({ "id": t_q_id })),
    )
    .await;
    assert_eq!(granted["applies"], true);
    assert_eq!(granted["task"]["status"], "ready");
    assert!(granted["until"].as_i64().unwrap() > now_ms());

    let withdrawn = rpc_ok(
        &client,
        port,
        &tok,
        "task.overrideQuota",
        Some(json!({ "id": t_q_id, "until": null })),
    )
    .await;
    assert_eq!(withdrawn["applies"], false);
    assert!(withdrawn["until"].is_null());

    // Live preemption decision update & compact refusal when canCompact=false.
    let mut row = daemon.db.get_task(&t_q_id).unwrap().unwrap();
    row.status = "running".to_string();
    row.quota_preempt_json = Some(
        json!({ "action": "handoff", "canCompact": false, "resumeAt": now_ms() + 60_000 })
            .to_string(),
    );
    daemon.db.update_task(&row).unwrap();
    let bad_compact = rpc(
        &client,
        port,
        &tok,
        "task.overrideQuota",
        Some(json!({ "id": t_q_id, "preemptionAction": "compact" })),
    )
    .await;
    assert_eq!(bad_compact["ok"], false);
    let ok_handoff = rpc_ok(
        &client,
        port,
        &tok,
        "task.overrideQuota",
        Some(json!({ "id": t_q_id, "preemptionAction": "handoff", "reassignWorkerId": null })),
    )
    .await;
    assert_eq!(ok_handoff["applies"], true);

    daemon.shutdown().await;
}

#[tokio::test]
async fn task_preference_setters_and_validation() {
    let tmp = TempDir::new("prefs");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let (port, tok) = (daemon.port, daemon.token.clone());

    let proj_dir = tmp.0.join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let proj = rpc_ok(
        &client,
        port,
        &tok,
        "project.add",
        Some(json!({ "root": proj_dir.to_string_lossy(), "name": "PrefProj" })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    let w_claude = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({ "adapterId": "claude-code", "label": "C1", "enabled": false })),
    )
    .await;
    let w_codex = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({ "adapterId": "codex-cli", "label": "X1", "enabled": false })),
    )
    .await;
    let w_retired = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({ "adapterId": "claude-code", "label": "Old", "enabled": false })),
    )
    .await;
    rpc_ok(
        &client,
        port,
        &tok,
        "worker.retire",
        Some(json!({ "id": w_retired["id"] })),
    )
    .await;

    let t = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Configure me", "projectId": pid })),
    )
    .await;
    let tid = t["id"].as_str().unwrap().to_string();

    let p = rpc_ok(
        &client,
        port,
        &tok,
        "task.setPriority",
        Some(json!({ "id": tid, "priority": "P0" })),
    )
    .await;
    assert_eq!(p["priority"], "P0");
    assert_eq!(
        rpc(&client, port, &tok, "task.setPriority", Some(json!({ "id": tid, "priority": "P9" }))).await["ok"],
        false
    );

    let ss = rpc_ok(
        &client,
        port,
        &tok,
        "task.setSessionSharing",
        Some(json!({ "id": tid, "sessionSharing": "on" })),
    )
    .await;
    assert_eq!(ss["sessionSharing"], "on");

    let ac = rpc_ok(
        &client,
        port,
        &tok,
        "task.setAutoCompact",
        Some(json!({ "id": tid, "autoCompact": "off" })),
    )
    .await;
    assert_eq!(ac["autoCompact"], "off");

    let ex = rpc_ok(
        &client,
        port,
        &tok,
        "task.setStatsExcluded",
        Some(json!({ "id": tid, "excluded": true })),
    )
    .await;
    assert_eq!(ex["excludedFromStats"], true);

    let cm = rpc_ok(
        &client,
        port,
        &tok,
        "task.setCompletionMode",
        Some(json!({ "id": tid, "completionMode": "checkpointed" })),
    )
    .await;
    assert_eq!(cm["completionMode"], "checkpointed");

    // setObjective: preset, custom normalized, inherit, invalid.
    let obj_preset = rpc_ok(
        &client,
        port,
        &tok,
        "task.setObjective",
        Some(json!({ "id": tid, "objective": "economy" })),
    )
    .await;
    assert!((obj_preset["objective"]["cost"].as_f64().unwrap() - 0.7).abs() < 0.01);

    let obj_custom = rpc_ok(
        &client,
        port,
        &tok,
        "task.setObjective",
        Some(json!({ "id": tid, "objective": { "cost": 2.0, "velocity": 1.0, "quality": 1.0 } })),
    )
    .await;
    assert!((obj_custom["objective"]["cost"].as_f64().unwrap() - 0.5).abs() < 0.01);

    let obj_inherit = rpc_ok(
        &client,
        port,
        &tok,
        "task.setObjective",
        Some(json!({ "id": tid, "objective": "inherit" })),
    )
    .await;
    assert_eq!(obj_inherit["objective"], "inherit");
    assert_eq!(
        rpc(&client, port, &tok, "task.setObjective", Some(json!({ "id": tid, "objective": { "cost": 0, "velocity": 0, "quality": 0 } }))).await["ok"],
        false
    );

    // setWorker & setModel (including adapter switch, auto, inherit, retired refusal, bad model refusal).
    assert_eq!(
        rpc(&client, port, &tok, "task.setWorker", Some(json!({ "id": tid, "workerId": w_retired["id"] }))).await["ok"],
        false
    );
    let assigned = rpc_ok(
        &client,
        port,
        &tok,
        "task.setWorker",
        Some(json!({ "id": tid, "workerId": w_claude["id"], "model": "claude-sonnet-5-5" })),
    )
    .await;
    assert_eq!(assigned["constraints"]["workerId"], w_claude["id"]);
    assert_eq!(assigned["constraints"]["model"], "claude-sonnet-5-5");

    assert_eq!(
        rpc(&client, port, &tok, "task.setModel", Some(json!({ "id": tid, "model": "not-a-real-model", "effort": null }))).await["ok"],
        false
    );
    let auto_model = rpc_ok(
        &client,
        port,
        &tok,
        "task.setModel",
        Some(json!({ "id": tid, "model": "__auto__", "effort": null, "modelTags": ["tier:high"] })),
    )
    .await;
    assert_eq!(auto_model["constraints"]["modelPolicy"], "auto");
    assert_eq!(auto_model["constraints"]["modelTags"][0], "tier:high");

    // Switching worker to another adapter drops incompatible model pin.
    let switched = rpc_ok(
        &client,
        port,
        &tok,
        "task.setWorker",
        Some(json!({ "id": tid, "workerId": w_codex["id"] })),
    )
    .await;
    assert_eq!(switched["constraints"]["adapterId"], "codex-cli");
    assert!(switched["constraints"].get("model").is_none());

    let cleared = rpc_ok(
        &client,
        port,
        &tok,
        "task.setWorker",
        Some(json!({ "id": tid, "workerId": null })),
    )
    .await;
    assert!(cleared["constraints"].get("workerId").is_none());
    assert!(cleared["assigneeHint"].is_null());

    // setFinishPolicy & setWorkspaceMode trunk+pull-request conflict + post-run refusal.
    let fp = rpc_ok(
        &client,
        port,
        &tok,
        "task.setFinishPolicy",
        Some(json!({ "id": tid, "finishPolicy": "pull-request" })),
    )
    .await;
    assert_eq!(fp["task"]["finishPolicy"], "pull-request");
    assert_eq!(fp["landed"], false);

    let trunk_conflict = rpc(
        &client,
        port,
        &tok,
        "task.setWorkspaceMode",
        Some(json!({ "id": tid, "workspaceMode": "trunk" })),
    )
    .await;
    assert_eq!(trunk_conflict["ok"], false);

    rpc_ok(
        &client,
        port,
        &tok,
        "task.setFinishPolicy",
        Some(json!({ "id": tid, "finishPolicy": "commit-only" })),
    )
    .await;
    let wm_ok = rpc_ok(
        &client,
        port,
        &tok,
        "task.setWorkspaceMode",
        Some(json!({ "id": tid, "workspaceMode": "trunk" })),
    )
    .await;
    assert_eq!(wm_ok["workspaceMode"], "trunk");

    let fp_conflict = rpc(
        &client,
        port,
        &tok,
        "task.setFinishPolicy",
        Some(json!({ "id": tid, "finishPolicy": "pull-request" })),
    )
    .await;
    assert_eq!(fp_conflict["ok"], false);

    // After a run exists, setWorkspaceMode is refused.
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into runs (id, task_id, worker_id, started_at) values (?, ?, ?, ?)",
                ("run-w6-1", &tid, w_claude["id"].as_str().unwrap(), now_ms()),
            )?;
            Ok(())
        })
        .unwrap();
    let post_run = rpc(
        &client,
        port,
        &tok,
        "task.setWorkspaceMode",
        Some(json!({ "id": tid, "workspaceMode": "worktree" })),
    )
    .await;
    assert_eq!(post_run["ok"], false);

    daemon.shutdown().await;
}

#[tokio::test]
async fn task_vcs_pending_commit_diff_land_upstream_and_resolutions() {
    let tmp = TempDir::new("vcs");
    let repo_dir = tmp.0.join("repo");
    init_git_repo(&repo_dir);

    // Add GitHub-shaped origin & upstream remotes + local upstream/main ref (no network needed).
    git_cmd(
        &repo_dir,
        &["remote", "add", "origin", "https://github.com/my-fork/sample.git"],
    );
    git_cmd(
        &repo_dir,
        &["remote", "add", "upstream", "https://github.com/org/sample.git"],
    );
    let main_sha = git_cmd(&repo_dir, &["rev-parse", "HEAD"]);
    git_cmd(
        &repo_dir,
        &["update-ref", "refs/remotes/upstream/main", &main_sha],
    );

    // Create a feature branch with one commit, then switch trunk back to main.
    git_cmd(&repo_dir, &["checkout", "-b", "warmstart/t1-feat"]);
    std::fs::write(repo_dir.join("feat.txt"), "line 1\nline 2\n").unwrap();
    git_cmd(&repo_dir, &["add", "feat.txt"]);
    git_cmd(&repo_dir, &["commit", "-m", "add feature"]);
    let feat_sha = git_cmd(&repo_dir, &["rev-parse", "HEAD"]);
    git_cmd(&repo_dir, &["checkout", "main"]);

    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let (port, tok) = (daemon.port, daemon.token.clone());

    let proj = rpc_ok(
        &client,
        port,
        &tok,
        "project.add",
        Some(json!({ "root": repo_dir.to_string_lossy(), "name": "VcsProj" })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    // Configure upstreamRemote in project config_json.
    let mut proj_row = daemon.db.get_project(&pid).unwrap().unwrap();
    proj_row.config_json = json!({
        "landing": { "upstreamRemote": "upstream", "target": "main", "repoTrust": "external" }
    })
    .to_string();
    daemon.db.update_project(&proj_row).unwrap();

    let t = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({
            "title": "Feature task",
            "projectId": pid,
            "branch": "warmstart/t1-feat",
            "finishPolicy": "commit-and-merge"
        })),
    )
    .await;
    let tid = t["id"].as_str().unwrap().to_string();

    let dep = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "After land", "projectId": pid, "dependsOn": [tid] })),
    )
    .await;
    let dep_id = dep["id"].as_str().unwrap().to_string();
    assert_eq!(dep["status"], "blocked");

    // pendingWork shows unlanded commit on feature branch.
    let pw = rpc_ok(
        &client,
        port,
        &tok,
        "task.pendingWork",
        Some(json!({ "id": tid })),
    )
    .await;
    assert_eq!(pw["supported"], true);
    assert_eq!(pw["unlandedCommits"], 1);
    assert_eq!(pw["hasDiff"], false);

    // commitConversation refuses when nothing uncommitted and commits already exist.
    let cc_refused = rpc_ok(
        &client,
        port,
        &tok,
        "task.commitConversation",
        Some(json!({ "id": tid, "finishPolicy": "commit-only" })),
    )
    .await;
    assert_eq!(cc_refused["ok"], false);

    // upstreamPreview works cleanly against local refs/remotes/upstream/main.
    let preview = rpc_ok(
        &client,
        port,
        &tok,
        "task.upstreamPreview",
        Some(json!({ "id": tid })),
    )
    .await;
    assert_eq!(preview["upstream"], "org/sample");
    assert_eq!(preview["base"], "main");
    assert_eq!(preview["baseSha"], main_sha);
    assert_eq!(preview["commits"][0]["sha"], feat_sha);
    assert_eq!(preview["trust"]["status"], "external");

    // proposeUpstream MUST refuse unconfirmed PR on non-maintained repository (`origin_refusal`).
    let refused = rpc(
        &client,
        port,
        &tok,
        "task.proposeUpstream",
        Some(json!({
            "id": tid,
            "baseSha": main_sha,
            "commits": [feat_sha],
            "title": "add feature",
            "body": ""
        })),
    )
    .await;
    assert_eq!(refused["ok"], false);
    assert!(refused["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Explicit confirmation is required"));

    // Confirmed call with stale baseSha is refused cleanly.
    let stale = rpc(
        &client,
        port,
        &tok,
        "task.proposeUpstream",
        Some(json!({
            "id": tid,
            "baseSha": "0000000000000000000000000000000000000000",
            "commits": [feat_sha],
            "title": "add feature",
            "body": "",
            "confirmed": true
        })),
    )
    .await;
    assert_eq!(stale["ok"], false);
    assert!(stale["error"]["message"]
        .as_str()
        .unwrap()
        .contains("changed since you looked"));

    // task.land merges feature branch cleanly, records task_commits, completes task, and admits dependent.
    let landed = rpc_ok(&client, port, &tok, "task.land", Some(json!({ "id": tid }))).await;
    assert_eq!(landed["landed"], true);
    assert_eq!(landed["task"]["status"], "completed");
    let dep_after = rpc_ok(&client, port, &tok, "task.get", Some(json!({ "id": dep_id }))).await;
    assert_eq!(dep_after["task"]["status"], "ready");

    // commitDiff / commitFile succeed for recorded commit and refuse non-member SHA/path.
    let cd = rpc_ok(
        &client,
        port,
        &tok,
        "task.commitDiff",
        Some(json!({ "id": tid, "sha": feat_sha })),
    )
    .await;
    assert_eq!(cd["ok"], true);
    assert_eq!(cd["from"], "commit");
    assert_eq!(cd["files"][0]["path"], "feat.txt");
    assert_eq!(cd["insertions"], 2);

    let cf = rpc_ok(
        &client,
        port,
        &tok,
        "task.commitFile",
        Some(json!({ "id": tid, "sha": feat_sha, "path": "feat.txt" })),
    )
    .await;
    assert_eq!(cf["ok"], true);
    assert!(cf["patch"].as_str().unwrap().contains("+line 1"));

    let bad_sha = rpc_ok(
        &client,
        port,
        &tok,
        "task.commitDiff",
        Some(json!({ "id": tid, "sha": main_sha })),
    )
    .await;
    assert_eq!(bad_sha["ok"], false);

    let bad_path = rpc_ok(
        &client,
        port,
        &tok,
        "task.commitFile",
        Some(json!({ "id": tid, "sha": feat_sha, "path": "README.md" })),
    )
    .await;
    assert_eq!(bad_path["ok"], false);

    // Dirty tree check + commitConversation happy path.
    std::fs::write(repo_dir.join("notes.md"), "draft notes\n").unwrap();
    let t_conv = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Conv task", "projectId": pid, "kind": "conversation", "workspaceMode": "trunk" })),
    )
    .await;
    let t_conv_id = t_conv["id"].as_str().unwrap().to_string();
    let pw_dirty = rpc_ok(
        &client,
        port,
        &tok,
        "task.pendingWork",
        Some(json!({ "id": t_conv_id })),
    )
    .await;
    assert_eq!(pw_dirty["hasDiff"], true);
    assert_eq!(pw_dirty["untrackedFiles"], 1);
    assert_eq!(pw_dirty["uncommittedArtifacts"][0], "notes.md");

    let cc_ok = rpc_ok(
        &client,
        port,
        &tok,
        "task.commitConversation",
        Some(json!({ "id": t_conv_id, "finishPolicy": "commit-only" })),
    )
    .await;
    assert_eq!(cc_ok["ok"], true);

    // resolveConflict, resolveChecks, resolveCommit, resolveRetry.
    let t_res = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Fix landing", "projectId": pid, "branch": "warmstart/t-fix" })),
    )
    .await;
    let tr_id = t_res["id"].as_str().unwrap().to_string();
    let r_conf = rpc_ok(
        &client,
        port,
        &tok,
        "task.resolveConflict",
        Some(json!({ "id": tr_id })),
    )
    .await;
    assert_eq!(r_conf["started"], true);

    let r_chk = rpc_ok(
        &client,
        port,
        &tok,
        "task.resolveChecks",
        Some(json!({ "id": tr_id })),
    )
    .await;
    assert_eq!(r_chk["started"], true);

    let r_com = rpc_ok(
        &client,
        port,
        &tok,
        "task.resolveCommit",
        Some(json!({ "id": tr_id })),
    )
    .await;
    assert_eq!(r_com["started"], true);

    // Unclassifiable failure refuses automatic resolveRetry.
    let mut row = daemon.db.get_task(&tr_id).unwrap().unwrap();
    row.status = "awaiting_human".to_string();
    row.hold_reason = Some("mystery issue".to_string());
    daemon.db.update_task(&row).unwrap();
    let r_none = rpc_ok(
        &client,
        port,
        &tok,
        "task.resolveRetry",
        Some(json!({ "id": tr_id })),
    )
    .await;
    assert_eq!(r_none["started"], false);

    // Conflict holdReason triggers resolveRetry and keeps evidence across worker reassignment.
    let w = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({ "adapterId": "claude-code", "label": "RetryW", "enabled": false })),
    )
    .await;
    row.hold_reason = Some("rebase conflict on README.md".to_string());
    daemon.db.update_task(&row).unwrap();
    let r_retry = rpc_ok(
        &client,
        port,
        &tok,
        "task.resolveRetry",
        Some(json!({ "id": tr_id, "workerId": w["id"] })),
    )
    .await;
    assert_eq!(r_retry["started"], true);
    assert_eq!(r_retry["task"]["constraints"]["workerId"], w["id"]);

    daemon.shutdown().await;
}

#[tokio::test]
async fn task_debate_state_and_estimate_preview() {
    let tmp = TempDir::new("debate");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let (port, tok) = (daemon.port, daemon.token.clone());

    let w1 = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({ "adapterId": "claude-code", "label": "Seat1", "enabled": false })),
    )
    .await;
    let w2 = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({ "adapterId": "codex-cli", "label": "Seat2", "enabled": false })),
    )
    .await;

    // Validation refusals.
    let too_few = rpc_ok(
        &client,
        port,
        &tok,
        "task.debate",
        Some(json!({
            "title": "Solo",
            "seats": [{ "workerId": w1["id"] }],
            "rounds": 2,
            "exchange": "full"
        })),
    )
    .await;
    assert_eq!(too_few["ok"], false);

    let bad_rounds = rpc_ok(
        &client,
        port,
        &tok,
        "task.debate",
        Some(json!({
            "title": "Too many rounds",
            "seats": [{ "workerId": w1["id"] }, { "workerId": w2["id"] }],
            "rounds": 9,
            "exchange": "full"
        })),
    )
    .await;
    assert_eq!(bad_rounds["ok"], false);

    // Valid debate creation.
    let created = rpc_ok(
        &client,
        port,
        &tok,
        "task.debate",
        Some(json!({
            "title": "Choose storage engine",
            "prompt": "Compare SQLite WAL vs alternatives",
            "seats": [
                { "workerId": w1["id"], "model": "claude-sonnet-5-5" },
                { "workerId": w2["id"] }
            ],
            "rounds": 2,
            "exchange": "digest"
        })),
    )
    .await;
    assert_eq!(created["ok"], true);
    assert_eq!(created["task"]["kind"], "debate");
    assert_eq!(created["task"]["status"], "blocked");
    assert_eq!(created["seatSeqs"].as_array().unwrap().len(), 2);

    let debate_id = created["task"]["id"].as_str().unwrap().to_string();
    let state = rpc_ok(
        &client,
        port,
        &tok,
        "task.debateState",
        Some(json!({ "id": debate_id })),
    )
    .await;
    assert_eq!(state["debate"]["rounds"], 2);
    assert_eq!(state["debate"]["exchange"], "digest");
    assert_eq!(state["seats"].as_array().unwrap().len(), 2);

    // Non-debate task returns null debateState.
    let plain = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Ordinary task" })),
    )
    .await;
    let plain_state = rpc_ok(
        &client,
        port,
        &tok,
        "task.debateState",
        Some(json!({ "id": plain["id"] })),
    )
    .await;
    assert!(plain_state.is_null());

    // estimatePreview single + debate (with adapterSpread = 2).
    let single_est = rpc_ok(
        &client,
        port,
        &tok,
        "task.estimatePreview",
        Some(json!({ "title": "Simple change", "kind": "work" })),
    )
    .await;
    assert!(single_est["totalTokens"].as_i64().unwrap() > 0);
    assert!(single_est["totalUsd"].is_null());
    assert_eq!(single_est["usdConfidence"], "none");

    let debate_est = rpc_ok(
        &client,
        port,
        &tok,
        "task.estimatePreview",
        Some(json!({
            "title": "Architecture debate",
            "seats": [
                { "workerId": w1["id"], "model": "claude-sonnet-5-5" },
                { "workerId": w2["id"] }
            ],
            "rounds": 2
        })),
    )
    .await;
    assert_eq!(debate_est["adapterSpread"], 2);
    assert_eq!(debate_est["multiple"], 6.0);

    daemon.shutdown().await;
}

#[tokio::test]
async fn task_page_and_get_surface_live_activity_without_bumping_updated_at() {
    let tmp = TempDir::new("live-activity");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let (port, tok) = (daemon.port, daemon.token.clone());

    let proj_dir = tmp.0.join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let proj = rpc_ok(
        &client,
        port,
        &tok,
        "project.add",
        Some(json!({ "root": proj_dir.to_string_lossy(), "name": "LiveActProj" })),
    )
    .await;
    let pid = proj["id"].as_str().unwrap().to_string();

    let t_run = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Running task", "projectId": pid })),
    )
    .await;
    let t_mid = rpc_ok(
        &client,
        port,
        &tok,
        "task.create",
        Some(json!({ "title": "Mid task", "projectId": pid })),
    )
    .await;
    let run_id = t_run["id"].as_str().unwrap().to_string();
    let mid_id = t_mid["id"].as_str().unwrap().to_string();

    let base = 1_700_000_000_000_i64;
    let mid_ts = base + 60_000;
    let act_ts = base + 120_000;

    daemon
        .db
        .write(|conn| {
            conn.execute(
                "update tasks set status = 'running', updated_at = ? where id = ?",
                (base, &run_id),
            )?;
            conn.execute(
                "update tasks set status = 'ready', updated_at = ? where id = ?",
                (mid_ts, &mid_id),
            )?;
            Ok(())
        })
        .unwrap();

    // Without live activity, mid_task (newer updated_at) sorts ahead of running task.
    let before = rpc_ok(
        &client,
        port,
        &tok,
        "task.page",
        Some(json!({ "projectId": pid, "sort": "updated", "asc": false })),
    )
    .await;
    let before_ids: Vec<&str> = before["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(before_ids, vec![mid_id.as_str(), run_id.as_str()]);
    assert!(before["tasks"][1]["lastActivityAt"].is_null());

    // Record live peephole step on the running task without mutating SQLite updated_at.
    daemon.rpc_state.sessions.peephole.note_activity(
        &run_id,
        "[run: cargo test -p warmstart-daemon]",
        Some("r-1"),
        warmstart_runner::OutputFraming::Message,
        act_ts,
    );

    let got = rpc_ok(
        &client,
        port,
        &tok,
        "task.get",
        Some(json!({ "id": run_id })),
    )
    .await;
    assert_eq!(got["task"]["updatedAt"].as_i64(), Some(base));
    assert_eq!(got["task"]["lastActivityAt"].as_i64(), Some(act_ts));

    let desc = rpc_ok(
        &client,
        port,
        &tok,
        "task.page",
        Some(json!({ "projectId": pid, "sort": "updated", "asc": false })),
    )
    .await;
    let desc_ids: Vec<&str> = desc["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(desc_ids, vec![run_id.as_str(), mid_id.as_str()]);
    assert_eq!(desc["tasks"][0]["updatedAt"].as_i64(), Some(base));
    assert_eq!(desc["tasks"][0]["lastActivityAt"].as_i64(), Some(act_ts));

    let asc = rpc_ok(
        &client,
        port,
        &tok,
        "task.page",
        Some(json!({ "projectId": pid, "sort": "updated", "asc": true })),
    )
    .await;
    let asc_ids: Vec<&str> = asc["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(asc_ids, vec![mid_id.as_str(), run_id.as_str()]);

    // Once completed (even with peephole tail retained), lastActivityAt is null and updated_at wins.
    daemon
        .db
        .write(|conn| {
            conn.execute(
                "update tasks set status = 'completed', updated_at = ? where id = ?",
                (base, &run_id),
            )?;
            Ok(())
        })
        .unwrap();

    let after = rpc_ok(
        &client,
        port,
        &tok,
        "task.page",
        Some(json!({ "projectId": pid, "sort": "updated", "asc": false })),
    )
    .await;
    let after_ids: Vec<&str> = after["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(after_ids, vec![mid_id.as_str(), run_id.as_str()]);
    assert!(after["tasks"][1]["lastActivityAt"].is_null());

    daemon.shutdown().await;
}
