//! Integration tests for task t1736: Smart Route.
//!
//! Covers:
//! 1. Settings persistence & clamping (`smartRouteEnabled`, `smartRoutePolicy`).
//! 2. Immediate deterministic fallback when `smartRouteEnabled` is false (or no controller is ready),
//!    writing `modelTags` + `smartRoute` (`status: "fallback"`), recording a consult audit row,
//!    posting `smart_route.decided`, and injecting soft delegation guidance on `Med`/`High`.
//! 3. When `smartRouteEnabled: true` and an eligible controller exists: tick 1 enqueues a
//!    `smart_route` consult and holds cleanly without double-enqueuing on tick 2; applying a valid
//!    answer sets `modelTags` + `delegationTiers`, and `build_task_prompt` includes the soft
//!    delegation hint.
//! 4. Manual override (`task.setWorker` / `task.setModel`) clears `smartRoute` and settles pending
//!    `smart_route` consults; manual Re-route (`modelPolicy: "smart"`) clears the previous decision
//!    and allows re-triage.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::sync::{broadcast, watch};
use uuid::Uuid;
use warmstart_adapters::AdapterRegistry;
use warmstart_cost::CostModelCatalog;
use warmstart_daemon::performance::TimingMetrics;
use warmstart_daemon::rpc::dispatch_rpc;
use warmstart_daemon::runtime::controller::{
    apply_smart_route_outcome, collect_smart_route_context, smart_route_question,
    validate_smart_route,
};
use warmstart_daemon::runtime::prompt_dispatch::{build_task_prompt, DispatchOptions};
use warmstart_daemon::scheduler_loop::run_tick_once;
use warmstart_daemon::RpcState;
use warmstart_db::{Db, NewWorker};
use warmstart_protocol::{RpcId, RpcRequest};
use warmstart_runner::{AgentTokenStore, SessionRegistry};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-t1736-{tag}-{}-{}",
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

struct TestEnv {
    tmp: TempDir,
    state: RpcState,
    binary: PathBuf,
}

impl TestEnv {
    fn new(tag: &str) -> Self {
        let tmp = TempDir::new(tag);
        let binary = tmp.0.join(if cfg!(windows) { "fake-cli.cmd" } else { "fake-cli.sh" });
        std::fs::write(&binary, "echo ok\n").expect("write fake binary");
        let db = Arc::new(Db::open(tmp.0.join("warmstart.db")).expect("open db"));
        let cost_models = Arc::new(CostModelCatalog::default());
        let adapters = Arc::new(AdapterRegistry::builtin());
        let tokens = Arc::new(AgentTokenStore::new());
        let sessions = Arc::new(SessionRegistry::new(tokens, Some(Arc::clone(&db))));
        let timings = Arc::new(TimingMetrics::default());
        let (events_tx, _) = broadcast::channel(64);
        let (shutdown_tx, _) = watch::channel(false);
        let state = RpcState::new(
            db,
            cost_models,
            adapters,
            sessions,
            timings,
            events_tx,
            "0.3.18-t1736".to_string(),
            0,
            shutdown_tx,
            tmp.0.clone(),
        );
        if let Ok(mut guard) = state.dispatch_override.lock() {
            *guard = Some(DispatchOptions {
                binary_override: Some(binary.clone()),
                ..Default::default()
            });
        }
        Self { tmp, state, binary }
    }

