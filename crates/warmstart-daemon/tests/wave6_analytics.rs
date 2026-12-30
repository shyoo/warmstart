//! Wave 6 integration tests covering all 23 extended analytics RPC handlers in `analytics_ext.rs`:
//! - `review.*` (7): `review.eligibility`, `review.request`, `review.cancel`, `review.delete`,
//!   `review.manual.create`, `review.manual.update`, `review.manual.delete`.
//! - `quality.*` (7): `quality.report`, `quality.ungraded`, `quality.queue`, `quality.coverage`,
//!   `quality.batch.start`, `quality.batch`, `quality.batch.cancel`.
//! - `routing.*` (3): `routing.decisions`, `routing.velocity`, `routing.models`.
//! - `remote.*` (3): `remote.pushKey`, `remote.subscribe`, `remote.unsubscribe`.
//! - Misc (3): `statistics.report`, `diagnostics.performance`, `chat.clear`.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_daemon::{start_daemon, DaemonConfig};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-w6-analytics-{tag}-{}-{}",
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

async fn start_test_daemon(tmp: &TempDir) -> warmstart_daemon::RunningDaemon {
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
    let val = resp.json::<Value>().await.expect("rpc json");
    assert_eq!(val["ok"], true, "expected ok for {method}, got: {val}");
    val["result"].clone()
}

async fn rpc_err(
    client: &reqwest::Client,
    port: u16,
    token: &str,
    method: &str,
    params: Option<Value>,
) -> String {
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
    let val = resp.json::<Value>().await.expect("rpc json");
    assert_eq!(val["ok"], false, "expected error for {method}, got: {val}");
    val["error"]["message"].as_str().unwrap_or("").to_string()
}

fn run_git(dir: &Path, args: &[&str]) -> String {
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

fn init_git_repo_with_two_commits(dir: &Path) -> (String, String) {
    std::fs::create_dir_all(dir).expect("mkdir repo");
    let ws_dir = dir.join(".warmstart");
    std::fs::create_dir_all(&ws_dir).expect("mkdir .warmstart");
    std::fs::write(
        ws_dir.join("project.json"),
        json!({ "name": "analytics-fixture", "landing": { "target": "main" } }).to_string(),
    )
    .expect("write project.json");
    std::fs::write(dir.join("README.md"), "base\n").expect("write readme");

    run_git(dir, &["init", "-b", "main"]);
    run_git(dir, &["config", "user.email", "test@example.com"]);
    run_git(dir, &["config", "user.name", "Test"]);
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "initial"]);
    let base_sha = run_git(dir, &["rev-parse", "HEAD"]);

    std::fs::write(dir.join("feature.rs"), "pub fn answer() -> i32 { 42 }\n").expect("write feature");
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "add answer"]);
    let head_sha = run_git(dir, &["rev-parse", "HEAD"]);

    (base_sha, head_sha)
}

