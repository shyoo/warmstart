//! Integration tests for DB-backed layered money pricing in `warmstart-daemon`.
//!
//! Verifies parity with `src/daemon/price.ts` and `docs/cost-model.md`:
//! - Antigravity custom orchestrator preset (`orchestrator:neon-high-orchestrator`) resolves the
//!   `gemini` pool (90% share of $20/mo over 7d window) instead of double-charging both pools.
//! - Codex (`openai.codex.2026-08`, `plus` $20/mo, `7d`) prices from quota snapshots even when
//!   `list_usd` is null.
//! - Shared-window parallel runs split movement proportionally and mark `estimated: true` /
//!   `reason: "shared_window"` with `parallelRunIds`.
//! - Overage spend meters (falling credits purse with top-up reset + rising USD counter) layer into
//!   `usd`, while `list_usd` is carried separately and NEVER added into `usd`.
//! - Worker `pricingOverride` overrides the catalog plan with `planSource: "override"`.
//! - Unpriced plans (`free`, `local-llm`), `no_reading`, and `window_reset` stay `null` (`n/a`)
//!   with explicit reasons (never `$0.00`).
//! - `task.page` sorts by `price` with `null` tasks always last regardless of direction.
//! - `Db::write_epoch()` invalidates cached prices immediately on writes.
//! - `dispatch_planned_task` stamps `cost_model_id`, `plan_id`/`plan_source`, `pricing_override_json`,
//!   and `quota_before_json`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_cost::DAYS_PER_MONTH;
use warmstart_daemon::runtime::prompt_dispatch::{dispatch_planned_task, DispatchOptions};
use warmstart_daemon::runtime::RuntimeTracker;
use warmstart_daemon::{start_daemon, DaemonConfig};
use warmstart_db::{NewProject, NewWorker};
use warmstart_workflow::lifecycle::{create_task, TaskCreateInput};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-pricing-{tag}-{}-{}",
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

