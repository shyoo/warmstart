use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tower::ServiceExt;
use warmstart_db::{Db, NewProject, NewTask};
use warmstart_remote::config::{
    load_remote_config, remote_projects, set_remote_project, RemoteBind, RemoteListenerInfo,
    TailscaleStatus,
};
use warmstart_remote::desktoppolicy::{
    accepts_rpc_version, desktop_gate, desktop_refusal, DesktopGateResult, DesktopRequestFacts,
    RPC_VERSION, RPC_VERSION_HEADER,
};
use warmstart_remote::devices::{
    list_push_subscriptions, list_remote_devices, mint_device, revoke_device, subscribe_push,
    verify_device, verify_token_hash, PushSubscription, RemoteDeviceKind,
};
use warmstart_remote::pairing::{PairingRateLimiter, PairingStore};
use warmstart_remote::policy::{
    event_socket_token, in_scope, is_remote_allowed, remote_event_class, remote_event_task_id,
    remote_method_access, remote_scope_of, RemoteAccess, RemoteEventClass, RemoteScope,
};
use warmstart_remote::server::{
    build_router, spawn_ephemeral_loopback, static_content_type, RemoteServerConfig,
    RemoteServerState, RpcDispatcher,
};
use warmstart_remote::state::RemoteStateManager;
use warmstart_remote::{RemoteError, MAX_REMOTE_BODY_BYTES};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart_remote_{label}_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open_temp_db(dir: &TempDir) -> Arc<Db> {
    Arc::new(Db::open(dir.path().join("remote.sqlite")).expect("open temp db"))
}

fn seed_project(db: &Db, id: &str, name: &str) {
    db.insert_project(&NewProject {
        id: id.into(),
        name: name.into(),
        root: format!("C:/tmp/{id}"),
        vcs: "git".into(),
        created_at: 1000,
    })
    .expect("insert project");
}

fn seed_task(db: &Db, id: &str, seq: i64, project_id: &str) {
    db.insert_task(&NewTask {
        id: id.into(),
        seq,
        title: format!("task {seq}"),
        status: "ready".into(),
        created_by_json: r#"{"kind":"human"}"#.into(),
        mandate_json: "{}".into(),
        budget_json: "{}".into(),
        created_at: 1000,
        updated_at: 1000,
        project_id: Some(project_id.into()),
        parent_task_id: None,
        not_before: None,
        deadline: None,
    })
    .expect("insert task");
}

struct MockDispatcher;

impl RpcDispatcher for MockDispatcher {
    fn has_method(&self, method: &str) -> bool {
        matches!(
            method,
            "health"
                | "project.list"
                | "task.list"
                | "task.get"
                | "session.write"
                | "daemon.shutdown"
                | "daemon.stop"
                | "agent.complete"
                | "project.poolStorage"
                | "remote.setEnabled"
        )
    }

    fn call(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<Value, String>> + Send + '_>> {
        let method = method.to_string();
        Box::pin(async move {
            match method.as_str() {
                "health" => Ok(json!({ "ok": true })),
                "project.list" => Ok(json!([
                    { "id": "p-open", "name": "Open" },
                    { "id": "p-closed", "name": "Closed" },
                ])),
                "task.list" => Ok(json!([
                    { "id": "t-open", "projectId": "p-open" },
                    { "id": "t-closed", "projectId": "p-closed" },
                ])),
                "task.get" => Ok(json!({
                    "id": params.and_then(|p| p.get("id").and_then(Value::as_str).map(ToOwned::to_owned)),
                })),
                "session.write" => Ok(json!({ "written": true })),
                other => Err(format!("unexpected dispatch: {other}")),
            }
        })
    }
}

fn create_mobile_dir(base: &Path) -> PathBuf {
    let mobile = base.join("mobile");
    let assets = mobile.join("assets");
    fs::create_dir_all(&assets).unwrap();
    fs::write(mobile.join("index.html"), "<!doctype html><html><body>PWA</body></html>").unwrap();
    fs::write(mobile.join("sw.js"), "self.addEventListener('fetch', () => {});").unwrap();
    fs::write(mobile.join("manifest.webmanifest"), r#"{"name":"Warmstart"}"#).unwrap();
    fs::write(assets.join("app.js"), "console.log('ok');").unwrap();
    fs::write(assets.join("app.css"), "body{}").unwrap();
    fs::write(assets.join("font.woff2"), b"WOFF2DATA").unwrap();
    fs::write(assets.join("font.woff"), b"WOFFDATA").unwrap();
    fs::write(base.join("secret.txt"), "TOP-SECRET").unwrap();
    mobile
}

async fn read_json(resp: axum::response::Response) -> (StatusCode, Value) {
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), MAX_REMOTE_BODY_BYTES + 1024)
        .await
        .expect("read response body");
    let val = serde_json::from_slice(&bytes).expect("parse response json");
    (status, val)
}