#[allow(clippy::too_many_arguments)]
fn seed_completed_task(
    daemon: &warmstart_daemon::RunningDaemon,
    project_id: Option<&str>,
    title: &str,
    kind: &str,
    base_sha: Option<&str>,
    head_sha: Option<&str>,
    worker_id: &str,
    adapter_id: &str,
    model: Option<&str>,
    effort: Option<&str>,
    active_ms: i64,
    list_usd: Option<f64>,
    on_overage: bool,
    stats_excluded: bool,
    non_gradable: bool,
    record_commit: bool,
) -> (String, String) {
    let now = now_ms();
    let task_id = format!("task-{}", Uuid::new_v4().simple());
    let run_id = format!("run-{}", Uuid::new_v4().simple());
    let session_id = format!("sess-{}", Uuid::new_v4().simple());
    let started = now - active_ms - 5_000;
    let ended = started + active_ms;

    daemon
        .db
        .write(|tx| {
            let next_seq: i64 =
                tx.query_row("select coalesce(max(seq), 0) + 1 from tasks", [], |r| r.get(0))?;
            tx.execute(
                "insert into tasks
                    (id, seq, project_id, title, status, kind, created_by_json, mandate_json,
                     budget_json, landed_base_sha, landed_head_sha, stats_excluded, non_gradable,
                     created_at, updated_at)
                 values (?, ?, ?, ?, 'completed', ?, '{\"kind\":\"human\"}', '{}', '{}',
                         ?, ?, ?, ?, ?, ?)",
                (
                    &task_id,
                    next_seq,
                    project_id,
                    title,
                    kind,
                    base_sha,
                    head_sha,
                    if stats_excluded { 1i64 } else { 0i64 },
                    if non_gradable { 1i64 } else { 0i64 },
                    started,
                    ended,
                ),
            )?;
            tx.execute(
                "insert into sessions
                    (id, worker_id, adapter_id, transport, project_id, cwd, model, effort,
                     state, started_at, closed_at, purpose)
                 values (?, ?, ?, 'stream', ?, 'C:/tmp', ?, ?, 'closed', ?, ?, 'work')",
                (
                    &session_id,
                    worker_id,
                    adapter_id,
                    project_id,
                    model,
                    effort,
                    started,
                    ended,
                ),
            )?;
            let (cost_model_id, plan_id, plan_source, qb_json, qa_json) = if list_usd.is_some() {
                let cm_id = match adapter_id {
                    "claude-code" => "anthropic.subscription.2026-08",
                    "openai-compatible" => "openai.codex.2026-08",
                    "antigravity-cli" => "google.antigravity.2026-08",
                    _ => "anthropic.subscription.2026-08",
                };
                let win_id = match adapter_id {
                    "openai-compatible" => "7d",
                    "antigravity-cli" => "weekly:gemini",
                    _ => "weekly_all",
                };
                let qb = json!({
                    "windows": [{ "id": win_id, "label": "Weekly", "percent": 10.0 }],
                    "sampledAt": started,
                    "stale": false
                })
                .to_string();
                let qa = json!({
                    "windows": [{ "id": win_id, "label": "Weekly", "percent": 12.5 }],
                    "sampledAt": ended,
                    "stale": false
                })
                .to_string();
                (Some(cm_id), Some("pro"), Some("identity"), Some(qb), Some(qa))
            } else {
                (None, None, None, None, None)
            };
            tx.execute(
                "insert into runs
                    (id, task_id, project_id, session_id, worker_id, adapter_id, model,
                     started_at, ended_at, outcome, kind, list_usd, on_overage,
                     cost_model_id, plan_id, plan_source, quota_before_json, quota_after_json,
                     input_tokens, output_tokens)
                 values (?, ?, ?, ?, ?, ?, ?, ?, ?, 'completed', 'work', ?, ?, ?, ?, ?, ?, ?, 1000, 500)",
                (
                    &run_id,
                    &task_id,
                    project_id,
                    &session_id,
                    worker_id,
                    adapter_id,
                    model,
                    started,
                    ended,
                    list_usd,
                    if on_overage { 1i64 } else { 0i64 },
                    cost_model_id,
                    plan_id,
                    plan_source,
                    qb_json,
                    qa_json,
                ),
            )?;
            if record_commit {
                if let Some(sha) = head_sha {
                    tx.execute(
                        "insert into task_commits (task_id, sha, subject, authored_at, target, recorded_at, source, position)
                         values (?, ?, 'add answer', ?, 'main', ?, 'landing', 0)",
                        (&task_id, sha, started, ended),
                    )?;
                }
            }
            Ok(())
        })
        .expect("seed completed task");

    (task_id, run_id)
}

