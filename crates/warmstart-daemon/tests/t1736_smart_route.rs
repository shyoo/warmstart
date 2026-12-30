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
use warmstart_adapters::spawn::{InlineImage, PlanContext, SpawnPlan, SpawnRequest};
use warmstart_adapters::spec::AdapterInfo;
use warmstart_adapters::stream::{DecodeOptions, StreamDecoder};
use warmstart_adapters::{Adapter, AdapterError, AdapterRegistry};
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

mod common;

struct RoutingFixture(AdapterInfo);

impl Adapter for RoutingFixture {
    fn info(&self) -> &AdapterInfo {
        &self.0
    }

    fn build_plan(&self, _: &SpawnRequest, _: &PlanContext) -> Result<SpawnPlan, AdapterError> {
        panic!("Smart Route context must not launch an adapter")
    }

    fn stream_decoder(&self, _: DecodeOptions) -> Box<dyn StreamDecoder> {
        panic!("Smart Route context must not open a stream")
    }

    fn encode_stream_prompt(&self, _: &str, _: &[InlineImage]) -> String {
        panic!("Smart Route context must not send a turn")
    }
}

#[test]
fn smart_route_context_resolves_discovered_and_orchestrator_pools() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels");
    let cost_models = Arc::new(CostModelCatalog::load_from_dir(&dir).expect("load costmodels"));
    let tmp = TempDir::new("pool-resolve");
    let db = Arc::new(Db::open(tmp.0.join("warmstart.db")).expect("open db"));
    let mut adapters = AdapterRegistry::builtin();
    let mut info = adapters.get("antigravity-cli").unwrap().info().clone();
    info.id = "routing-fixture".into();
    info.command = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    adapters.register(Arc::new(RoutingFixture(info))).unwrap();
    let adapters = Arc::new(adapters);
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
        "0.3.18-t1793".to_string(),
        0,
        shutdown_tx,
        tmp.0.clone(),
    );

    let now = now_ms();
    let hour = 3_600_000i64;
    let day = 24 * hour;
    let agy_id = "w-agy-pool";
    state
        .db
        .insert_worker(&NewWorker {
            id: agy_id.into(),
            adapter_id: "routing-fixture".into(),
            label: "Antigravity".into(),
            isolation_root: tmp.0.join(agy_id).to_string_lossy().into_owned(),
            created_at: now,
        })
        .unwrap();
    let presets = json!([
        {
            "id": "orchestrator:carbon-high-orchestrator",
            "label": "Carbon High Orchestrator",
            "plannerModel": "gemini-4-neon",
            "plannerEffort": "high",
            "executorModel": "gemini-helium",
            "executorEffort": "high"
        }
    ])
    .to_string();
    let ident = json!({
        "loggedIn": true,
        "setupComplete": true,
        "availableModels": ["gemini-4-neon", "gemini-helium", "claude-opus-5-5"],
        "discoveredModels": [
            { "id": "gemini-4-neon", "effortLevels": ["high"] },
            { "id": "gemini-helium", "effortLevels": ["high"] }
        ]
    })
    .to_string();
    state
        .db
        .write(|tx| {
            tx.execute(
                "update workers set role = 'both', identity_json = ?, orchestrator_presets_json = ?, quota_pacing_json = ? where id = ?",
                (ident, presets, json!({ "mode": "front_loaded" }).to_string(), agy_id),
            )?;
            Ok(())
        })
        .unwrap();
    state
        .db
        .put_quota_snapshot(&warmstart_protocol::QuotaSnapshot {
            worker_id: agy_id.into(),
            sampled_at: now,
            source: warmstart_protocol::QuotaSource::Cli,
            error: None,
            vendor_silent: None,
            windows: vec![
                warmstart_protocol::QuotaWindow {
                    id: "5h:gemini".into(),
                    label: "Gemini 5h".into(),
                    percent: 14.0,
                    resets_at: Some(now + 3 * hour),
                    group: Some("gemini".into()),
                    duration_ms: Some(5 * hour),
                },
                warmstart_protocol::QuotaWindow {
                    id: "weekly:gemini".into(),
                    label: "Gemini 7d".into(),
                    percent: 32.0,
                    resets_at: Some(now + 4 * day + 15 * hour),
                    group: Some("gemini".into()),
                    duration_ms: Some(7 * day),
                },
                warmstart_protocol::QuotaWindow {
                    id: "5h".into(),
                    label: "Claude/GPT 5h".into(),
                    percent: 100.0,
                    resets_at: Some(now + 2 * day),
                    group: Some("claude-and-gpt".into()),
                    duration_ms: Some(5 * hour),
                },
                warmstart_protocol::QuotaWindow {
                    id: "weekly:claude-and-gpt".into(),
                    label: "Claude/GPT 7d".into(),
                    percent: 100.0,
                    resets_at: Some(now + 2 * day),
                    group: Some("claude-and-gpt".into()),
                    duration_ms: Some(7 * day),
                },
            ],
        })
        .unwrap();

    let (status, _) = dispatch_rpc(
        &state,
        &RpcRequest {
            id: RpcId::Number(1),
            method: "settings.set".to_string(),
            params: Some(json!({
                "autoModelTiers": [
                    {
                        "tag": "High",
                        "entries": [
                            { "model": "claude-opus-5-5", "effort": "high" },
                            { "model": "orchestrator:carbon-high-orchestrator", "effort": null }
                        ]
                    },
                    {
                        "tag": "Low",
                        "entries": [
                            { "model": "gemini-helium", "effort": "high" }
                        ]
                    }
                ]
            })),
        },
    );
    assert_eq!(status, 200);

    let policy = warmstart_core::smartroute::default_smart_route_policy();
    let ctx = collect_smart_route_context(&state, &policy, now);

    let high = ctx.tier_summaries.iter().find(|t| t.tag == "High").unwrap();
    assert_eq!(high.available_count, 1, "High lines: {:?}", high.bucket_lines);
    assert_eq!(high.blocked_count, 1, "High lines: {:?}", high.bucket_lines);
    assert!(
        high.bucket_lines.iter().any(|l| l.contains("claude-opus-5-5") && l.contains("BLOCKED 100%")),
        "expected claude-opus-5-5 blocked: {:?}",
        high.bucket_lines
    );
    assert!(
        high.bucket_lines
            .iter()
            .any(|l| l.contains("orchestrator:carbon-high-orchestrator") && l.contains("Gemini 5h:14%") && !l.contains("BLOCKED")),
        "expected orchestrator preset to use Gemini pool: {:?}",
        high.bucket_lines
    );

    let low = ctx.tier_summaries.iter().find(|t| t.tag == "Low").unwrap();
    assert_eq!(low.available_count, 1, "Low lines: {:?}", low.bucket_lines);
    assert_eq!(low.blocked_count, 0, "Low lines: {:?}", low.bucket_lines);
    assert!(
        low.bucket_lines
            .iter()
            .any(|l| l.contains("gemini-helium") && l.contains("Gemini 5h:14%") && !l.contains("BLOCKED")),
        "expected discovered model gemini-helium to use Gemini pool: {:?}",
        low.bucket_lines
    );
}