#[test]
fn device_tokens_are_hashed_redacted_and_hard_deleted_on_revocation() {
    let dir = TempDir::new("devices");
    let db = open_temp_db(&dir);

    let minted = mint_device(&db, "My Phone", RemoteDeviceKind::Phone, 1000).unwrap();
    assert_eq!(minted.token.len(), 64);

    // Debug output MUST redact token.
    let debug_str = format!("{minted:?}");
    assert!(!debug_str.contains(&minted.token));
    assert!(debug_str.contains("[REDACTED]"));

    // Database MUST store only the SHA-256 hash, never the raw token.
    let stored_hash: String = db
        .read(|conn| {
            let mut stmt = conn.prepare("select token_hash from remote_devices where id = ?")?;
            let mut rows = stmt.query((&minted.device.id,))?;
            Ok(rows.next()?.unwrap().get(0)?)
        })
        .unwrap();
    assert!(!stored_hash.contains(&minted.token));
    assert!(verify_token_hash(&stored_hash, &minted.token));
    assert!(!verify_token_hash(&stored_hash, "wrong-token"));

    assert_eq!(
        verify_device(&db, &minted.token).unwrap().unwrap().id,
        minted.device.id
    );
    assert!(verify_device(&db, "bad").unwrap().is_none());

    // Attach a push subscription and verify revocation removes both device and subscription.
    subscribe_push(
        &db,
        &minted.device.id,
        &PushSubscription {
            endpoint: "https://push.example/sub1".into(),
            p256dh: "pk".into(),
            auth: "auth".into(),
        },
        1010,
    )
    .unwrap();
    assert_eq!(list_push_subscriptions(&db).unwrap().len(), 1);

    assert!(revoke_device(&db, &minted.device.id).unwrap());
    assert!(verify_device(&db, &minted.token).unwrap().is_none());
    assert!(list_remote_devices(&db).unwrap().is_empty());
    assert!(list_push_subscriptions(&db).unwrap().is_empty());

    // Legacy tombstoned row (revoked_at IS NOT NULL) must neither list nor verify.
    let legacy = mint_device(&db, "Old Phone", RemoteDeviceKind::Phone, 1020).unwrap();
    db.write(|tx| {
        tx.execute(
            "update remote_devices set revoked_at = ? where id = ?",
            (1025i64, &legacy.device.id),
        )?;
        Ok(())
    })
    .unwrap();
    assert!(list_remote_devices(&db).unwrap().is_empty());
    assert!(verify_device(&db, &legacy.token).unwrap().is_none());
}

#[test]
fn pairing_codes_are_single_use_expiring_kind_isolated_and_rate_limited() {
    let dir = TempDir::new("pairing");
    let db = open_temp_db(&dir);
    let store = PairingStore::with_ttl(1000);

    // Phone code redeemed once; replay fails.
    let phone = store.issue(100, RemoteDeviceKind::Phone);
    assert_eq!(phone.code.len(), 8);
    // Wrong kind fails WITHOUT spending the phone code.
    assert!(store
        .redeem(&db, &phone.code, "Sneaky", "1.2.3.4", 150, RemoteDeviceKind::Desktop)
        .unwrap()
        .is_none());
    let redeemed = store
        .redeem(&db, &phone.code.to_lowercase(), "Phone", "1.2.3.4", 150, RemoteDeviceKind::Phone)
        .unwrap()
        .expect("phone code must remain unspent");
    assert_eq!(redeemed.device.kind, RemoteDeviceKind::Phone);
    // Replay refused.
    assert!(store
        .redeem(&db, &phone.code, "Replay", "1.2.3.4", 151, RemoteDeviceKind::Phone)
        .unwrap()
        .is_none());

    // Expiry refused.
    let expiring = store.issue(200, RemoteDeviceKind::Desktop);
    assert!(store
        .redeem(
            &db,
            &expiring.code,
            "Late",
            "1.2.3.4",
            expiring.expires_at + 1,
            RemoteDeviceKind::Desktop
        )
        .unwrap()
        .is_none());

    // Rate limiter triggers after 5 failures within window.
    let limiter = PairingRateLimiter::with_limits(5, 60_000);
    for i in 0..4 {
        limiter.record_failure("10.0.0.1", 1000 + i);
        assert!(!limiter.is_limited("10.0.0.1", 1000 + i));
    }
    limiter.record_failure("10.0.0.1", 1005);
    assert!(limiter.is_limited("10.0.0.1", 1010));
    assert!(!limiter.is_limited("10.0.0.1", 62_000));
}