fn assert_close(actual: f64, expected: f64, label: &str) {
    assert!(
        (actual - expected).abs() < 1e-6,
        "{label}: expected {expected:.8}, got {actual:.8}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antigravity_preset_codex_and_rpc_surfaces_report_derived_prices() {
    let tmp = TempDir::new("surfaces");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = now_ms() - 3_600_000;

    let project_id = "proj-pricing";
    let agy_id = "w-agy";
    let codex_id = "w-codex";
    let local_id = "w-local";

    let t_agy = "task-agy";
    let r_agy = "run-agy";
    let t_codex = "task-codex";
    let r_codex = "run-codex";
    let t_unpriced = "task-unpriced";
    let r_unpriced = "run-unpriced";

    let agy_presets = json!([{
        "id": "orchestrator:neon-high-orchestrator",
        "label": "Neon High Orchestrator",
        "plannerModel": "gemini-4-neon",
        "plannerEffort": "high",
        "executorModel": "gemini-4-hydrogen",
        "executorEffort": "high"
    }])
    .to_string();

    let agy_qb = json!({
        "windows": [
            { "id": "5h:gemini", "label": "Gemini 5h", "percent": 5.0, "group": "gemini" },
            { "id": "weekly:gemini", "label": "Gemini 7d", "percent": 10.0, "group": "gemini" },
            { "id": "5h", "label": "Claude/GPT 5h", "percent": 100.0, "group": "claude-and-gpt" },
            { "id": "weekly:claude-and-gpt", "label": "Claude/GPT 7d", "percent": 100.0, "group": "claude-and-gpt" }
        ],
        "sampledAt": base,
        "stale": false
    })
    .to_string();
    let agy_qa = json!({
        "windows": [
            { "id": "5h:gemini", "label": "Gemini 5h", "percent": 9.0, "group": "gemini" },
            { "id": "weekly:gemini", "label": "Gemini 7d", "percent": 12.0, "group": "gemini" },
            { "id": "5h", "label": "Claude/GPT 5h", "percent": 100.0, "group": "claude-and-gpt" },
            { "id": "weekly:claude-and-gpt", "label": "Claude/GPT 7d", "percent": 100.0, "group": "claude-and-gpt" }
        ],
        "sampledAt": base + 60_000,
        "stale": false
    })
    .to_string();

    let codex_qb = json!({
        "windows": [
            { "id": "5h", "label": "GPT 5h", "percent": 0.0 },
            { "id": "7d", "label": "GPT 7d", "percent": 4.0 }
        ],
        "sampledAt": base + 120_000,
        "stale": false
    })
    .to_string();
    let codex_qa = json!({
        "windows": [
            { "id": "5h", "label": "GPT 5h", "percent": 2.0 },
            { "id": "7d", "label": "GPT 7d", "percent": 5.5 }
        ],
        "sampledAt": base + 180_000,
        "stale": false
    })
    .to_string();

    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into projects (id, name, root, vcs, config_json, created_at) values (?, 'Pricing', ?, 'git', '{}', ?)",
                (project_id, tmp.0.to_string_lossy().as_ref(), base),
            )?;
            for (wid, aid, label, ident, presets) in [
                (
                    agy_id,
                    "antigravity-cli",
                    "Antigravity",
                    Some(r#"{"subscriptionType":"Google AI Pro"}"#),
                    Some(agy_presets.as_str()),
                ),
                (
                    codex_id,
                    "openai-compatible",
                    "CodexFirst",
                    Some(r#"{"subscriptionType":"Plus"}"#),
                    None,
                ),
                (local_id, "local-llm", "Local", None, None),
            ] {
                tx.execute(
                    "insert into workers (id, adapter_id, label, isolation_root, identity_json, orchestrator_presets_json, created_at)
                     values (?, ?, ?, ?, ?, ?, ?)",
                    (wid, aid, label, tmp.0.to_string_lossy().as_ref(), ident, presets, base),
                )?;
            }

            // Tasks
            for (tid, seq, title) in [
                (t_agy, 1i64, "AGY preset task"),
                (t_codex, 2i64, "Codex task"),
                (t_unpriced, 3i64, "Local unpriced task"),
            ] {
                tx.execute(
                    "insert into tasks (id, seq, project_id, title, status, kind, created_by_json, mandate_json, budget_json, created_at, updated_at)
                     values (?, ?, ?, ?, 'completed', 'work', '{\"kind\":\"human\"}', '{}', '{\"grantedTokens\":0,\"spentTokens\":5000}', ?, ?)",
                    (tid, seq, project_id, title, base, base + 200_000),
                )?;
            }

            // Runs
            tx.execute(
                "insert into runs (id, task_id, project_id, worker_id, adapter_id, model, cost_model_id,
                                   plan_id, plan_source, started_at, ended_at, outcome, kind,
                                   quota_before_json, quota_after_json, input_tokens, output_tokens)
                 values (?, ?, ?, ?, 'antigravity-cli', 'orchestrator:neon-high-orchestrator', 'google.antigravity.2026-08',
                         'pro', 'identity', ?, ?, 'completed', 'work', ?, ?, 2000, 500)",
                (r_agy, t_agy, project_id, agy_id, base, base + 60_000, &agy_qb, &agy_qa),
            )?;
            tx.execute(
                "insert into runs (id, task_id, project_id, worker_id, adapter_id, model, cost_model_id,
                                   plan_id, plan_source, started_at, ended_at, outcome, kind,
                                   quota_before_json, quota_after_json, input_tokens, output_tokens)
                 values (?, ?, ?, ?, 'openai-compatible', 'gpt-6.2-sol', 'openai.codex.2026-08',
                         'plus', 'window_shape', ?, ?, 'completed', 'work', ?, ?, 3000, 800)",
                (r_codex, t_codex, project_id, codex_id, base + 120_000, base + 180_000, &codex_qb, &codex_qa),
            )?;
            tx.execute(
                "insert into runs (id, task_id, project_id, worker_id, adapter_id, model, cost_model_id,
                                   started_at, ended_at, outcome, kind, input_tokens, output_tokens)
                 values (?, ?, ?, ?, 'local-llm', 'local-llm:qwen', 'local.llm.2026-09',
                         ?, ?, 'completed', 'work', 1000, 100)",
                (r_unpriced, t_unpriced, project_id, local_id, base + 200_000, base + 210_000),
            )?;
            Ok(())
        })
        .expect("seed db");

    // Expected formulas (matching CostModel::price_of_window_usage):
    // AGY: $20 * (7 / DAYS_PER_MONTH) * 0.9 * (2.0 / 100.0)
    let expected_agy = 20.0 * (7.0 / DAYS_PER_MONTH) * 0.9 * 0.02;
    // Codex: $20 * (7 / DAYS_PER_MONTH) * 1.0 * (1.5 / 100.0)
    let expected_codex = 20.0 * (7.0 / DAYS_PER_MONTH) * 1.0 * 0.015;
    assert!(expected_agy > expected_codex, "sanity: agy > codex");

    // 1. task.list
    let list = rpc_ok(&client, daemon.port, &daemon.token, "task.list", None).await;
    let items = list.as_array().expect("task.list array");
    let find_task = |id: &str| items.iter().find(|t| t["id"] == id).expect(id);
    assert_close(
        find_task(t_agy)["budget"]["spentUsd"].as_f64().unwrap(),
        expected_agy,
        "task.list agy spentUsd",
    );
    assert_close(
        find_task(t_codex)["budget"]["spentUsd"].as_f64().unwrap(),
        expected_codex,
        "task.list codex spentUsd",
    );
    assert!(
        find_task(t_codex)["budget"]["spentListUsd"].is_null(),
        "codex list_usd must remain null"
    );
    assert!(
        find_task(t_unpriced)["budget"]["spentUsd"].is_null(),
        "local-llm must remain null (n/a), never $0.00"
    );

    // 2. task.get (both task.budget.spentUsd and runs[0].price)
    let agy_get = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": t_agy })),
    )
    .await;
    assert_close(
        agy_get["task"]["budget"]["spentUsd"].as_f64().unwrap(),
        expected_agy,
        "task.get agy budget.spentUsd",
    );
    let agy_price = &agy_get["runs"][0]["price"];
    assert_close(
        agy_price["usd"].as_f64().unwrap(),
        expected_agy,
        "task.get agy runs[0].price.usd",
    );
    assert_eq!(agy_price["windowId"], "weekly:gemini");
    assert_eq!(agy_price["planId"], "pro");
    assert_eq!(agy_price["planSource"], "identity");
    assert_eq!(agy_price["reason"], "measured");
    assert_eq!(agy_price["estimated"], false);
    assert!(agy_get["runs"][0]["quotaBefore"].is_object());
    assert!(agy_get["runs"][0]["quotaAfter"].is_object());

    let local_get = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": t_unpriced })),
    )
    .await;
    assert!(local_get["runs"][0]["price"]["usd"].is_null());
    assert_eq!(local_get["runs"][0]["price"]["reason"], "unpriced_plan");

    // 3. task.page sorting by price (nulls ALWAYS last)
    let page_desc = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.page",
        Some(json!({ "sort": "price", "asc": false })),
    )
    .await;
    let desc_ids: Vec<&str> = page_desc["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(desc_ids, vec![t_agy, t_codex, t_unpriced]);

    let page_asc = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.page",
        Some(json!({ "sort": "price", "asc": true })),
    )
    .await;
    let asc_ids: Vec<&str> = page_asc["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(asc_ids, vec![t_codex, t_agy, t_unpriced]);

    // 4. project.activity uses derived priceUsd on both completed and run_finished
    let history = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "project.activity",
        Some(json!({ "projectId": project_id })),
    )
    .await;
    let h_arr = history.as_array().unwrap();
    let agy_completed = h_arr
        .iter()
        .find(|e| e["id"] == format!("completed:{t_agy}"))
        .expect("completed event");
    assert_close(
        agy_completed["priceUsd"].as_f64().unwrap(),
        expected_agy,
        "project.history completed priceUsd",
    );
    let codex_finished = h_arr
        .iter()
        .find(|e| e["id"] == format!("run_finished:{r_codex}"))
        .expect("run_finished event");
    assert_close(
        codex_finished["priceUsd"].as_f64().unwrap(),
        expected_codex,
        "project.history run_finished priceUsd",
    );

    // 5. statistics.report
    let stats = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "statistics.report",
        Some(json!({ "window": "all" })),
    )
    .await;
    assert_eq!(stats["price"]["tasks"], 3);
    assert!(
        !stats["price"]["rows"].as_array().unwrap().is_empty(),
        "statistics price rows must be populated: {stats}"
    );

    // 6. routing.models
    let models = rpc_ok(&client, daemon.port, &daemon.token, "routing.models", None).await;
    let codex_row = models["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["workerId"] == codex_id && r["model"] == "gpt-6.2-sol")
        .expect("codex routing row");
    assert_close(
        codex_row["costUsd"].as_f64().unwrap(),
        expected_codex,
        "routing.models codex costUsd",
    );
    assert_eq!(codex_row["costConfidence"], "low");

    // 7. cost.report populates costFactors with non-null neutralUsd
    let cost_report = rpc_ok(&client, daemon.port, &daemon.token, "cost.report", None).await;
    assert!(
        cost_report["costFactors"]["usdSamples"].as_u64().unwrap() >= 2,
        "expected >= 2 usdSamples: {cost_report}"
    );
    assert!(
        cost_report["costFactors"]["neutralUsd"].as_f64().is_some(),
        "expected non-null neutralUsd: {cost_report}"
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_window_overage_override_reset_and_cache_invalidation() {
    let tmp = TempDir::new("edges");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = now_ms() - 3_600_000;

    daemon
        .db
        .write(|tx| {
            // Worker 1: Claude Pro with two overlapping parallel runs + falling spend meter
            tx.execute(
                "insert into workers (id, adapter_id, label, isolation_root, identity_json, created_at)
                 values ('w-c', 'claude-code', 'Claude', ?, '{\"subscriptionType\":\"pro\"}', ?)",
                (tmp.0.to_string_lossy().as_ref(), base),
            )?;
            // Worker 2: Codex with custom pricingOverride ($100/mo) and a separate window_reset run
            tx.execute(
                "insert into workers (id, adapter_id, label, isolation_root, pricing_override_json, created_at)
                 values ('w-ov', 'openai-compatible', 'CodexOV', ?, '{\"label\":\"Team Custom\",\"monthlyUsd\":100}', ?)",
                (tmp.0.to_string_lossy().as_ref(), base),
            )?;
            // Worker 3: Claude Free (unpriced) + no_reading run on a paid worker
            tx.execute(
                "insert into workers (id, adapter_id, label, isolation_root, identity_json, created_at)
                 values ('w-free', 'claude-code', 'ClaudeFree', ?, '{\"subscriptionType\":\"free\"}', ?)",
                (tmp.0.to_string_lossy().as_ref(), base),
            )?;

            for (tid, seq, title) in [
                ("t-p1", 1i64, "Parallel 1"),
                ("t-p2", 2i64, "Parallel 2"),
                ("t-ov", 3i64, "Override"),
                ("t-reset", 4i64, "Reset"),
                ("t-noread", 5i64, "No reading"),
                ("t-free", 6i64, "Free plan"),
            ] {
                tx.execute(
                    "insert into tasks (id, seq, title, status, kind, created_by_json, mandate_json, budget_json, created_at, updated_at)
                     values (?, ?, ?, 'completed', 'work', '{\"kind\":\"human\"}', '{}', '{}', ?, ?)",
                    (tid, seq, title, base, base + 300_000),
                )?;
            }

            // Shared window [base, base + 60_000]: 0% -> 4%
            tx.execute(
                "insert into quota_samples (worker_id, window_id, label, percent, source, sampled_at)
                 values ('w-c', 'weekly_all', 'Claude 7d', 0.0, 'cli', ?)",
                (base,),
            )?;
            tx.execute(
                "insert into quota_samples (worker_id, window_id, label, percent, source, sampled_at)
                 values ('w-c', 'weekly_all', 'Claude 7d', 4.0, 'cli', ?)",
                (base + 60_000,),
            )?;
            // Falling USD spend meter on w-c: balance drops 10.0 -> 8.0 ($2.00 billed directly)
            tx.execute(
                "insert into spend_samples (worker_id, meter_id, label, unit, balance, direction, usd_per_unit, source, sampled_at)
                 values ('w-c', 'extra_usage', 'Extra usage', 'usd', 10.0, 'balance_falls', 1.0, 'config-cache', ?)",
                (base,),
            )?;
            tx.execute(
                "insert into spend_samples (worker_id, meter_id, label, unit, balance, direction, usd_per_unit, source, sampled_at)
                 values ('w-c', 'extra_usage', 'Extra usage', 'usd', 8.0, 'balance_falls', 1.0, 'config-cache', ?)",
                (base + 60_000,),
            )?;

            // Both runs overlap completely on [base, base + 60_000]; list_usd MUST NOT be added to usd
            tx.execute(
                "insert into runs (id, task_id, worker_id, adapter_id, model, cost_model_id, plan_id, plan_source,
                                   started_at, ended_at, outcome, kind, list_usd)
                 values ('r-p1', 't-p1', 'w-c', 'claude-code', 'claude-sonnet-5', 'anthropic.subscription.2026-08',
                         'pro', 'identity', ?, ?, 'completed', 'work', 99.0)",
                (base, base + 60_000),
            )?;
            tx.execute(
                "insert into runs (id, task_id, worker_id, adapter_id, model, cost_model_id, plan_id, plan_source,
                                   started_at, ended_at, outcome, kind)
                 values ('r-p2', 't-p2', 'w-c', 'claude-code', 'claude-sonnet-5', 'anthropic.subscription.2026-08',
                         'pro', 'identity', ?, ?, 'completed', 'work')",
                (base, base + 60_000),
            )?;

            // Override run: 10% of 7d window on $100/mo custom plan
            tx.execute(
                "insert into quota_samples (worker_id, window_id, label, percent, source, sampled_at)
                 values ('w-ov', '7d', 'GPT 7d', 20.0, 'cli', ?)",
                (base + 100_000,),
            )?;
            tx.execute(
                "insert into quota_samples (worker_id, window_id, label, percent, source, sampled_at)
                 values ('w-ov', '7d', 'GPT 7d', 30.0, 'cli', ?)",
                (base + 160_000,),
            )?;
            tx.execute(
                "insert into runs (id, task_id, worker_id, adapter_id, model, cost_model_id, plan_source,
                                   pricing_override_json, started_at, ended_at, outcome, kind)
                 values ('r-ov', 't-ov', 'w-ov', 'openai-compatible', 'gpt-6.2-sol', 'openai.codex.2026-08',
                         'override', '{\"label\":\"Team Custom\",\"monthlyUsd\":100}', ?, ?, 'completed', 'work')",
                (base + 100_000, base + 160_000),
            )?;

            // Window reset run: 50% -> 5% drop during run
            tx.execute(
                "insert into quota_samples (worker_id, window_id, label, percent, source, sampled_at)
                 values ('w-ov', '7d', 'GPT 7d', 50.0, 'cli', ?)",
                (base + 200_000,),
            )?;
            tx.execute(
                "insert into quota_samples (worker_id, window_id, label, percent, source, sampled_at)
                 values ('w-ov', '7d', 'GPT 7d', 5.0, 'cli', ?)",
                (base + 260_000,),
            )?;
            tx.execute(
                "insert into runs (id, task_id, worker_id, adapter_id, model, cost_model_id,
                                   started_at, ended_at, outcome, kind)
                 values ('r-reset', 't-reset', 'w-ov', 'openai-compatible', 'gpt-6.2-sol', 'openai.codex.2026-08',
                         ?, ?, 'completed', 'work')",
                (base + 200_000, base + 260_000),
            )?;

            // Run with NO readings around it (will later be fixed to test cache invalidation)
            tx.execute(
                "insert into runs (id, task_id, worker_id, adapter_id, model, cost_model_id,
                                   started_at, ended_at, outcome, kind)
                 values ('r-noread', 't-noread', 'w-ov', 'openai-compatible', 'gpt-6.2-sol', 'openai.codex.2026-08',
                         ?, ?, 'completed', 'work')",
                (base + 300_000, base + 360_000),
            )?;

            // Free plan run
            tx.execute(
                "insert into runs (id, task_id, worker_id, adapter_id, model, cost_model_id, plan_id, plan_source,
                                   started_at, ended_at, outcome, kind)
                 values ('r-free', 't-free', 'w-free', 'claude-code', 'claude-sonnet-5', 'anthropic.subscription.2026-08',
                         'free', 'identity', ?, ?, 'completed', 'work')",
                (base, base + 60_000),
            )?;
            Ok(())
        })
        .expect("seed edges");

    // 1. Parallel split + layered overage + list_usd excluded
    let p1 = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": "t-p1" })),
    )
    .await;
    let p1_price = &p1["runs"][0]["price"];
    let expected_sub_half = 20.0 * (7.0 / DAYS_PER_MONTH) * 0.02;
    let expected_over_half = 1.0;
    assert_close(
        p1_price["subscriptionUsd"].as_f64().unwrap(),
        expected_sub_half,
        "parallel p1 subscriptionUsd",
    );
    assert_close(
        p1_price["overageUsd"].as_f64().unwrap(),
        expected_over_half,
        "parallel p1 overageUsd",
    );
    assert_close(
        p1_price["usd"].as_f64().unwrap(),
        expected_sub_half + expected_over_half,
        "parallel p1 usd (list_usd must NOT be added)",
    );
    assert_close(p1_price["listUsd"].as_f64().unwrap(), 99.0, "parallel p1 listUsd");
    assert_eq!(p1_price["estimated"], true);
    assert_eq!(p1_price["reason"], "shared_window");
    assert_eq!(p1_price["parallelRunIds"], json!(["r-p2"]));

    // 2. cost.report surfaces latest spend reading
    let cost_report = rpc_ok(&client, daemon.port, &daemon.token, "cost.report", None).await;
    let spend_arr = cost_report["spend"].as_array().unwrap();
    let wc_spend = spend_arr
        .iter()
        .find(|s| s["workerId"] == "w-c")
        .expect("w-c spend reading");
    assert_eq!(wc_spend["meters"][0]["id"], "extra_usage");
    assert_eq!(wc_spend["meters"][0]["balance"], 8.0);

    // 3. Pricing override
    let ov = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": "t-ov" })),
    )
    .await;
    let expected_ov = 100.0 * (7.0 / DAYS_PER_MONTH) * 0.10;
    assert_close(
        ov["runs"][0]["price"]["usd"].as_f64().unwrap(),
        expected_ov,
        "override usd",
    );
    assert_eq!(ov["runs"][0]["price"]["planSource"], "override");

    // 4. Window reset & unpriced free plan stay null (n/a)
    let reset = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": "t-reset" })),
    )
    .await;
    assert!(reset["runs"][0]["price"]["usd"].is_null());
    assert_eq!(reset["runs"][0]["price"]["reason"], "window_reset");

    let free = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": "t-free" })),
    )
    .await;
    assert!(free["runs"][0]["price"]["usd"].is_null());
    assert_eq!(free["runs"][0]["price"]["reason"], "unpriced_plan");

    // 5. Cache invalidation via Db::write_epoch()
    // r-noread currently spans [base+300s, base+360s], after last reading at base+260s -> no_reading
    let before_inv = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": "t-noread" })),
    )
    .await;
    assert!(before_inv["runs"][0]["price"]["usd"].is_null());
    assert_eq!(before_inv["runs"][0]["price"]["reason"], "no_reading");

    // Insert covering readings directly into DB — write_epoch increments automatically.
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into quota_samples (worker_id, window_id, label, percent, source, sampled_at)
                 values ('w-ov', '7d', 'GPT 7d', 5.0, 'cli', ?)",
                (base + 300_000,),
            )?;
            tx.execute(
                "insert into quota_samples (worker_id, window_id, label, percent, source, sampled_at)
                 values ('w-ov', '7d', 'GPT 7d', 6.0, 'cli', ?)",
                (base + 360_000,),
            )?;
            Ok(())
        })
        .expect("insert covering samples");

    let after_inv = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": "t-noread" })),
    )
    .await;
    assert_close(
        after_inv["runs"][0]["price"]["usd"].as_f64().unwrap(),
        20.0 * (7.0 / DAYS_PER_MONTH) * 0.01,
        "after cache invalidation usd",
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_planned_task_stamps_pricing_metadata_and_quota_before() {
    let tmp = TempDir::new("dispatch-stamp");
    let daemon = start_test_daemon(&tmp).await;
    let now = now_ms();

    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("README.md"), "# Pricing test\n").unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "test@warmstart.local"][..],
        &["config", "user.name", "Warmstart Test"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
    ] {
        let out = Command::new("git").current_dir(&repo).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}");
    }

    let project = daemon
        .db
        .insert_project(&NewProject {
            id: "proj-disp".to_string(),
            name: "Disp".to_string(),
            root: repo.to_string_lossy().into_owned(),
            vcs: "git".to_string(),
            created_at: now,
        })
        .expect("insert project");
    let worker = daemon
        .db
        .insert_worker(&NewWorker {
            id: "w-disp".to_string(),
            adapter_id: "claude-code".to_string(),
            label: "DispWorker".to_string(),
            isolation_root: tmp.0.join("iso").to_string_lossy().into_owned(),
            created_at: now,
        })
        .expect("insert worker");
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update workers set identity_json = '{\"subscriptionType\":\"max_5x\"}' where id = ?",
                (&worker.id,),
            )?;
            tx.execute(
                "insert into quota_samples (worker_id, window_id, label, percent, source, sampled_at)
                 values (?, 'weekly_all', 'Claude 7d', 15.0, 'cli', ?)",
                (&worker.id, now - 5_000),
            )?;
            Ok(())
        })
        .unwrap();

    let task = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Stamp pricing metadata".to_string(),
            project_id: Some(project.id.clone()),
            ..Default::default()
        },
        now,
    )
    .expect("create task");

    let stub_bin = if cfg!(windows) {
        let p = tmp.0.join("stub.cmd");
        std::fs::write(&p, "@echo off\r\ntimeout /t 2 /nobreak >nul\r\n").unwrap();
        p
    } else {
        let p = tmp.0.join("stub.sh");
        std::fs::write(&p, "#!/bin/sh\nsleep 2\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
        }
        p
    };

    let tracker = RuntimeTracker::new();
    let outcome = dispatch_planned_task(
        &daemon.rpc_state,
        &tracker,
        &task.id,
        &worker.id,
        Some("claude-sonnet-5"),
        None,
        DispatchOptions {
            binary_override: Some(stub_bin),
            ..Default::default()
        },
    )
    .expect("dispatch");

    let row: (Option<String>, Option<String>, Option<String>, Option<String>) = daemon
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select cost_model_id, plan_id, plan_source, quota_before_json from runs where id = ?",
            )?;
            let mut rows = stmt.query((&outcome.run_id,))?;
            let r = rows.next()?.expect("run row");
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap();
    assert_eq!(row.0.as_deref(), Some("anthropic.subscription.2026-08"));
    assert_eq!(row.1.as_deref(), Some("max_5x"));
    assert_eq!(row.2.as_deref(), Some("identity"));
    let qb: Value = serde_json::from_str(row.3.as_deref().expect("quota_before_json")).unwrap();
    assert_eq!(qb["windows"][0]["id"], "weekly_all");
    assert_eq!(qb["windows"][0]["percent"], 15.0);

    daemon
        .rpc_state
        .sessions
        .close_and_wait(&outcome.session_id, Duration::from_secs(5))
        .await;
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prices_for_runs_batches_more_than_cache_limit_accurately() {
    let tmp = TempDir::new("batch-80");
    let daemon = start_test_daemon(&tmp).await;
    let base = 1_780_000_000_000_i64;
    let run_count = 80_usize;

    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into workers (id, adapter_id, label, isolation_root, created_at)
                 values ('w-batch', 'claude-code', 'Batch', ?, ?)",
                (tmp.0.to_string_lossy().as_ref(), base),
            )?;
            tx.execute(
                "insert into tasks (id, seq, title, status, kind, created_by_json, mandate_json, budget_json, created_at, updated_at)
                 values ('t-batch', 1, 'Many runs', 'running', 'work', '{\"kind\":\"human\"}', '{}', '{}', ?, ?)",
                (base, base),
            )?;
            for i in 0..run_count {
                let ts = base + (i as i64) * 60_000;
                tx.execute(
                    "insert into quota_samples (worker_id, window_id, label, percent, source, sampled_at)
                     values ('w-batch', 'weekly_all', 'Claude 7d', ?, 'cli', ?)",
                    (i as f64 * 0.5, ts),
                )?;
                tx.execute(
                    "insert into runs (id, task_id, worker_id, cost_model_id, model, plan_id, plan_source,
                                       started_at, ended_at, outcome, kind)
                     values (?, 't-batch', 'w-batch', 'anthropic.subscription.2026-08',
                             'claude-sonnet-5', 'max_5x', 'identity', ?, ?, 'completed', 'work')",
                    (format!("r-batch-{i}"), ts, ts + 30_000),
                )?;
            }
            tx.execute(
                "insert into quota_samples (worker_id, window_id, label, percent, source, sampled_at)
                 values ('w-batch', 'weekly_all', 'Claude 7d', ?, 'cli', ?)",
                (run_count as f64 * 0.5, base + (run_count as i64) * 60_000),
            )?;
            Ok(())
        })
        .expect("seed 80 runs");

    let client = reqwest::Client::new();
    let got = rpc_ok(
        &client,
        daemon.port,
        &daemon.token,
        "task.get",
        Some(json!({ "id": "t-batch" })),
    )
    .await;
    let runs = got["runs"].as_array().expect("runs array");
    assert_eq!(runs.len(), run_count);
    for r in runs {
        let id = r["id"].as_str().expect("run id");
        let single = warmstart_daemon::pricing::price_for_run(&daemon.rpc_state, id)
            .expect("single price");
        let batched_usd = r["price"]["usd"].as_f64();
        assert_eq!(
            batched_usd.is_some(),
            single.usd.is_some(),
            "usd presence mismatch for {id}"
        );
        if let (Some(b), Some(s)) = (batched_usd, single.usd) {
            assert_close(b, s, &format!("batched vs single usd for {id}"));
        }
    }

    daemon.shutdown().await;
}