#[tokio::test]
async fn smart_route_reassignment_breaks_stickiness_and_records_dispatch_rationale() {
    let tmp = common::TempDir::new("t1793-sr-reassign");
    let repo = common::TestGitRepo::init(tmp.path(), "repo");
    let daemon = common::start_test_daemon(&tmp, "t1793-sr-reassign").await;
    let now = common::now_ms();
    let hour = 3_600_000i64;
    let day = 24 * hour;

    let mock = common::MockCli::create(
        tmp.path(),
        "t1793-sr-reassign",
        &[common::MockCliScenario {
            stdout_lines: vec![
                json!({"type":"system","subtype":"init","session_id":"mock-agy-1","model":"orchestrator:carbon-high-orchestrator"}).to_string(),
                json!({"type":"result","subtype":"success","is_error":false,"result":"ok"}).to_string(),
            ],
            ..Default::default()
        }],
    );
    *daemon.rpc_state.dispatch_override.lock().unwrap() = Some(mock.dispatch_options());

    let proj = common::seed_project(&daemon, "t1793-proj", &repo.work);

    let mut codex = common::seed_worker(&daemon, &tmp, "CodexFirst", "openai-compatible", "gpt-6.2-sol", true);
    codex.identity_json = Some(
        json!({
            "loggedIn": true,
            "setupComplete": true,
            "subscriptionType": "plus",
            "availableModels": ["gpt-6.2-sol"]
        })
        .to_string(),
    );
    codex.quota_pacing_json = Some(json!({ "mode": "aggressive" }).to_string());
    daemon.db.update_worker(&codex).unwrap();
    common::seed_quota(
        &daemon,
        &codex.id,
        vec![
            warmstart_protocol::QuotaWindow {
                id: "5h".into(),
                label: "GPT 5h".into(),
                percent: 62.0,
                resets_at: Some(now + 3 * hour),
                group: None,
                duration_ms: Some(5 * hour),
            },
            warmstart_protocol::QuotaWindow {
                id: "7d".into(),
                label: "GPT 7d".into(),
                percent: 25.0,
                resets_at: Some(now + 161 * hour),
                group: None,
                duration_ms: Some(7 * day),
            },
        ],
        now,
    );

    let mut agy = common::seed_worker(
        &daemon,
        &tmp,
        "Antigravity",
        "antigravity-cli",
        "gemini-helium",
        true,
    );
    agy.identity_json = Some(
        json!({
            "loggedIn": true,
            "setupComplete": true,
            "subscriptionType": "Google AI Pro",
            "availableModels": ["gemini-4-neon", "gemini-helium"],
            "discoveredModels": [
                { "id": "gemini-4-neon", "effortLevels": ["high"] },
                { "id": "gemini-helium", "effortLevels": ["high"] }
            ]
        })
        .to_string(),
    );
    agy.pricing_override_json = Some(json!({ "label": "agy-for-googlers", "monthlyUsd": 100 }).to_string());
    agy.quota_pacing_json = Some(json!({ "mode": "front_loaded" }).to_string());
    agy.orchestrator_presets_json = Some(
        json!([
            {
                "id": "orchestrator:carbon-high-orchestrator",
                "label": "Carbon High Orchestrator",
                "plannerModel": "gemini-4-neon",
                "plannerEffort": "high",
                "executorModel": "gemini-helium",
                "executorEffort": "high"
            }
        ])
        .to_string(),
    );
    daemon.db.update_worker(&agy).unwrap();
    common::seed_quota(
        &daemon,
        &agy.id,
        vec![
            warmstart_protocol::QuotaWindow {
                id: "5h:gemini".into(),
                label: "Gemini 5h".into(),
                percent: 14.0,
                resets_at: Some(now + 3 * hour),
                group: Some("gemini".into()),
                duration_ms: Some(5 * hour),
            },
            warmstart_protocol::QuotaWindow {
                id: "weekly:gemini".into(),
                label: "Gemini 7d".into(),
                percent: 32.0,
                resets_at: Some(now + 111 * hour),
                group: Some("gemini".into()),
                duration_ms: Some(7 * day),
            },
        ],
        now,
    );

    common::rpc_ok(
        &daemon,
        "settings.set",
        Some(json!({
            "autoModelTiers": [
                {
                    "tag": "High",
                    "entries": [
                        { "model": "orchestrator:carbon-high-orchestrator", "effort": null },
                        { "model": "gpt-6.2-sol", "effort": "high" }
                    ]
                }
            ]
        })),
    )
    .await;

    let created = common::rpc_ok(
        &daemon,
        "task.create",
        Some(json!({
            "projectId": proj.id,
            "title": "Architecture conversation for t1793",
            "kind": "conversation",
            "notBefore": now + 600_000,
            "constraints": { "modelPolicy": "smart" }
        })),
    )
    .await;
    let tid = created["id"].as_str().unwrap().to_string();

    // Seed an active Epoch 1 with a prior completed run on CodexFirst (making CodexFirst sticky).
    let ep1 = warmstart_daemon::runtime::epoch::ensure_active_epoch(&daemon.rpc_state, &tid, now - 60_000).unwrap();
    let sess_id = format!("s-prev-{}", Uuid::new_v4().simple());
    let run_id = format!("r-prev-{}", Uuid::new_v4().simple());
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into sessions (id, worker_id, adapter_id, transport, cwd, state, model, effort, started_at, closed_at, vendor_session_id, context_tokens)
                 values (?, ?, 'openai-compatible', 'stream', ?, 'closed', 'gpt-6.2-sol', 'high', ?, ?, null, 26000)",
                (&sess_id, &codex.id, repo.work.to_string_lossy().as_ref(), now - 60_000, now - 50_000),
            )?;
            tx.execute(
                "insert into runs (id, task_id, project_id, worker_id, adapter_id, session_id, model, started_at, ended_at, outcome, epoch_id, kind)
                 values (?, ?, ?, ?, 'openai-compatible', ?, 'gpt-6.2-sol', ?, ?, 'completed', ?, 'work')",
                (&run_id, &tid, &proj.id, &codex.id, &sess_id, now - 60_000, now - 50_000, &ep1.id),
            )?;
            Ok(())
        })
        .unwrap();

    // Reassign to Smart Route explicitly -> must record stickyResetAt.
    let reassigned = common::rpc_ok(
        &daemon,
        "task.setWorker",
        Some(json!({ "id": tid, "workerId": null, "modelPolicy": "smart" })),
    )
    .await;
    assert!(
        reassigned["constraints"]["stickyResetAt"].as_i64().is_some(),
        "expected stickyResetAt after reassigning to smart route: {}",
        reassigned["constraints"]
    );

    // Apply a Smart Route decision choosing High (without waiting for an LLM controller),
    // then admit the task to `ready` so the scheduler runs once against the exact seeded state.
    let task_row = daemon.db.get_task(&tid).unwrap().unwrap();
    let ans = validate_smart_route(
        &json!({ "tier": "High", "delegationTiers": ["Low"], "why": "Complex architecture." }),
        &["High".to_string(), "Low".to_string()],
        &[],
    )
    .unwrap();
    apply_smart_route_outcome(&daemon.rpc_state, &task_row, &ans, "controller", None, now);
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update tasks set status = 'ready', not_before = null where id = ?",
                (&tid,),
            )?;
            Ok(())
        })
        .unwrap();

    let _ = run_tick_once(&daemon.rpc_state).unwrap();
    common::wait_until(
        std::time::Duration::from_secs(5),
        "smart route dispatch decision and rationale",
        || {
            daemon
                .db
                .get_task(&tid)
                .ok()
                .flatten()
                .and_then(|t| serde_json::from_str::<Value>(&t.constraints_json).ok())
                .is_some_and(|c| c["smartRoute"]["dispatchWhy"].as_str().is_some())
        },
    )
    .await;

    let (chosen_label, basis): (String, String) = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select chosen_label, basis from routing_decisions where task_id = ? order by decided_at desc limit 1",
                (&tid,),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(chosen_label, "Antigravity");
    assert_eq!(basis, "score");

    let after = daemon.db.get_task(&tid).unwrap().unwrap();
    let constraints: Value = serde_json::from_str(&after.constraints_json).unwrap();
    assert!(constraints.get("stickyResetAt").is_none(), "stickyResetAt should clear after dispatch");
    let sr = &constraints["smartRoute"];
    assert_eq!(sr["workerLabel"], json!("Antigravity"));
    let dispatch_why = sr["dispatchWhy"].as_str().expect("dispatchWhy must be set");
    assert!(
        dispatch_why.starts_with("Picked Antigravity") && dispatch_why.contains("CodexFirst"),
        "unexpected dispatchWhy: {dispatch_why}"
    );

    let msg_text: String = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select text from task_messages where task_id = ? and event = 'smart_route.decided' order by ts desc, id desc limit 1",
                (&tid,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert!(
        msg_text.contains('\n') && msg_text.contains(dispatch_why),
        "expected smart_route.decided message to include dispatchWhy on second line, got: {msg_text}"
    );
}