#[test]
fn state_manager_handles_remote_admin_surface() {
    let dir = TempDir::new("state");
    let db = open_temp_db(&dir);
    seed_project(&db, "p1", "Alpha");
    let mgr = RemoteStateManager::new(db.clone());

    let initial = mgr.status().unwrap();
    assert!(!initial.enabled);
    assert!(!initial.desktops_enabled);
    assert_eq!(initial.bind, RemoteBind::Tailscale);
    assert_eq!(initial.projects.len(), 1);
    assert!(!initial.projects[0].enabled);

    let s = mgr.set_enabled(true, 1000).unwrap();
    assert!(s.enabled);
    let s = mgr.set_bind(RemoteBind::Loopback, Some(9123), 1001).unwrap();
    assert_eq!(s.bind, RemoteBind::Loopback);
    assert_eq!(s.port, 9123);
    assert!(mgr.set_bind(RemoteBind::Lan, Some(0), 1002).is_err());

    let s = mgr.set_project("p1", true, 1003).unwrap();
    assert!(s.projects[0].enabled);
    assert!(remote_projects(&db).unwrap().contains("p1"));
    assert!(matches!(
        mgr.set_project("missing", true, 1004),
        Err(RemoteError::NotFound(_))
    ));

    // Desktop pairing refused while desktops_enabled is off.
    assert!(matches!(
        mgr.pairing_code(RemoteDeviceKind::Desktop, 1005),
        Err(RemoteError::Forbidden(_))
    ));
    mgr.set_desktops_enabled(true, 1006).unwrap();
    // Desktop pairing still refused without HTTPS URL.
    assert!(matches!(
        mgr.pairing_code(RemoteDeviceKind::Desktop, 1007),
        Err(RemoteError::Forbidden(_))
    ));

    // Install recheck hook returning TLS tailnet URL.
    mgr.set_recheck_hook(Arc::new(|cfg| RemoteListenerInfo {
        listening: true,
        secure: true,
        urls: vec![format!("https://host.tail.ts.net:{}", cfg.port)],
        tailscale: Some(TailscaleStatus {
            installed: true,
            hostname: Some("host.tail.ts.net".into()),
            cert_available: true,
            error: None,
            cert_error: None,
            cert_timed_out: false,
        }),
    }));
    let rechecked = mgr.recheck().unwrap();
    assert!(rechecked.listening && rechecked.secure);

    let dcode = mgr.pairing_code(RemoteDeviceKind::Desktop, 1008).unwrap();
    assert!(dcode.url.starts_with("https://host.tail.ts.net:9123/#/desktop-pair?code="));
    let pcode = mgr.pairing_code(RemoteDeviceKind::Phone, 1009).unwrap();
    assert!(pcode.url.starts_with("https://host.tail.ts.net:9123/#/pair?code="));

    let cfg = load_remote_config(&db).unwrap();
    assert!(cfg.enabled && cfg.desktops_enabled);
}