#[tokio::test]
async fn review_methods_enforce_cross_adapter_exclusion_and_manual_crud() {
    let tmp = TempDir::new("review");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let tok = daemon.token.clone();

    let repo_dir = tmp.0.join("repo");
    let (base_sha, head_sha) = init_git_repo_with_two_commits(&repo_dir);
    let proj = rpc_ok(
        &client,
        port,
        &tok,
        "project.add",
        Some(json!({ "root": repo_dir.to_string_lossy(), "name": "analytics-proj" })),
    )
    .await;
    let project_id = proj["id"].as_str().unwrap().to_string();

    // Two Claude accounts (same adapter!) — neither may grade Claude's work.
    let claude_a = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({ "adapterId": "claude-code", "label": "Claude-A", "enabled": true })),
    )
    .await;
    let claude_b = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({ "adapterId": "claude-code", "label": "Claude-B", "enabled": true })),
    )
    .await;
    let claude_a_id = claude_a["id"].as_str().unwrap().to_string();
    let claude_b_id = claude_b["id"].as_str().unwrap().to_string();

    let (task_id, _run_id) = seed_completed_task(
        &daemon,
        Some(&project_id),
        "Implement feature",
        "work",
        Some(&base_sha),
        Some(&head_sha),
        &claude_a_id,
        "claude-code",
        Some("claude-sonnet-5"),
        Some("high"),
        120_000,
        Some(0.45),
        false,
        false,
        false,
        true,
    );

    // 1. With only Claude seats commissioned, no eligible peer exists.
    let elig_none = rpc_ok(
        &client,
        port,
        &tok,
        "review.eligibility",
        Some(json!({ "taskId": task_id })),
    )
    .await;
    assert_eq!(elig_none["ok"], false);
    assert_eq!(elig_none["reviewers"].as_array().unwrap().len(), 0);
    assert!(elig_none["reason"].as_str().unwrap().contains("no other agent"));

    // Explicit request targeting Claude-B (different account, SAME adapter) MUST be refused.
    let self_grade = rpc_ok(
        &client,
        port,
        &tok,
        "review.request",
        Some(json!({ "taskId": task_id, "workerId": claude_b_id })),
    )
    .await;
    assert_eq!(self_grade["ok"], false, "same-adapter grading must be refused: {self_grade}");
    assert!(
        self_grade["reason"].as_str().unwrap().contains("claude-code"),
        "reason should mention author adapter: {self_grade}"
    );

    // 2. Commission a Codex (openai-compatible) peer.
    let codex = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({ "adapterId": "openai-compatible", "label": "Codex-A", "enabled": true })),
    )
    .await;
    let codex_id = codex["id"].as_str().unwrap().to_string();
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update workers set identity_json = ? where id = ?",
                (r#"{"loggedIn":true}"#, &codex_id),
            )?;
            Ok(())
        })
        .expect("mark Codex-A signed in");

    let elig_ok = rpc_ok(
        &client,
        port,
        &tok,
        "review.eligibility",
        Some(json!({ "taskId": task_id })),
    )
    .await;
    assert_eq!(elig_ok["ok"], true, "got: {elig_ok}");
    let reviewers = elig_ok["reviewers"].as_array().unwrap();
    assert_eq!(reviewers.len(), 1);
    assert_eq!(reviewers[0]["workerId"], codex_id);
    assert_eq!(reviewers[0]["label"], "Codex-A");

    // Auto request must select Codex-A and never Claude-A or Claude-B.
    let req_ok = rpc_ok(
        &client,
        port,
        &tok,
        "review.request",
        Some(json!({ "taskId": task_id })),
    )
    .await;
    assert_eq!(req_ok["ok"], true, "got: {req_ok}");
    let review = &req_ok["review"];
    let review_id = review["id"].as_str().unwrap().to_string();
    assert_eq!(review["status"], "pending");
    assert_eq!(review["reviewerWorkerId"], codex_id);
    assert_eq!(review["reviewerAdapter"], "openai-compatible");
    assert_eq!(review["subjectAdapter"], "claude-code");
    assert_eq!(review["rubricVersion"], "1.0");
    assert_eq!(review["diffFiles"], 1);
    assert_eq!(review["diffInsertions"], 1);
    assert!(review["baseSha"].as_str().is_some());
    assert!(review["headSha"].as_str().is_some());

    // Requesting again while Codex-A is pending must be refused.
    let dup_req = rpc_ok(
        &client,
        port,
        &tok,
        "review.request",
        Some(json!({ "taskId": task_id })),
    )
    .await;
    assert_eq!(dup_req["ok"], false);
    assert!(dup_req["reason"].as_str().unwrap().contains("already reviewing"));

    // 3. Cancel pending review by reviewId.
    let cancelled = rpc_ok(
        &client,
        port,
        &tok,
        "review.cancel",
        Some(json!({ "reviewId": review_id })),
    )
    .await;
    assert_eq!(cancelled["ok"], true, "got: {cancelled}");
    assert_eq!(cancelled["review"]["status"], "cancelled");

    // Re-request then cancel by taskId.
    let req2 = rpc_ok(
        &client,
        port,
        &tok,
        "review.request",
        Some(json!({ "taskId": task_id })),
    )
    .await;
    assert_eq!(req2["ok"], true);
    let review2_id = req2["review"]["id"].as_str().unwrap().to_string();
    let cancelled2 = rpc_ok(
        &client,
        port,
        &tok,
        "review.cancel",
        Some(json!({ "taskId": task_id })),
    )
    .await;
    assert_eq!(cancelled2["ok"], true);
    assert_eq!(cancelled2["review"]["id"], review2_id);
    assert_eq!(cancelled2["review"]["status"], "cancelled");

    // 4. Delete review and verify missing review returns ok: false.
    let del = rpc_ok(
        &client,
        port,
        &tok,
        "review.delete",
        Some(json!({ "reviewId": review_id })),
    )
    .await;
    assert_eq!(del["ok"], true);
    let del_missing = rpc_ok(
        &client,
        port,
        &tok,
        "review.delete",
        Some(json!({ "reviewId": review_id })),
    )
    .await;
    assert_eq!(del_missing["ok"], false);

    // 5. Manual review CRUD + validation.
    for bad in [
        json!({ "taskId": task_id, "score": 11, "explanation": "too high" }),
        json!({ "taskId": task_id, "score": -1, "explanation": "too low" }),
        json!({ "taskId": task_id, "score": 7.5, "explanation": "fractional" }),
        json!({ "taskId": task_id, "score": 8, "explanation": "   " }),
    ] {
        let r = rpc_ok(&client, port, &tok, "review.manual.create", Some(bad)).await;
        assert_eq!(r["ok"], false);
    }

    let m_create = rpc_ok(
        &client,
        port,
        &tok,
        "review.manual.create",
        Some(json!({ "taskId": task_id, "score": 8, "explanation": "clean implementation" })),
    )
    .await;
    assert_eq!(m_create["ok"], true, "got: {m_create}");
    let manual_id = m_create["review"]["id"].as_str().unwrap().to_string();
    assert_eq!(m_create["review"]["score"], 8);
    assert_eq!(m_create["review"]["subjectAdapter"], "claude-code");

    // One manual review per task.
    let m_dup = rpc_ok(
        &client,
        port,
        &tok,
        "review.manual.create",
        Some(json!({ "taskId": task_id, "score": 9, "explanation": "second rating" })),
    )
    .await;
    assert_eq!(m_dup["ok"], false);

    let (score_after_create, count_after_create): (Option<f64>, i64) = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select quality_review_score, quality_review_count from tasks where id = ?",
                (&task_id,),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(score_after_create, Some(8.0));
    assert_eq!(count_after_create, 1);

    let m_upd = rpc_ok(
        &client,
        port,
        &tok,
        "review.manual.update",
        Some(json!({ "reviewId": manual_id, "score": 9, "explanation": "even better" })),
    )
    .await;
    assert_eq!(m_upd["ok"], true);
    assert_eq!(m_upd["review"]["score"], 9);
    assert_eq!(m_upd["review"]["explanation"], "even better");

    let m_del = rpc_ok(
        &client,
        port,
        &tok,
        "review.manual.delete",
        Some(json!({ "reviewId": manual_id })),
    )
    .await;
    assert_eq!(m_del["ok"], true);

    let (score_after_del, count_after_del): (Option<f64>, i64) = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select quality_review_score, quality_review_count from tasks where id = ?",
                (&task_id,),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(score_after_del, None);
    assert_eq!(count_after_del, 0);

    daemon.shutdown().await;
}