#[tokio::test]
async fn epoch_rollover_clears_stickiness_and_stale_resumable_rot() {
    let tmp = common::TempDir::new("t1793-epoch-sticky");
    let repo = common::TestGitRepo::init(tmp.path(), "repo");
    let daemon = common::start_test_daemon(&tmp, "t1793-epoch-sticky").await;
    let now = common::now_ms();
    let hour = 3_600_000i64;
    let day = 24 * hour;

    let mock = common::MockCli::create(
        tmp.path(),
        "t1793-epoch-sticky",
        &[common::MockCliScenario {
            stdout_lines: vec![
                json!({"type":"system","subtype":"init","session_id":"mock-agy-ep2","model":"orchestrator:carbon-high-orchestrator"}).to_string(),
                json!({"type":"result","subtype":"success","is_error":false,"result":"ok"}).to_string(),
            ],
            ..Default::default()
        }],
    );
    *daemon.rpc_state.dispatch_override.lock().unwrap() = Some(mock.dispatch_options());

    let proj = common::seed_project(&daemon, "t1793-ep-proj", &repo.work);

    let mut codex = common::seed_worker(&daemon, &tmp, "CodexFirst", "openai-compatible", "gpt-6.2-sol", true);
    codex.identity_json = Some(
        json!({
            "loggedIn": true,
            "setupComplete": true,
            "subscriptionType": "plus",
            "availableModels": ["gpt-6.2-sol"]
        })
        .to_string(),
    );
    daemon.db.update_worker(&codex).unwrap();
    common::seed_quota(
        &daemon,
        &codex.id,
        vec![
            warmstart_protocol::QuotaWindow {
                id: "5h".into(),
                label: "GPT 5h".into(),
                percent: 62.0,
                resets_at: Some(now + 3 * hour),
                group: None,
                duration_ms: Some(5 * hour),
            },
            warmstart_protocol::QuotaWindow {
                id: "7d".into(),
                label: "GPT 7d".into(),
                percent: 25.0,
                resets_at: Some(now + 161 * hour),
                group: None,
                duration_ms: Some(7 * day),
            },
        ],
        now,
    );

    let mut agy = common::seed_worker(
        &daemon,
        &tmp,
        "Antigravity",
        "antigravity-cli",
        "gemini-helium",
        true,
    );
    agy.identity_json = Some(
        json!({
            "loggedIn": true,
            "setupComplete": true,
            "subscriptionType": "Google AI Pro",
            "availableModels": ["gemini-4-neon", "gemini-helium"],
            "discoveredModels": [
                { "id": "gemini-4-neon", "effortLevels": ["high"] },
                { "id": "gemini-helium", "effortLevels": ["high"] }
            ]
        })
        .to_string(),
    );
    agy.pricing_override_json = Some(json!({ "label": "agy-for-googlers", "monthlyUsd": 100 }).to_string());
    agy.quota_pacing_json = Some(json!({ "mode": "front_loaded" }).to_string());
    agy.orchestrator_presets_json = Some(
        json!([
            {
                "id": "orchestrator:carbon-high-orchestrator",
                "label": "Carbon High Orchestrator",
                "plannerModel": "gemini-4-neon",
                "plannerEffort": "high",
                "executorModel": "gemini-helium",
                "executorEffort": "high"
            }
        ])
        .to_string(),
    );
    daemon.db.update_worker(&agy).unwrap();
    common::seed_quota(
        &daemon,
        &agy.id,
        vec![
            warmstart_protocol::QuotaWindow {
                id: "5h:gemini".into(),
                label: "Gemini 5h".into(),
                percent: 14.0,
                resets_at: Some(now + 3 * hour),
                group: Some("gemini".into()),
                duration_ms: Some(5 * hour),
            },
            warmstart_protocol::QuotaWindow {
                id: "weekly:gemini".into(),
                label: "Gemini 7d".into(),
                percent: 32.0,
                resets_at: Some(now + 111 * hour),
                group: Some("gemini".into()),
                duration_ms: Some(7 * day),
            },
        ],
        now,
    );

    common::rpc_ok(
        &daemon,
        "settings.set",
        Some(json!({
            "autoModelTiers": [
                {
                    "tag": "High",
                    "entries": [
                        { "model": "orchestrator:carbon-high-orchestrator", "effort": null },
                        { "model": "gpt-6.2-sol", "effort": "high" }
                    ]
                }
            ]
        })),
    )
    .await;

    let created = common::rpc_ok(
        &daemon,
        "task.create",
        Some(json!({
            "projectId": proj.id,
            "title": "Epoch rollover conversation",
            "kind": "conversation",
            "constraints": { "modelPolicy": "auto", "modelTags": ["High"] }
        })),
    )
    .await;
    let tid = created["id"].as_str().unwrap().to_string();

    // Seed Epoch 1 (closed) with resumable sessions on BOTH workers, then active Epoch 2 (0 runs).
    let ep1_id = format!("ep-closed-{}", Uuid::new_v4().simple());
    let ep2_id = format!("ep-active-{}", Uuid::new_v4().simple());
    let s_agy = format!("s-agy-ep1-{}", Uuid::new_v4().simple());
    let r_agy = format!("r-agy-ep1-{}", Uuid::new_v4().simple());
    let s_codex = format!("s-codex-ep1-{}", Uuid::new_v4().simple());
    let r_codex = format!("r-codex-ep1-{}", Uuid::new_v4().simple());
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into task_epochs (id, task_id, epoch_num, status, trigger, started_at, ended_at)
                 values (?, ?, 1, 'closed', 'initial', ?, ?)",
                (&ep1_id, &tid, now - 300_000, now - 10_000),
            )?;
            tx.execute(
                "insert into task_epochs (id, task_id, epoch_num, status, trigger, started_at)
                 values (?, ?, 2, 'active', 'manual', ?)",
                (&ep2_id, &tid, now - 10_000),
            )?;
            tx.execute(
                "insert into sessions (id, worker_id, adapter_id, transport, cwd, state, model, started_at, closed_at, vendor_session_id, context_tokens)
                 values (?, ?, 'antigravity-cli', 'stream', ?, 'closed', 'orchestrator:carbon-high-orchestrator', ?, ?, 'vs-agy-ep1', 148000)",
                (&s_agy, &agy.id, repo.work.to_string_lossy().as_ref(), now - 240_000, now - 200_000),
            )?;
            tx.execute(
                "insert into runs (id, task_id, project_id, worker_id, adapter_id, session_id, model, started_at, ended_at, outcome, epoch_id, kind)
                 values (?, ?, ?, ?, 'antigravity-cli', ?, 'orchestrator:carbon-high-orchestrator', ?, ?, 'ended', ?, 'work')",
                (&r_agy, &tid, &proj.id, &agy.id, &s_agy, now - 240_000, now - 200_000, &ep1_id),
            )?;
            tx.execute(
                "insert into sessions (id, worker_id, adapter_id, transport, cwd, state, model, effort, started_at, closed_at, vendor_session_id, context_tokens)
                 values (?, ?, 'openai-compatible', 'stream', ?, 'closed', 'gpt-6.2-sol', 'high', ?, ?, 'vs-codex-ep1', 150000)",
                (&s_codex, &codex.id, repo.work.to_string_lossy().as_ref(), now - 120_000, now - 60_000),
            )?;
            tx.execute(
                "insert into runs (id, task_id, project_id, worker_id, adapter_id, session_id, model, started_at, ended_at, outcome, epoch_id, kind)
                 values (?, ?, ?, ?, 'openai-compatible', ?, 'gpt-6.2-sol', ?, ?, 'completed', ?, 'work')",
                (&r_codex, &tid, &proj.id, &codex.id, &s_codex, now - 120_000, now - 60_000, &ep1_id),
            )?;
            Ok(())
        })
        .unwrap();

    let _ = run_tick_once(&daemon.rpc_state).unwrap();
    common::wait_until(
        std::time::Duration::from_secs(5),
        "epoch rollover routing decision",
        || {
            daemon
                .db
                .read(|conn| {
                    let n: i64 = conn.query_row(
                        "select count(*) from routing_decisions where task_id = ?",
                        (&tid,),
                        |r| r.get(0),
                    )?;
                    Ok(n > 0)
                })
                .unwrap_or(false)
        },
    )
    .await;

    let (chosen_label, basis, warm, cands_json): (String, String, i64, String) = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select chosen_label, basis, warm, candidates_json from routing_decisions where task_id = ? order by decided_at desc limit 1",
                (&tid,),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        })
        .unwrap();
    assert_ne!(basis, "sticky");
    assert_eq!(warm, 0);
    assert_eq!(chosen_label, "Antigravity");

    let cands: Vec<Value> = serde_json::from_str(&cands_json).unwrap();
    for cand in &cands {
        let terms = cand["terms"].as_array().unwrap();
        let held = terms.iter().find(|t| t["name"] == "contextHeld").unwrap();
        let rot = terms.iter().find(|t| t["name"] == "contextRot").unwrap();
        assert_eq!(held["value"].as_f64().unwrap(), 0.0, "candidate leaked Epoch 1 session: {cand}");
        assert_eq!(rot["value"].as_f64().unwrap(), 0.0, "candidate leaked Epoch 1 rot: {cand}");
    }
}