#[test]
fn policy_and_desktop_policy_fail_closed_and_match_ts_rules() {
    // Strictly denied host-local destructive/storage/admin methods.
    for denied in [
        "project.poolStorage",
        "project.poolSizes",
        "project.pruneWorktrees",
        "project.setPostLanding",
        "daemon.shutdown",
        "daemon.stop",
        "session.write",
        "session.backscroll",
        "task.delete",
        "task.page",
        "worker.create",
        "worker.warmUsage",
        "settings.set",
        "remote.status",
        "remote.setEnabled",
        "remote.setDesktopsEnabled",
        "remote.setBind",
        "remote.setProject",
        "remote.pairingCode",
        "remote.revokeDevice",
        "agent.taskRead",
        "agent.complete",
    ] {
        assert_eq!(
            remote_method_access(denied),
            Some(RemoteAccess::Deny),
            "expected {denied} to be denied"
        );
        assert!(!is_remote_allowed(denied));
    }

    // Unknown methods fail closed.
    assert_eq!(remote_method_access("totally.unknown"), None);
    assert!(!is_remote_allowed("totally.unknown"));

    // Exact scope definitions.
    assert_eq!(
        remote_scope_of("question.forTask"),
        Some(RemoteScope::Task { param: "taskId" })
    );
    assert_eq!(
        remote_scope_of("task.list"),
        Some(RemoteScope::Project {
            param: "projectId",
            required: false
        })
    );
    assert_eq!(
        remote_scope_of("task.create"),
        Some(RemoteScope::Project {
            param: "projectId",
            required: true
        })
    );
    assert_eq!(
        remote_scope_of("question.answer"),
        Some(RemoteScope::Question { param: "id" })
    );
    assert_eq!(
        remote_scope_of("approval.answer"),
        Some(RemoteScope::Approval { param: "id" })
    );

    // Event socket token precedence.
    assert_eq!(
        event_socket_token(Some("Bearer abc"), Some("/remote/events?token=xyz")),
        Some("abc".into())
    );
    assert_eq!(
        event_socket_token(None, Some("/remote/events?token=xyz%201")),
        Some("xyz 1".into())
    );
    assert_eq!(
        event_socket_token(Some("Basic foo"), Some("/remote/events?token=xyz")),
        Some("xyz".into())
    );
    assert_eq!(event_socket_token(None, Some("/remote/events?token=")), None);

    // Event classification fails closed.
    assert_eq!(remote_event_class("session.data"), RemoteEventClass::Never);
    assert_eq!(remote_event_class("nonexistent.event"), RemoteEventClass::Never);
    assert_eq!(remote_event_class("quota.changed"), RemoteEventClass::Fleet);
    assert_eq!(
        remote_event_task_id(&json!({ "type": "run.changed", "run": { "taskId": "t42" } })),
        Some("t42")
    );

    // Desktop policy parity + exceptions.
    for m in ["session.write", "worker.create", "settings.set", "task.delete", "project.add"] {
        assert_eq!(desktop_refusal(m), None);
    }
    assert!(desktop_refusal("daemon.shutdown").is_some());
    assert!(desktop_refusal("daemon.stop").is_some());
    assert!(desktop_refusal("remote.subscribe").is_some());
    assert!(desktop_refusal("agent.complete").is_some());

    assert_eq!(accepts_rpc_version(RPC_VERSION, Some("1")), Some(1));
    assert_eq!(accepts_rpc_version(RPC_VERSION, Some("2")), None);
    assert_eq!(accepts_rpc_version(RPC_VERSION, None), None);

    assert_eq!(
        desktop_gate(&DesktopRequestFacts {
            desktops_enabled: true,
            encrypted: true,
            rpc_version: Some("1"),
        }),
        DesktopGateResult::Ok { version: 1 }
    );
    assert!(matches!(
        desktop_gate(&DesktopRequestFacts {
            desktops_enabled: false,
            encrypted: true,
            rpc_version: Some("1"),
        }),
        DesktopGateResult::Refused { status: 403, .. }
    ));
    assert!(matches!(
        desktop_gate(&DesktopRequestFacts {
            desktops_enabled: true,
            encrypted: false,
            rpc_version: Some("1"),
        }),
        DesktopGateResult::Refused { status: 403, .. }
    ));
    assert!(matches!(
        desktop_gate(&DesktopRequestFacts {
            desktops_enabled: true,
            encrypted: true,
            rpc_version: Some("99"),
        }),
        DesktopGateResult::Refused { status: 426, .. }
    ));

    // Database-backed in_scope check.
    let dir = TempDir::new("scope_db");
    let db = open_temp_db(&dir);
    seed_project(&db, "p-on", "On");
    seed_project(&db, "p-off", "Off");
    set_remote_project(&db, "p-on", true, 1000).unwrap();
    seed_task(&db, "t-on", 1, "p-on");
    seed_task(&db, "t-off", 2, "p-off");
    assert!(in_scope(&db, "task.get", Some(&json!({ "id": "t-on" }))).unwrap());
    assert!(!in_scope(&db, "task.get", Some(&json!({ "id": "t-off" }))).unwrap());
    assert!(!in_scope(&db, "unknown.rpc", Some(&json!({ "id": "t-on" }))).unwrap());
}