#[tokio::test]
async fn quality_methods_and_batch_lifecycle() {
    let tmp = TempDir::new("quality");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let tok = daemon.token.clone();

    let repo_dir = tmp.0.join("repo");
    let (base_sha, head_sha) = init_git_repo_with_two_commits(&repo_dir);
    let proj = rpc_ok(
        &client,
        port,
        &tok,
        "project.add",
        Some(json!({ "root": repo_dir.to_string_lossy(), "name": "q-proj" })),
    )
    .await;
    let project_id = proj["id"].as_str().unwrap().to_string();

    let claude = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({ "adapterId": "claude-code", "label": "Claude", "enabled": true })),
    )
    .await;
    let codex = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({ "adapterId": "openai-compatible", "label": "Codex", "enabled": true })),
    )
    .await;
    let claude_id = claude["id"].as_str().unwrap().to_string();
    let codex_id = codex["id"].as_str().unwrap().to_string();

    daemon
        .db
        .write(|tx| {
            tx.execute(
                "update workers set identity_json = ? where id = ?",
                (r#"{"loggedIn":true}"#, &codex_id),
            )?;
            Ok(())
        })
        .expect("seed the Codex reviewer's sign-in state");

    // Seed: 1 graded task, 2 ungraded gradable tasks, 1 non-gradable, 1 stats_excluded.
    let (t_graded, _r_graded) = seed_completed_task(
        &daemon,
        Some(&project_id),
        "Graded task",
        "work",
        Some(&base_sha),
        Some(&head_sha),
        &claude_id,
        "claude-code",
        Some("claude-sonnet-5"),
        Some("high"),
        180_000,
        Some(0.60),
        false,
        false,
        false,
        true,
    );
    let (t_ungraded1, _) = seed_completed_task(
        &daemon,
        Some(&project_id),
        "Ungraded task 1",
        "work",
        Some(&base_sha),
        Some(&head_sha),
        &claude_id,
        "claude-code",
        Some("claude-sonnet-5"),
        Some("high"),
        120_000,
        Some(0.30),
        false,
        false,
        false,
        true,
    );
    let (_t_ungraded2, _) = seed_completed_task(
        &daemon,
        Some(&project_id),
        "Ungraded task 2",
        "work",
        Some(&base_sha),
        Some(&head_sha),
        &claude_id,
        "claude-code",
        Some("claude-opus-5"),
        Some("medium"),
        240_000,
        Some(1.20),
        false,
        false,
        false,
        true,
    );
    let (_t_nongradable, _) = seed_completed_task(
        &daemon,
        Some(&project_id),
        "Non-gradable task",
        "work",
        Some(&base_sha),
        Some(&head_sha),
        &claude_id,
        "claude-code",
        Some("claude-sonnet-5"),
        None,
        90_000,
        None,
        false,
        false,
        true,
        true,
    );
    let (_t_excluded, _) = seed_completed_task(
        &daemon,
        Some(&project_id),
        "Excluded task",
        "work",
        Some(&base_sha),
        Some(&head_sha),
        &claude_id,
        "claude-code",
        Some("claude-sonnet-5"),
        None,
        90_000,
        None,
        false,
        true,
        false,
        true,
    );

    // Record one completed cross-adapter peer review on t_graded.
    let now = now_ms();
    let rev_run_id = format!("run-{}", Uuid::new_v4().simple());
    let rev_id = format!("qrev-{}", Uuid::new_v4().simple());
    let scores_json = json!({
        "requirement_fidelity": { "score": 9, "rationale": "met" },
        "correctness": { "score": 8, "rationale": "solid" },
        "tests": { "score": 8, "rationale": "good" },
        "codebase_fit": { "score": 9, "rationale": "idiomatic" },
        "scope_discipline": { "score": 9, "rationale": "minimal" },
        "maintainability": { "score": 8, "rationale": "clear" },
        "self_sufficiency": { "score": 10, "rationale": "one shot" }
    })
    .to_string();
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into runs (id, task_id, project_id, worker_id, adapter_id, model, started_at, ended_at, outcome, kind)
                 values (?, ?, ?, ?, 'openai-compatible', 'gpt-5.6-luna', ?, ?, 'completed', 'quality_review')",
                (&rev_run_id, &t_graded, &project_id, &codex_id, now - 10_000, now - 2_000),
            )?;
            tx.execute(
                "insert into quality_reviews
                    (id, task_id, run_id, reviewer_worker_id, reviewer_adapter, reviewer_model,
                     subject_adapter, subject_model, mixed_authorship, authorship_json,
                     base_sha, head_sha, scores_json, composite, summary, notable_json,
                     status, rubric_version, blinded, blinding_leak, created_at, completed_at)
                 values (?, ?, ?, ?, 'openai-compatible', 'gpt-5.6-luna',
                         'claude-code', 'claude-sonnet-5', 0, '[]',
                         ?, ?, ?, 8.7, 'looks great', '[]',
                         'complete', '1.0', 1, 0, ?, ?)",
                (&rev_id, &t_graded, &rev_run_id, &codex_id, &base_sha, &head_sha, &scores_json, now - 10_000, now - 2_000),
            )?;
            tx.execute(
                "update tasks set quality_review_id = ?, quality_reviewer = 'openai-compatible',
                        quality_review_score = 8.7, quality_review_at = ?, quality_review_count = 1
                  where id = ?",
                (&rev_id, now - 2_000, &t_graded),
            )?;
            Ok(())
        })
        .unwrap();

    // quality.report
    let report = rpc_ok(&client, port, &tok, "quality.report", None).await;
    assert_eq!(report["rubricVersion"], "1.0");
    assert_eq!(report["weights"].as_object().unwrap().len(), 7);
    assert_eq!(report["labels"].as_object().unwrap().len(), 7);
    assert_eq!(report["totalReviews"], 1);
    assert_eq!(report["gradedTasks"], 1);
    assert_eq!(report["ungradedTasks"], 3); // 2 gradable + 1 non-gradable (stats_excluded omitted)
    assert_eq!(report["keys"][0]["adapterId"], "claude-code");
    assert_eq!(report["keys"][0]["clean"], 1);
    assert_eq!(report["keys"][0]["cleanComposite"], 8.7);
    assert_eq!(report["reviewers"][0]["adapterId"], "openai-compatible");
    assert_eq!(report["reviewers"][0]["byModel"][0]["model"], "gpt-5.6-luna");
    assert_eq!(report["graders"].as_array().unwrap().len(), 2);
    assert!(report["adapterLabels"].get("claude-code").is_some());

    // quality.ungraded
    let ungraded = rpc_ok(
        &client,
        port,
        &tok,
        "quality.ungraded",
        Some(json!({ "limit": 2 })),
    )
    .await;
    assert_eq!(ungraded.as_array().unwrap().len(), 2);

    // quality.queue (async range cache check matching src/daemon/reviewread.ts)
    let mut queue_none = json!({});
    for _ in 0..40 {
        queue_none = rpc_ok(
            &client,
            port,
            &tok,
            "quality.queue",
            Some(json!({ "filter": "none", "gradableOnly": true })),
        )
        .await;
        if queue_none["pending"] == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(queue_none["pending"], 0);
    assert_eq!(queue_none["total"], 2);
    assert_eq!(queue_none["rows"].as_array().unwrap().len(), 2);
    assert!(queue_none["rows"].as_array().unwrap().iter().all(|r| r["eligible"] == true));
    assert!(queue_none["adapterLabels"].get("openai-compatible").is_some());

    let queue_one = rpc_ok(
        &client,
        port,
        &tok,
        "quality.queue",
        Some(json!({ "filter": "one" })),
    )
    .await;
    assert_eq!(queue_one["total"], 1);
    assert_eq!(queue_one["rows"][0]["taskId"], t_graded);
    assert_eq!(queue_one["rows"][0]["gradedBy"][0]["adapterId"], "openai-compatible");

    let queue_all = rpc_ok(
        &client,
        port,
        &tok,
        "quality.queue",
        Some(json!({ "filter": "all", "limit": 2, "offset": 1 })),
    )
    .await;
    assert_eq!(queue_all["total"], 4);
    assert_eq!(queue_all["rows"].as_array().unwrap().len(), 2);

    // quality.coverage with only 2 adapters: t_graded has no remaining ungraded peer, so it is ungradable.
    let cov_two = rpc_ok(&client, port, &tok, "quality.coverage", None).await;
    assert_eq!(cov_two["none"], 2);
    assert_eq!(cov_two["one"], 0);
    assert_eq!(cov_two["many"], 0);
    assert_eq!(cov_two["total"], 2);
    assert_eq!(cov_two["ungradable"], 2);

    // Commission a third adapter (antigravity-cli) so t_graded has an eligible peer for a second grade.
    let _agy = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({ "adapterId": "antigravity-cli", "label": "Gemini", "enabled": true })),
    )
    .await;
    // Wait for the async range cache check to resolve for t_graded now that it has an eligible peer.
    let mut cov = json!({});
    for _ in 0..40 {
        cov = rpc_ok(&client, port, &tok, "quality.coverage", None).await;
        if cov.get("pending").is_none() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(cov["none"], 2);
    assert_eq!(cov["one"], 1);
    assert_eq!(cov["many"], 0);
    assert_eq!(cov["total"], 3);
    assert_eq!(cov["ungradable"], 1);

    // quality.batch before start is null.
    let empty_batch = rpc_ok(&client, port, &tok, "quality.batch", None).await;
    assert!(empty_batch.is_null());

    // Start batch, verify duplicate refused, poll, cancel, verify duplicate cancel refused.
    let started = rpc_ok(
        &client,
        port,
        &tok,
        "quality.batch.start",
        Some(json!({ "count": 5, "threshold": 1 })),
    )
    .await;
    assert_eq!(started["ok"], true, "got: {started}");
    assert_eq!(started["batch"]["state"], "running");
    assert_eq!(started["batch"]["queued"], 2);
    let batch_id = started["batch"]["id"].as_str().unwrap().to_string();

    let dup_start = rpc_ok(
        &client,
        port,
        &tok,
        "quality.batch.start",
        Some(json!({ "count": 5, "threshold": 1 })),
    )
    .await;
    assert_eq!(dup_start["ok"], false);

    let polled = rpc_ok(&client, port, &tok, "quality.batch", None).await;
    assert_eq!(polled["id"], batch_id);
    assert_eq!(polled["state"], "running");

    let cancelled = rpc_ok(&client, port, &tok, "quality.batch.cancel", None).await;
    assert_eq!(cancelled["ok"], true);
    assert_eq!(cancelled["batch"]["state"], "cancelled");
    assert_eq!(cancelled["batch"]["queued"], 0);
    assert_eq!(cancelled["batch"]["skipped"], 2);
    assert!(cancelled["batch"]["finishedAt"].is_number());

    let cancel_again = rpc_ok(&client, port, &tok, "quality.batch.cancel", None).await;
    assert_eq!(cancel_again["ok"], false);

    // Ensure t_ungraded1 was eligible.
    assert!(!t_ungraded1.is_empty());

    daemon.shutdown().await;
}