    fn rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        let req = RpcRequest {
            id: RpcId::Number(1),
            method: method.to_string(),
            params: Some(params),
        };
        let (status, resp) = dispatch_rpc(&self.state, &req);
        let body = serde_json::to_value(&resp).expect("serialize RpcResponse");
        if status == 200 && body.get("error").is_none() {
            Ok(body.get("result").cloned().unwrap_or(Value::Null))
        } else {
            Err(body
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
                .to_string())
        }
    }

    fn seed_worker(&self, id: &str, label: &str, role: &str, adapter_id: &str, logged_in: bool) {
        self.state
            .db
            .insert_worker(&NewWorker {
                id: id.into(),
                adapter_id: adapter_id.into(),
                label: label.into(),
                isolation_root: self.tmp.0.join(id).to_string_lossy().into_owned(),
                created_at: now_ms(),
            })
            .expect("insert worker");
        let ident = json!({ "loggedIn": logged_in, "setupComplete": true }).to_string();
        self.state
            .db
            .write(|tx| {
                tx.execute(
                    "update workers set role = ?, identity_json = ? where id = ?",
                    (role, ident, id),
                )?;
                Ok(())
            })
            .expect("update worker role");
    }

    fn pending_smart_consults(&self, task_id: &str) -> Vec<String> {
        self.state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select id from consults where kind = 'smart_route' and subject_id = ? and status = 'pending'",
                )?;
                let mut out = Vec::new();
                let mut rows = stmt.query((task_id,))?;
                while let Some(r) = rows.next()? {
                    out.push(r.get::<_, String>(0)?);
                }
                Ok(out)
            })
            .unwrap()
    }
}

#[test]
fn smart_route_settings_persist_and_clamp() {
    let env = TestEnv::new("settings");
    let defaults = env.rpc("settings.get", json!({})).unwrap();
    assert_eq!(defaults["smartRouteEnabled"], json!(false));
    assert_eq!(defaults["smartRoutePolicy"]["hourlyCap"], json!(60));
    assert_eq!(defaults["smartRoutePolicy"]["timeoutSeconds"], json!(45));
    assert_eq!(defaults["smartRoutePolicy"]["fallbackTier"], json!("Low"));
    assert_eq!(defaults["smartRoutePolicy"]["defaultDelegationTier"], json!("Low"));
    assert_eq!(defaults["smartRoutePolicy"]["quotaPolicy"], json!("rule-guided"));

    let updated = env
        .rpc(
            "settings.set",
            json!({
                "smartRouteEnabled": true,
                "smartRoutePolicy": {
                    "tierRules": { "tier:high": "3D & complex arch", "Ultra": "Extreme tasks" },
                    "quotaPolicy": "strict-capability",
                    "hourlyCap": 9999,
                    "timeoutSeconds": 2,
                    "defaultDelegationTier": "Med"
                }
            }),
        )
        .unwrap();
    assert_eq!(updated["smartRouteEnabled"], json!(true));
    assert_eq!(updated["smartRoutePolicy"]["hourlyCap"], json!(500));
    assert_eq!(updated["smartRoutePolicy"]["timeoutSeconds"], json!(15));
    assert_eq!(updated["smartRoutePolicy"]["quotaPolicy"], json!("strict-capability"));
    assert_eq!(
        updated["smartRoutePolicy"]["tierRules"]["High"],
        json!("3D & complex arch")
    );
    assert_eq!(
        updated["smartRoutePolicy"]["tierRules"]["Tier:Ultra"],
        json!("Extreme tasks")
    );
    assert_eq!(updated["smartRoutePolicy"]["defaultDelegationTier"], json!("Med"));
}