#[tokio::test]
async fn axum_router_enforces_auth_policy_body_limit_and_static_security() {
    let dir = TempDir::new("axum");
    let db = open_temp_db(&dir);
    seed_project(&db, "p-open", "Open");
    seed_project(&db, "p-closed", "Closed");
    seed_task(&db, "t-open", 1, "p-open");
    seed_task(&db, "t-closed", 2, "p-closed");

    let mobile_dir = create_mobile_dir(dir.path());
    let mgr = Arc::new(RemoteStateManager::new(db.clone()));
    mgr.set_enabled(true, 1000).unwrap();
    mgr.set_project("p-open", true, 1001).unwrap();

    let state = Arc::new(RemoteServerState::new(
        mgr.clone(),
        Arc::new(MockDispatcher),
        RemoteServerConfig {
            mobile_dir: Some(mobile_dir),
            app_version: "0.3.18".into(),
            encrypted: false,
        },
    ));
    let app = build_router(state.clone());

    // 1. Public /remote/hello
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/remote/hello")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = read_json(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["app"], "warmstart");
    assert_eq!(body["rpc"]["min"], 1);

    // 2. Pair a phone via POST /remote/pair
    let code = mgr
        .pairing_code(RemoteDeviceKind::Phone, warmstart_remote::now_ms())
        .unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/remote/pair")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "code": code.code, "label": "Phone" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, paired) = read_json(resp).await;
    assert_eq!(status, StatusCode::OK);
    let phone_token = paired["token"].as_str().unwrap().to_string();

    // 3. Unauthenticated RPC -> 401
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/remote/rpc")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "id": 1, "method": "health" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 4. Oversized body (> 4 MB) -> clean HTTP 413 JSON
    let oversized = vec![b'a'; MAX_REMOTE_BODY_BYTES + 1];
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/remote/rpc")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, oversized.len())
                .header(header::AUTHORIZATION, format!("Bearer {phone_token}"))
                .body(Body::from(oversized))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, err) = read_json(resp).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(err["error"], "request body too large");

    // 5. Denied phone RPCs -> 403 JSON
    for denied in ["project.poolStorage", "daemon.shutdown", "daemon.stop", "remote.setEnabled"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/remote/rpc")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, format!("Bearer {phone_token}"))
                    .body(Body::from(json!({ "id": 2, "method": denied }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, _) = read_json(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "expected 403 for {denied}");
    }

    // 6. Unknown RPC -> 404 JSON (fail closed)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/remote/rpc")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {phone_token}"))
                .body(Body::from(
                    json!({ "id": 3, "method": "does.not.exist" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // 7. Project scoping & list filtering
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/remote/rpc")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {phone_token}"))
                .body(Body::from(
                    json!({ "id": 4, "method": "task.get", "params": { "id": "t-closed" } })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/remote/rpc")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {phone_token}"))
                .body(Body::from(
                    json!({ "id": 5, "method": "project.list" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = read_json(resp).await;
    assert_eq!(status, StatusCode::OK);
    let projects = body["result"].as_array().unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0]["id"], "p-open");

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/remote/rpc")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {phone_token}"))
                .body(Body::from(
                    json!({ "id": 6, "method": "task.list" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = read_json(resp).await;
    assert_eq!(status, StatusCode::OK);
    let tasks = body["result"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["id"], "t-open");

    // 8. Static MIME types and cache headers (including .woff2 and .woff per t1416)
    assert_eq!(static_content_type("assets/google-sans-flex.woff2"), "font/woff2");
    assert_eq!(static_content_type("assets/font.woff"), "font/woff");

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/font.woff2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "font/woff2");
    assert_eq!(
        resp.headers()[header::CACHE_CONTROL],
        "public, max-age=31536000, immutable"
    );

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/font.woff")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "font/woff");

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/manifest.webmanifest")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()[header::CONTENT_TYPE],
        "application/manifest+json; charset=utf-8"
    );
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-cache");

    // 9. Path traversal strictly blocked (403 Forbidden)
    for evil in [
        "/../secret.txt",
        "/%2e%2e/secret.txt",
        "/assets/../../secret.txt",
        "/assets/%2e%2e/%2e%2e/secret.txt",
    ] {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(evil).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "expected 403 for {evil}");
    }

    // 10. Unknown /remote/* path returns 404 JSON, never SPA index.html
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/remote/unknown")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/json");

    // 11. Revoked device token immediately loses access (401)
    let devices = list_remote_devices(&db).unwrap();
    mgr.revoke_device(&devices[0].id).unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/remote/health")
                .header(header::AUTHORIZATION, format!("Bearer {phone_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 12. Desktop RPC over TLS + RPC header
    mgr.set_desktops_enabled(true, 1020).unwrap();
    let desktop = mint_device(&db, "Laptop", RemoteDeviceKind::Desktop, 1021).unwrap();
    let tls_state = Arc::new(RemoteServerState::new(
        mgr.clone(),
        Arc::new(MockDispatcher),
        RemoteServerConfig {
            mobile_dir: None,
            app_version: "0.3.18".into(),
            encrypted: true,
        },
    ));
    let tls_app = build_router(tls_state);

    // Plain HTTP listener rejects desktop token with 403.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/remote/rpc")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {}", desktop.token))
                .header(RPC_VERSION_HEADER, "1")
                .body(Body::from(
                    json!({ "id": 10, "method": "session.write" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // TLS listener without RPC version header returns 426.
    let resp = tls_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/remote/rpc")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {}", desktop.token))
                .body(Body::from(
                    json!({ "id": 11, "method": "session.write" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UPGRADE_REQUIRED);

    // TLS listener with RPC version 1 allows parity method `session.write`.
    let resp = tls_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/remote/rpc")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {}", desktop.token))
                .header(RPC_VERSION_HEADER, "1")
                .body(Body::from(
                    json!({ "id": 12, "method": "session.write" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, body) = read_json(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"]["written"], true);

    // TLS listener denies `daemon.shutdown`, `daemon.stop`, and `agent.complete`.
    for denied in ["daemon.shutdown", "daemon.stop", "agent.complete"] {
        let resp = tls_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/remote/rpc")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, format!("Bearer {}", desktop.token))
                    .header(RPC_VERSION_HEADER, "1")
                    .body(Body::from(json!({ "id": 13, "method": denied }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "desktop must deny {denied}");
    }

    // Missing mobile_dir -> 503 plain text.
    let resp = tls_app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn ephemeral_loopback_tcp_serves_hello_assets_and_authenticated_rpc() {
    let dir = TempDir::new("tcp");
    let db = open_temp_db(&dir);
    let mobile_dir = create_mobile_dir(dir.path());
    let mgr = Arc::new(RemoteStateManager::new(db.clone()));
    mgr.set_enabled(true, 1000).unwrap();
    let phone = mint_device(&db, "Loopback Phone", RemoteDeviceKind::Phone, 1001).unwrap();

    let state = Arc::new(RemoteServerState::new(
        mgr,
        Arc::new(MockDispatcher),
        RemoteServerConfig {
            mobile_dir: Some(mobile_dir),
            app_version: "0.3.18".into(),
            encrypted: false,
        },
    ));
    let (addr, handle) = spawn_ephemeral_loopback(state).await.unwrap();

    // 1. GET /remote/hello
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET /remote/hello HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).await.unwrap();
    assert!(resp.starts_with("HTTP/1.1 200 OK"));
    assert!(resp.contains("\"app\":\"warmstart\""));

    // 2. GET /assets/font.woff2
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET /assets/font.woff2 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut resp_bytes = Vec::new();
    stream.read_to_end(&mut resp_bytes).await.unwrap();
    let resp_text = String::from_utf8_lossy(&resp_bytes);
    assert!(resp_text.starts_with("HTTP/1.1 200 OK"));
    assert!(resp_text.to_ascii_lowercase().contains("content-type: font/woff2"));
    assert!(resp_text.contains("WOFF2DATA"));

    // 3. Authenticated POST /remote/rpc health
    let body = json!({ "id": 7, "method": "health" }).to_string();
    let req = format!(
        "POST /remote/rpc HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        phone.token,
        body
    );
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).await.unwrap();
    assert!(resp.starts_with("HTTP/1.1 200 OK"));
    assert!(resp.contains("\"ok\":true"));

    handle.abort();
}