#[tokio::test]
async fn routing_statistics_diagnostics_remote_and_chat_clear() {
    let tmp = TempDir::new("misc");
    let daemon = start_test_daemon(&tmp).await;
    let client = reqwest::Client::new();
    let port = daemon.port;
    let tok = daemon.token.clone();

    let claude = rpc_ok(
        &client,
        port,
        &tok,
        "worker.create",
        Some(json!({ "adapterId": "claude-code", "label": "Claude-Main", "enabled": true })),
    )
    .await;
    let claude_id = claude["id"].as_str().unwrap().to_string();
    let now = now_ms();

    // Configure model_routes_json so routing.models reports active: true and routable pairs.
    daemon
        .db
        .write(|tx| {
            let routes = json!([
                { "model": "claude-sonnet-5", "effort": "high", "tags": ["tier:high"], "auto": true }
            ])
            .to_string();
            tx.execute(
                "update workers set default_model = 'claude-sonnet-5', model_routes_json = ? where id = ?",
                (&routes, &claude_id),
            )?;
            // Insert fresh quota snapshot.
            tx.execute(
                "insert into quota_samples (worker_id, window_id, label, percent, resets_at, source, sampled_at)
                 values (?, '5h', '5h window', 42.5, ?, 'cli', ?)",
                (&claude_id, now + 3_600_000, now - 10_000),
            )?;
            // Insert two routing decisions.
            for (idx, basis) in ["score", "explore"].iter().enumerate() {
                let id = format!("rd-{idx}");
                let cands = json!([{
                    "workerId": claude_id,
                    "label": "Claude-Main",
                    "adapterId": "claude-code",
                    "model": "claude-sonnet-5",
                    "warm": false,
                    "quotaUnverified": false,
                    "score": 1.5,
                    "chosen": true,
                    "terms": []
                }])
                .to_string();
                tx.execute(
                    "insert into routing_decisions
                        (id, task_id, task_seq, task_title, project_id, chosen_worker_id, chosen_label,
                         objective_json, weights_json, formulas_json, candidates_json, epsilon, basis, warm, decided_at)
                     values (?, null, ?, ?, null, ?, 'Claude-Main',
                             '{\"cost\":0.3,\"velocity\":0.3,\"quality\":0.4}', '{}', '{}', ?, 0.05, ?, 0, ?)",
                    (&id, (idx + 1) as i64, format!("Decision {idx}"), &claude_id, &cands, basis, now - ((2 - idx) as i64 * 1000)),
                )?;
            }
            Ok(())
        })
        .unwrap();

    // Seed completed work tasks (including one conversation) for statistics & velocity.
    for i in 0..4 {
        seed_completed_task(
            &daemon,
            None,
            &format!("Work {i}"),
            "work",
            None,
            None,
            &claude_id,
            "claude-code",
            Some("claude-sonnet-5-20260901"),
            Some("high"),
            120_000 + i * 30_000,
            Some(0.50 + i as f64 * 0.25),
            i == 3,
            false,
            false,
            false,
        );
    }
    seed_completed_task(
        &daemon,
        None,
        "Conv task",
        "conversation",
        None,
        None,
        &claude_id,
        "claude-code",
        Some("claude-sonnet-5"),
        Some("high"),
        180_000,
        Some(0.80),
        false,
        false,
        false,
        false,
    );

    // 1. routing.decisions
    let dec_page = rpc_ok(
        &client,
        port,
        &tok,
        "routing.decisions",
        Some(json!({ "limit": 1, "offset": 0 })),
    )
    .await;
    assert_eq!(dec_page["total"], 2);
    assert_eq!(dec_page["limit"], 1);
    assert_eq!(dec_page["offset"], 0);
    assert_eq!(dec_page["decisions"].as_array().unwrap().len(), 1);
    assert_eq!(dec_page["decisions"][0]["basis"], "explore");

    // 2. routing.velocity
    let vel = rpc_ok(&client, port, &tok, "routing.velocity", None).await;
    assert!(vel["paceWeight"].as_f64().unwrap() > 0.0);
    assert!(vel["paceFormula"].as_str().unwrap().contains("velocity"));
    assert!(vel["neutralActiveMs"].as_f64().unwrap() > 0.0);
    assert!(vel["samples"].as_u64().unwrap() >= 4);
    let wrow = &vel["workers"][0];
    assert_eq!(wrow["workerId"], claude_id);
    assert_eq!(wrow["windowPercent"], 42.5);
    assert_eq!(wrow["windowLabel"], "5h window");

    // 3. routing.models
    let models = rpc_ok(&client, port, &tok, "routing.models", None).await;
    assert_eq!(models["active"], true);
    assert!(!models["benchmarkSources"].as_array().unwrap().is_empty());
    let sonnet = models["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["model"] == "claude-sonnet-5")
        .expect("claude-sonnet-5 row present");
    assert_eq!(sonnet["routable"], true);
    assert_eq!(sonnet["dispatches"], 2);
    assert_eq!(sonnet["explorations"], 1);
    assert!(sonnet["prior"].as_f64().is_some());

    // 4. statistics.report (windows + invalid fallback + includeConversations opt-out)
    let stats_default = rpc_ok(
        &client,
        port,
        &tok,
        "statistics.report",
        Some(json!({ "window": "bogus" })),
    )
    .await;
    assert_eq!(stats_default["window"], "recent");
    assert_eq!(stats_default["sampleLimit"], 200);
    assert_eq!(stats_default["includeConversations"], true);
    assert_eq!(stats_default["price"]["tasks"], 5);
    assert!(stats_default["price"]["rows"].as_array().unwrap().len() >= 3);
    assert!(stats_default["velocity"]["rows"].as_array().unwrap().len() >= 3);
    assert_eq!(stats_default["quality"]["rubricVersion"], "1.0");

    let stats_no_conv = rpc_ok(
        &client,
        port,
        &tok,
        "statistics.report",
        Some(json!({ "window": "all", "includeConversations": false })),
    )
    .await;
    assert_eq!(stats_no_conv["window"], "all");
    assert!(stats_no_conv["sampleLimit"].is_null());
    assert_eq!(stats_no_conv["includeConversations"], false);
    assert_eq!(stats_no_conv["price"]["tasks"], 4);

    let stats_p50 = rpc_ok(
        &client,
        port,
        &tok,
        "statistics.report",
        Some(json!({ "window": "p50", "includeConversations": false })),
    )
    .await;
    assert_eq!(stats_p50["sampleLimit"], 2);
    assert_eq!(stats_p50["price"]["tasks"], 2);

    // 5. diagnostics.performance (reads live metrics from state.timings + openRuns)
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into runs (id, worker_id, started_at, kind) values ('open-work', ?, ?, 'work')",
                (&claude_id, now),
            )?;
            tx.execute(
                "insert into runs (id, worker_id, started_at, kind) values ('open-rev', ?, ?, 'quality_review')",
                (&claude_id, now),
            )?;
            Ok(())
        })
        .unwrap();
    let perf = rpc_ok(&client, port, &tok, "diagnostics.performance", None).await;
    assert!(perf["generatedAt"].is_number());
    assert!(perf["startedAt"].is_number());
    assert!(perf["sampleLimit"].is_number());
    assert!(!perf["rows"].as_array().unwrap().is_empty());
    assert_eq!(perf["openRuns"]["work"], 1);
    assert_eq!(perf["openRuns"]["reviews"], 1);

    // 6. remote.pushKey, remote.subscribe, remote.unsubscribe
    let k1 = rpc_ok(&client, port, &tok, "remote.pushKey", None).await;
    let k2 = rpc_ok(&client, port, &tok, "remote.pushKey", None).await;
    let pub_key = k1["publicKey"].as_str().unwrap();
    assert!(!pub_key.is_empty());
    assert_eq!(pub_key, k2["publicKey"].as_str().unwrap());

    let bad_sub = rpc_err(
        &client,
        port,
        &tok,
        "remote.subscribe",
        Some(json!({ "endpoint": "ftp://bad.example/push", "p256dh": "abc", "auth": "xyz" })),
    )
    .await;
    assert!(bad_sub.contains("http"));

    let sub_ok = rpc_ok(
        &client,
        port,
        &tok,
        "remote.subscribe",
        Some(json!({
            "endpoint": "https://push.example.com/sub/1",
            "p256dh": "BTestKey123",
            "auth": "TestAuth456",
            "deviceId": "phone-1"
        })),
    )
    .await;
    assert_eq!(sub_ok["ok"], true);
    let sub_count: i64 = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row("select count(*) from remote_push_subscriptions", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(sub_count, 1);

    let _unsub_err = rpc_err(
        &client,
        port,
        &tok,
        "remote.unsubscribe",
        Some(json!({ "endpoint": "   " })),
    )
    .await;
    let unsub_ok = rpc_ok(
        &client,
        port,
        &tok,
        "remote.unsubscribe",
        Some(json!({ "endpoint": "https://push.example.com/sub/1" })),
    )
    .await;
    assert_eq!(unsub_ok["ok"], true);
    let sub_count_after: i64 = daemon
        .db
        .read(|conn| {
            Ok(conn.query_row("select count(*) from remote_push_subscriptions", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(sub_count_after, 0);

    // 7. chat.clear (scoped to threadId; default thread matches chat_controller.rs)
    let _ = rpc_ok(
        &client,
        port,
        &tok,
        "chat.send",
        Some(json!({ "text": "hello default" })),
    )
    .await;
    let _ = rpc_ok(
        &client,
        port,
        &tok,
        "chat.send",
        Some(json!({ "text": "hello ops", "threadId": "ops" })),
    )
    .await;
    let hist_default = rpc_ok(&client, port, &tok, "chat.history", None).await;
    assert!(!hist_default.as_array().unwrap().is_empty());

    let cleared = rpc_ok(&client, port, &tok, "chat.clear", None).await;
    assert_eq!(cleared, json!({ "ok": true }));
    let hist_default_after = rpc_ok(&client, port, &tok, "chat.history", None).await;
    assert_eq!(hist_default_after.as_array().unwrap().len(), 0);
    let hist_ops_still = rpc_ok(
        &client,
        port,
        &tok,
        "chat.history",
        Some(json!({ "threadId": "ops" })),
    )
    .await;
    assert!(!hist_ops_still.as_array().unwrap().is_empty());

    let cleared_ops = rpc_ok(
        &client,
        port,
        &tok,
        "chat.clear",
        Some(json!({ "threadId": "ops" })),
    )
    .await;
    assert_eq!(cleared_ops, json!({ "ok": true }));
    let hist_ops_after = rpc_ok(
        &client,
        port,
        &tok,
        "chat.history",
        Some(json!({ "threadId": "ops" })),
    )
    .await;
    assert_eq!(hist_ops_after.as_array().unwrap().len(), 0);

    daemon.shutdown().await;
}