#[test]
fn smart_route_falls_back_immediately_when_disabled_and_sets_delegation_hint_for_conversation() {
    let env = TestEnv::new("fallback");
    env.rpc(
        "settings.set",
        json!({
            "autoModelTiers": [
                { "tag": "High", "entries": [{ "model": "claude-opus-4-6", "effort": "high" }] },
                { "tag": "Med", "entries": [{ "model": "claude-sonnet-4-6", "effort": "medium" }] },
                { "tag": "Low", "entries": [{ "model": "claude-haiku-4-5", "effort": null }] }
            ]
        }),
    )
    .unwrap();

    // Smart Route disabled by default — filing a conversation with `modelPolicy: "smart"` must
    // immediately apply the deterministic fallback (`Med` for conversations, delegate to `Low`).
    let task = env
        .rpc(
            "task.create",
            json!({
                "title": "Long-running orchestration conversation for t1736",
                "kind": "conversation",
                "constraints": { "modelPolicy": "smart" }
            }),
        )
        .unwrap();
    let tid = task["id"].as_str().unwrap().to_string();

    let _tick = run_tick_once(&env.state).unwrap();
    let after = env.state.db.get_task(&tid).unwrap().unwrap();
    let constraints: Value = serde_json::from_str(&after.constraints_json).unwrap();
    assert_eq!(constraints["modelPolicy"], json!("smart"));
    assert_eq!(constraints["modelTags"], json!(["Med"]));
    assert_eq!(constraints["smartRoute"]["status"], json!("fallback"));
    assert_eq!(constraints["smartRoute"]["tier"], json!("Med"));
    assert_eq!(constraints["smartRoute"]["delegationTiers"], json!(["Low"]));

    // Cold prompt includes soft delegation guidance for `[tier:low]`.
    let prompt = build_task_prompt(&env.state, &after, None, &env.tmp.0, false, false);
    assert!(
        prompt.contains("Delegation guidance (Smart Route)") && prompt.contains("[tier:low]"),
        "expected soft delegation guidance in prompt, got:\n{prompt}"
    );

    // Audit consult row recorded as fallback and thread event posted.
    let consult_status: String = env
        .state
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select status from consults where kind = 'smart_route' and subject_id = ?",
                (&tid,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(consult_status, "fallback");

    let event: String = env
        .state
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select event from task_messages where task_id = ? and event = 'smart_route.decided'",
                (&tid,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(event, "smart_route.decided");
}

#[test]
fn smart_route_enqueues_once_holds_then_applies_and_respects_manual_override_and_reroute() {
    let env = TestEnv::new("consult-lifecycle");
    // Use `antigravity-cli` (OS-keyring) or check if `claude` is installed on PATH; skip live-controller
    // enqueue assertion only if no adapter command exists on this host.
    let has_claude = warmstart_os::which("claude").is_some();
    if !has_claude {
        // Still exercise validate/question/apply/override directly via `controller` helpers.
        let policy = warmstart_core::smartroute::default_smart_route_policy();
        let ctx = collect_smart_route_context(&env.state, &policy, now_ms());
        let task = env
            .rpc(
                "task.create",
                json!({
                    "title": "Design a new 3D mesh deformation pipeline",
                    "constraints": { "modelPolicy": "smart" }
                }),
            )
            .unwrap();
        let tid = task["id"].as_str().unwrap().to_string();
        let row = env.state.db.get_task(&tid).unwrap().unwrap();
        let (q, detail) = smart_route_question(&env.state, &row, &policy, &ctx);
        assert!(q.contains("3D") && detail.contains("Complexity baseline"));
        let ans = validate_smart_route(
            &json!({ "tier": "High", "delegationTiers": ["Low"], "why": "3D design work" }),
            &ctx.allowed_tiers,
            &ctx.allowed_features,
        )
        .unwrap();
        apply_smart_route_outcome(&env.state, &row, &ans, "controller", None, now_ms());
        let updated = env.state.db.get_task(&tid).unwrap().unwrap();
        let c: Value = serde_json::from_str(&updated.constraints_json).unwrap();
        assert_eq!(c["modelTags"], json!(["High"]));
        assert_eq!(c["smartRoute"]["status"], json!("decided"));
        return;
    }

    let _ = &env.binary;
    env.seed_worker("w-ctrl", "Ctrl", "controller", "claude-code", true);
    env.rpc(
        "settings.set",
        json!({
            "smartRouteEnabled": true,
            "autoModelTiers": [
                { "tag": "High", "entries": [{ "model": "claude-opus-4-6", "effort": "high" }] },
                { "tag": "Med", "entries": [{ "model": "claude-sonnet-4-6", "effort": "medium" }] },
                { "tag": "Low", "entries": [{ "model": "claude-haiku-4-5", "effort": null }] }
            ]
        }),
    )
    .unwrap();

    let task = env
        .rpc(
            "task.create",
            json!({
                "title": "Design a new 3D mesh deformation pipeline",
                "constraints": { "modelPolicy": "smart" }
            }),
        )
        .unwrap();
    let tid = task["id"].as_str().unwrap().to_string();

    // Tick 1: enqueues exactly one smart_route consult and holds task.
    let tick1 = run_tick_once(&env.state).unwrap();
    assert!(tick1.note.contains("Smart Route: choosing tier"), "{}", tick1.note);
    let pending1 = env.pending_smart_consults(&tid);
    assert_eq!(pending1.len(), 1);

    // Tick 2: anti-loop guard reuses the pending consult and never enqueues a second one.
    let _tick2 = run_tick_once(&env.state).unwrap();
    let pending2 = env.pending_smart_consults(&tid);
    assert_eq!(pending2, pending1);

    // Check report exposes separate Smart Route cap.
    let report = env.rpc("controller.report", json!({})).unwrap();
    assert_eq!(report["smartRouteHourlyCap"], json!(60));

    // Manual override (`task.setModel` to inherit) clears `smartRoute` and drops pending consult.
    let overridden = env
        .rpc(
            "task.setModel",
            json!({ "id": tid, "model": "__inherit__" }),
        )
        .unwrap();
    assert!(overridden["constraints"].get("smartRoute").is_none());
    assert_eq!(overridden["constraints"]["modelPolicy"], json!("inherit"));
    assert!(env.pending_smart_consults(&tid).is_empty());

    // Manual Re-route (`task.setWorker` with workerId: null and modelPolicy: "smart") resets cleanly.
    let rerouted = env
        .rpc(
            "task.setWorker",
            json!({ "id": tid, "workerId": null, "modelPolicy": "smart" }),
        )
        .unwrap();
    assert_eq!(rerouted["constraints"]["modelPolicy"], json!("smart"));
    assert!(rerouted["constraints"].get("smartRoute").is_none());

    let _tick3 = run_tick_once(&env.state).unwrap();
    assert_eq!(env.pending_smart_consults(&tid).len(), 1);
}

#[test]
fn smart_route_context_excludes_models_not_in_worker_catalog() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels");
    let cost_models = Arc::new(CostModelCatalog::load_from_dir(&dir).expect("load costmodels"));
    let tmp = TempDir::new("catalog-filter");
    let db = Arc::new(Db::open(tmp.0.join("warmstart.db")).expect("open db"));
    let adapters = Arc::new(AdapterRegistry::builtin());
    let tokens = Arc::new(AgentTokenStore::new());
    let sessions = Arc::new(SessionRegistry::new(tokens, Some(Arc::clone(&db))));
    let timings = Arc::new(TimingMetrics::default());
    let (events_tx, _) = broadcast::channel(16);
    let (shutdown_tx, _) = watch::channel(false);
    let state = RpcState::new(
        db,
        cost_models,
        adapters,
        sessions,
        timings,
        events_tx,
        "0.3.18-t1736".to_string(),
        0,
        shutdown_tx,
        tmp.0.clone(),
    );

    let claude_worker = "w-claude-only";
    state
        .db
        .insert_worker(&NewWorker {
            id: claude_worker.into(),
            adapter_id: "claude-code".into(),
            label: "ClaudeOnly".into(),
            isolation_root: tmp.0.join(claude_worker).to_string_lossy().into_owned(),
            created_at: now_ms(),
        })
        .unwrap();
    state
        .db
        .write(|tx| {
            tx.execute(
                "update workers set role = 'both', identity_json = ? where id = ?",
                (json!({ "loggedIn": true, "setupComplete": true }).to_string(), claude_worker),
            )?;
            Ok(())
        })
        .unwrap();

    let req = RpcRequest {
        id: RpcId::Number(1),
        method: "settings.set".to_string(),
        params: Some(json!({
            "autoModelTiers": [
                { "tag": "High", "entries": [{ "model": "gemini-4-neon", "effort": "high" }] }
            ]
        })),
    };
    let (status, _) = dispatch_rpc(&state, &req);
    assert_eq!(status, 200);

    let policy = warmstart_core::smartroute::default_smart_route_policy();
    let ctx = collect_smart_route_context(&state, &policy, now_ms());
    let high = ctx.tier_summaries.iter().find(|t| t.tag == "High").unwrap();
    assert_eq!(high.available_count, 0, "Claude worker must not count as ready for gemini-4-neon: {:?}", high.bucket_lines);
    assert!(high.bucket_lines.is_empty(), "expected no bucket lines, got {:?}", high.bucket_lines);
}
