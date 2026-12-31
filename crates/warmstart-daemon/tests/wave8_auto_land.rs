//! Wave 8 integration tests for `warmstart_daemon::runtime::auto_land`.
//!
//! Uses real temporary git repositories and zero vendor CLIs.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::{broadcast, watch};
use uuid::Uuid;
use warmstart_adapters::AdapterRegistry;
use warmstart_cost::CostModelCatalog;
use warmstart_daemon::performance::TimingMetrics;
use warmstart_daemon::rpc::dispatch_rpc;
use warmstart_daemon::runtime::auto_land::{
    land_completed_task, retry_queued_landings, run_check_stages, spawn_land_completed_task,
    spawn_queued_landings, AutoLandResult, CheckPassCache,
};
use warmstart_daemon::runtime::prompt_dispatch::claim_task_workspace;
use warmstart_daemon::runtime::RuntimeTracker;
use warmstart_daemon::RpcState;
use warmstart_db::{Db, NewProject};
use warmstart_protocol::{RpcId, RpcRequest, TaskStatus};
use warmstart_runner::{AgentTokenStore, SessionRegistry};
use warmstart_vcs::{git, GitBackend, VcsBackend, WorktreePool};
use warmstart_workflow::lifecycle::{
    add_dependency, create_task, DependencyRequirement, TaskCreateInput,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-w8-autoland-{tag}-{}-{}",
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
    events_rx: broadcast::Receiver<Arc<str>>,
}

impl TestEnv {
    fn new(tag: &str) -> Self {
        let tmp = TempDir::new(tag);
        let db = Arc::new(Db::open(tmp.0.join("warmstart.db")).expect("open db"));
        let cost_models = Arc::new(CostModelCatalog::default());
        let adapters = Arc::new(AdapterRegistry::builtin());
        let tokens = Arc::new(AgentTokenStore::new());
        let sessions = Arc::new(SessionRegistry::new(tokens, Some(Arc::clone(&db))));
        let timings = Arc::new(TimingMetrics::default());
        let (events_tx, events_rx) = broadcast::channel(64);
        let (shutdown_tx, _) = watch::channel(false);
        let state = RpcState::new(
            db,
            cost_models,
            adapters,
            sessions,
            timings,
            events_tx,
            "0.3.18-w8".to_string(),
            1_000,
            shutdown_tx,
            tmp.0.clone(),
        );
        Self {
            tmp,
            state,
            events_rx,
        }
    }

    fn drain_events(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(raw) = self.events_rx.try_recv() {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                out.push(v);
            }
        }
        out
    }

    fn insert_git_project(&self, id: &str, name: &str, repo: &Path, config: Value) -> String {
        let mut project = self
            .state
            .db
            .insert_project(&NewProject {
                id: id.to_string(),
                name: name.to_string(),
                root: repo.to_string_lossy().into_owned(),
                vcs: "git".to_string(),
                created_at: 1_000,
            })
            .expect("insert project");
        project.config_json = config.to_string();
        self.state.db.update_project(&project).expect("update project");
        project.id
    }
}

fn git_text(dir: &Path, args: &[&str]) -> String {
    let bytes = git(dir, args).unwrap_or_else(|e| panic!("git {:?} failed: {e}", args));
    String::from_utf8_lossy(&bytes).trim().to_string()
}

fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("mkdir repo");
    git_text(dir, &["init", "-b", "main"]);
    git_text(dir, &["config", "user.name", "Test"]);
    git_text(dir, &["config", "user.email", "test@example.com"]);
    std::fs::write(dir.join("README.md"), "base\n").expect("write readme");
    git_text(dir, &["add", "README.md"]);
    git_text(dir, &["commit", "-m", "initial commit"]);
}

fn commit_file(dir: &Path, name: &str, content: &str, msg: &str) -> String {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir parent");
    }
    std::fs::write(&path, content).expect("write file");
    git_text(dir, &["add", name]);
    git_text(dir, &["commit", "-m", msg]);
    git_text(dir, &["rev-parse", "HEAD"]).to_ascii_lowercase()
}

fn task_messages(env: &TestEnv, task_id: &str) -> Vec<(String, Option<String>, Option<String>)> {
    env.state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select text, event, detail from task_messages where task_id = ? order by id asc",
            )?;
            let mut rows = stmt.query((task_id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ));
            }
            Ok(out)
        })
        .expect("read task_messages")
}

fn recorded_commit_shas(env: &TestEnv, task_id: &str) -> Vec<String> {
    env.state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select lower(sha) from task_commits where task_id = ? order by position asc",
            )?;
            let mut rows = stmt.query((task_id,))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .expect("read task_commits")
}

#[cfg(windows)]
fn ok_command(marker: &Path) -> String {
    format!("echo ok>>\"{}\"", marker.display())
}

#[cfg(not(windows))]
fn ok_command(marker: &Path) -> String {
    format!("echo ok >> '{}'", marker.display())
}

#[cfg(windows)]
fn fail_command() -> String {
    "echo boom 1>&2 && exit /b 1".to_string()
}

#[cfg(not(windows))]
fn fail_command() -> String {
    "echo boom >&2 && exit 1".to_string()
}

#[test]
fn rebase_checks_merge_records_commits_deletes_branch_and_admits_dependent() {
    let mut env = TestEnv::new("full-land");
    let repo = env.tmp.0.join("repo");
    init_git_repo(&repo);

    // Cut feature branch, then advance main so landing must rebase.
    git_text(&repo, &["checkout", "-b", "warmstart/t1-feature"]);
    commit_file(&repo, "feature_a.txt", "alpha\n", "add feature a");
    commit_file(&repo, "feature_b.txt", "beta\n", "add feature b");
    git_text(&repo, &["checkout", "main"]);
    let advanced_main = commit_file(&repo, "main_advance.txt", "moved\n", "advance main");

    let marker1a = env.tmp.0.join("stage1a.log");
    let marker1b = env.tmp.0.join("stage1b.log");
    let marker2 = env.tmp.0.join("stage2.log");
    let project_id = env.insert_git_project(
        "proj-1",
        "demo",
        &repo,
        json!({
            "landing": { "strategy": "merge-local", "target": "main" },
            "checkGroups": [
                [ok_command(&marker1a), ok_command(&marker1b)],
                [ok_command(&marker2)]
            ]
        }),
    );

    let task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "land feature branch".to_string(),
            project_id: Some(project_id.clone()),
            branch: Some("warmstart/t1-feature".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1_000,
    )
    .expect("create task");

    let dep = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "dependent task".to_string(),
            project_id: Some(project_id.clone()),
            status: Some(TaskStatus::Blocked),
            ..Default::default()
        },
        1_000,
    )
    .expect("create dependent");
    add_dependency(
        &env.state.db,
        &dep.id,
        &task.id,
        DependencyRequirement::Completed,
    )
    .expect("add dependency");

    let tracker = RuntimeTracker::new();
    let cache = CheckPassCache::new();
    let outcome = land_completed_task(&env.state, &tracker, &cache, &task.id, 10_000, 2_000)
        .expect("land_completed_task");

    let (base_sha, head_sha) = match outcome {
        AutoLandResult::Landed {
            task_id,
            target,
            base_sha,
            head_sha,
            commits_recorded,
            verified,
            cache_hit,
        } => {
            assert_eq!(task_id, task.id);
            assert_eq!(target, "main");
            assert_eq!(base_sha, advanced_main);
            assert_ne!(base_sha, head_sha);
            assert_eq!(commits_recorded, 2);
            assert!(verified);
            assert!(!cache_hit);
            (base_sha, head_sha)
        }
        other => panic!("expected Landed, got {other:?}"),
    };

    // Main now contains both the advanced main file and the rebased feature files.
    assert!(repo.join("main_advance.txt").is_file());
    assert!(repo.join("feature_a.txt").is_file());
    assert!(repo.join("feature_b.txt").is_file());
    assert_eq!(git_text(&repo, &["rev-parse", "main"]).to_ascii_lowercase(), head_sha);

    // Merged branch was deleted.
    assert!(!GitBackend
        .branch_exists(&repo, "warmstart/t1-feature")
        .expect("branch_exists"));

    // All three check commands ran (2 in stage 1, 1 in stage 2).
    assert_eq!(
        std::fs::read_to_string(&marker1a).expect("read marker1a").lines().count(),
        1
    );
    assert_eq!(
        std::fs::read_to_string(&marker1b).expect("read marker1b").lines().count(),
        1
    );
    assert_eq!(
        std::fs::read_to_string(&marker2).expect("read marker2").lines().count(),
        1
    );

    // Task row updated, commits recorded, dependent admitted from inside set_status.
    let updated = env.state.db.get_task(&task.id).expect("get task").unwrap();
    assert_eq!(updated.status, "completed");
    assert_eq!(updated.landed_base_sha.as_deref(), Some(base_sha.as_str()));
    assert_eq!(updated.landed_head_sha.as_deref(), Some(head_sha.as_str()));
    assert_eq!(recorded_commit_shas(&env, &task.id).len(), 2);

    let updated_dep = env.state.db.get_task(&dep.id).expect("get dep").unwrap();
    assert_eq!(updated_dep.status, "ready");

    // Events broadcast and tracker flags cleared.
    let events = env.drain_events();
    assert!(events
        .iter()
        .any(|e| e["type"] == "task.changed" && e["task"]["id"] == task.id));
    assert!(!tracker.is_task_landing(&task.id));
    assert_eq!(tracker.trunk_holder(&project_id), None);
}

#[test]
fn clean_tree_hits_check_pass_cache_and_dirty_tree_bypasses_it() {
    let env = TestEnv::new("cache-hit");
    let repo = env.tmp.0.join("repo");
    init_git_repo(&repo);

    let counter = env.tmp.0.join("runs.log");
    let stages = vec![vec![ok_command(&counter)]];
    let cache = CheckPassCache::new();

    let first = run_check_stages("proj-c", &repo, &stages, 10_000, &cache, 1_000);
    assert_eq!(first.failed, None);
    assert_eq!(first.passed, 1);
    assert!(!first.cache_hit);
    assert_eq!(
        std::fs::read_to_string(&counter).expect("read counter").lines().count(),
        1
    );

    // Second run on identical clean tree hits cache without re-running command.
    let second = run_check_stages("proj-c", &repo, &stages, 10_000, &cache, 2_000);
    assert_eq!(second.failed, None);
    assert_eq!(second.passed, 1);
    assert!(second.cache_hit);
    assert_eq!(
        std::fs::read_to_string(&counter).expect("read counter").lines().count(),
        1
    );

    // Dirty tree must bypass the cache.
    std::fs::write(repo.join("dirty.txt"), "untracked\n").expect("write dirty");
    let dirty = run_check_stages("proj-c", &repo, &stages, 10_000, &cache, 3_000);
    assert_eq!(dirty.failed, None);
    assert_eq!(dirty.passed, 1);
    assert!(!dirty.cache_hit);
    assert_eq!(
        std::fs::read_to_string(&counter).expect("read counter").lines().count(),
        2
    );
    std::fs::remove_file(repo.join("dirty.txt")).expect("remove dirty");

    // Verify land_completed_task reports cache_hit == true when cache is already warm for the branch tree.
    git_text(&repo, &["checkout", "-b", "warmstart/t2-cached"]);
    commit_file(&repo, "cached.txt", "ok\n", "cached change");
    let warm = run_check_stages("proj-c", &repo, &stages, 10_000, &cache, 4_000);
    assert!(!warm.cache_hit);
    assert_eq!(warm.failed, None);
    git_text(&repo, &["checkout", "main"]);

    let project_id = env.insert_git_project(
        "proj-c",
        "cached-proj",
        &repo,
        json!({
            "checkGroups": stages
        }),
    );
    let task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "cached landing".to_string(),
            project_id: Some(project_id),
            branch: Some("warmstart/t2-cached".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        4_000,
    )
    .expect("create task");

    let tracker = RuntimeTracker::new();
    let landed = land_completed_task(&env.state, &tracker, &cache, &task.id, 10_000, 5_000)
        .expect("land_completed_task");
    match landed {
        AutoLandResult::Landed {
            verified,
            cache_hit,
            ..
        } => {
            assert!(verified);
            assert!(cache_hit);
        }
        other => panic!("expected Landed with cache_hit, got {other:?}"),
    }
}

#[test]
fn failing_check_holds_task_without_merging_or_caching() {
    let env = TestEnv::new("fail-check");
    let repo = env.tmp.0.join("repo");
    init_git_repo(&repo);
    let main_before = git_text(&repo, &["rev-parse", "main"]).to_ascii_lowercase();

    git_text(&repo, &["checkout", "-b", "warmstart/t3-bad"]);
    commit_file(&repo, "bad.txt", "nope\n", "bad change");
    git_text(&repo, &["checkout", "main"]);

    let stage2_marker = env.tmp.0.join("stage2-never.log");
    let project_id = env.insert_git_project(
        "proj-f",
        "fail-proj",
        &repo,
        json!({
            "checkGroups": [
                [fail_command()],
                [ok_command(&stage2_marker)]
            ]
        }),
    );
    let task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "failing check task".to_string(),
            project_id: Some(project_id.clone()),
            branch: Some("warmstart/t3-bad".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        1_000,
    )
    .expect("create task");

    let tracker = RuntimeTracker::new();
    let cache = CheckPassCache::new();
    // Explicitly disable autoResolveRetry so this test verifies pure hold behavior when off.
    env.state
        .db
        .put_setting("autoResolveRetry", &json!(false), 1_000)
        .expect("disable autoResolveRetry");
    let outcome = land_completed_task(&env.state, &tracker, &cache, &task.id, 10_000, 2_000)
        .expect("land_completed_task");

    match outcome {
        AutoLandResult::Held { task_id, reason } => {
            assert_eq!(task_id, task.id);
            assert!(reason.contains("failed"), "unexpected reason: {reason}");
        }
        other => panic!("expected Held, got {other:?}"),
    }

    // Main did not move, stage 2 did not run, branch preserved, failure not cached.
    assert_eq!(git_text(&repo, &["rev-parse", "main"]).to_ascii_lowercase(), main_before);
    assert!(!repo.join("bad.txt").exists());
    assert!(!stage2_marker.exists());
    assert!(GitBackend
        .branch_exists(&repo, "warmstart/t3-bad")
        .expect("branch preserved"));
    assert!(cache.is_empty());

    let updated = env.state.db.get_task(&task.id).expect("get task").unwrap();
    assert_eq!(updated.status, "awaiting_human");
    assert_eq!(updated.resolve_retry_asked_at, None);
    assert_eq!(updated.landed_head_sha, None);
    assert!(!tracker.is_task_landing(&task.id));
    assert_eq!(tracker.trunk_holder(&project_id), None);
}

#[test]
fn empty_commit_guard_holds_without_claiming_landed() {
    let env = TestEnv::new("empty-guard");
    let repo = env.tmp.0.join("repo");
    init_git_repo(&repo);

    // Branch points at the exact same commit as main.
    git_text(&repo, &["branch", "warmstart/t4-empty", "main"]);

    let project_id = env.insert_git_project("proj-e", "empty-proj", &repo, json!({}));
    let task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "empty branch task".to_string(),
            project_id: Some(project_id.clone()),
            branch: Some("warmstart/t4-empty".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        1_000,
    )
    .expect("create task");

    let tracker = RuntimeTracker::new();
    let cache = CheckPassCache::new();
    let outcome = land_completed_task(&env.state, &tracker, &cache, &task.id, 10_000, 2_000)
        .expect("land_completed_task");

    match outcome {
        AutoLandResult::Held { task_id, reason } => {
            assert_eq!(task_id, task.id);
            assert!(reason.contains("empty_commit_guard"), "reason: {reason}");
        }
        other => panic!("expected Held (empty_commit_guard), got {other:?}"),
    }

    let updated = env.state.db.get_task(&task.id).expect("get task").unwrap();
    assert_eq!(updated.status, "awaiting_human");
    assert_eq!(updated.resolve_retry_asked_at, None);
    assert_eq!(updated.landed_head_sha, None);
    assert!(recorded_commit_shas(&env, &task.id).is_empty());
    let msgs = task_messages(&env, &task.id);
    assert!(msgs
        .iter()
        .any(|(_, ev, _)| ev.as_deref() == Some("empty_commit_guard")));
    assert!(!tracker.is_task_landing(&task.id));
    assert_eq!(tracker.trunk_holder(&project_id), None);
}

#[test]
fn contended_trunk_queues_task_and_retry_lands_after_release() {
    let env = TestEnv::new("trunk-queue");
    let repo = env.tmp.0.join("repo");
    init_git_repo(&repo);

    git_text(&repo, &["checkout", "-b", "warmstart/t5-queued"]);
    commit_file(&repo, "queued.txt", "ready\n", "queued work");
    git_text(&repo, &["checkout", "main"]);

    let project_id = env.insert_git_project("proj-q", "queue-proj", &repo, json!({}));
    let task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "queued task".to_string(),
            project_id: Some(project_id.clone()),
            branch: Some("warmstart/t5-queued".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        1_000,
    )
    .expect("create task");

    let tracker = RuntimeTracker::new();
    let cache = CheckPassCache::new();
    tracker
        .try_acquire_trunk(&project_id, "other-task")
        .expect("acquire trunk for other-task");

    let first = land_completed_task(&env.state, &tracker, &cache, &task.id, 10_000, 2_000)
        .expect("land_completed_task queued");
    match first {
        AutoLandResult::Queued { task_id, reason } => {
            assert_eq!(task_id, task.id);
            assert!(reason.contains("other-task"), "reason: {reason}");
        }
        other => panic!("expected Queued, got {other:?}"),
    }

    let queued_row = env.state.db.get_task(&task.id).expect("get task").unwrap();
    assert_eq!(queued_row.status, "landing_queued");

    // While still held, retry does nothing.
    assert_eq!(
        retry_queued_landings(&env.state, &tracker, &cache, 10_000, 2_500),
        0
    );
    assert_eq!(
        env.state.db.get_task(&task.id).expect("get task").unwrap().status,
        "landing_queued"
    );

    // Releasing the trunk allows retry_queued_landings to complete the landing.
    tracker.release_trunk(&project_id, "other-task");
    assert_eq!(
        retry_queued_landings(&env.state, &tracker, &cache, 10_000, 3_000),
        1
    );

    let landed_row = env.state.db.get_task(&task.id).expect("get task").unwrap();
    assert_eq!(landed_row.status, "completed");
    assert!(repo.join("queued.txt").is_file());
    assert!(!GitBackend
        .branch_exists(&repo, "warmstart/t5-queued")
        .expect("branch deleted"));
    assert_eq!(tracker.trunk_holder(&project_id), None);
    assert!(!tracker.is_task_landing(&task.id));
}

#[test]
fn project_with_no_checks_lands_unverified_with_explicit_thread_message() {
    let mut env = TestEnv::new("no-checks");
    let repo = env.tmp.0.join("repo");
    init_git_repo(&repo);

    git_text(&repo, &["checkout", "-b", "warmstart/t6-nocheck"]);
    commit_file(&repo, "docs.md", "notes\n", "add docs");
    git_text(&repo, &["checkout", "main"]);

    let project_id = env.insert_git_project("proj-n", "nocheck-proj", &repo, json!({}));
    let task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "docs task without checks".to_string(),
            project_id: Some(project_id),
            branch: Some("warmstart/t6-nocheck".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        1_000,
    )
    .expect("create task");

    let tracker = env.state.runtime_tracker.clone();
    let cache = CheckPassCache::new();
    let outcome = land_completed_task(&env.state, &tracker, &cache, &task.id, 10_000, 2_000)
        .expect("land_completed_task");

    match outcome {
        AutoLandResult::Landed {
            verified,
            cache_hit,
            commits_recorded,
            ..
        } => {
            assert!(!verified);
            assert!(!cache_hit);
            assert_eq!(commits_recorded, 1);
        }
        other => panic!("expected Landed (unverified), got {other:?}"),
    }

    assert!(repo.join("docs.md").is_file());
    let msgs = task_messages(&env, &task.id);
    assert!(
        !msgs.iter().any(|(_, ev, _)| ev.as_deref() == Some("landing.started")),
        "auto-land must not emit a duplicate landing.started message, got: {msgs:?}"
    );
    assert!(
        msgs.iter().any(|(_, ev, detail)| {
            ev.as_deref() == Some("landing.landed")
                && detail
                    .as_deref()
                    .is_some_and(|d| d.contains("Nothing was verified — this project declares no check commands"))
        }),
        "expected explicit unverified message, got: {msgs:?}"
    );

    let landing_flags: Vec<bool> = env
        .drain_events()
        .into_iter()
        .filter(|ev| ev["type"] == "task.changed" && ev["task"]["id"] == task.id)
        .filter_map(|ev| ev["task"]["landing"].as_bool())
        .collect();
    assert!(
        landing_flags.len() >= 2
            && landing_flags[..landing_flags.len() - 1].iter().all(|&f| f)
            && landing_flags.last() == Some(&false),
        "expected landing=true through phases and landing=false after guard drop, got: {landing_flags:?}"
    );
}

#[tokio::test]
async fn spawn_land_completed_task_clears_slot_before_broadcast_on_early_exit_and_completion() {
    let mut env = TestEnv::new("spawn-slot-guard");
    let repo = env.tmp.0.join("repo");
    init_git_repo(&repo);

    let project_id = env.insert_git_project("proj-s", "spawn-proj", &repo, json!({}));
    let tracker = env.state.runtime_tracker.clone();
    let cache = CheckPassCache::new();

    // 1. Missing branch early exit must clear landing mark before broadcasting task.changed.
    let no_branch = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "no branch task".to_string(),
            project_id: Some(project_id.clone()),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        1_000,
    )
    .expect("create no-branch task");

    assert!(spawn_land_completed_task(
        &env.state,
        &tracker,
        &cache,
        no_branch.id.clone(),
        10_000,
        2_000,
    ));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut no_branch_flags = Vec::new();
    while no_branch_flags.is_empty() && std::time::Instant::now() < deadline {
        for ev in env.drain_events() {
            if ev["type"] == "task.changed" && ev["task"]["id"] == no_branch.id {
                if let Some(flag) = ev["task"]["landing"].as_bool() {
                    no_branch_flags.push(flag);
                }
            }
        }
        if no_branch_flags.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    assert_eq!(
        env.state.db.get_task(&no_branch.id).expect("get").unwrap().status,
        "awaiting_human"
    );
    assert!(!tracker.is_task_landing(&no_branch.id));
    assert_eq!(
        no_branch_flags,
        vec![false],
        "early missing-branch hold must broadcast landing=false"
    );

    // 2. Trunk contention early exit must clear landing mark before broadcasting task.changed.
    git_text(&repo, &["checkout", "-b", "warmstart/t7-contended"]);
    commit_file(&repo, "contended.txt", "wait\n", "contended work");
    git_text(&repo, &["checkout", "main"]);
    let contended = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "contended task".to_string(),
            project_id: Some(project_id.clone()),
            branch: Some("warmstart/t7-contended".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        2_100,
    )
    .expect("create contended task");
    tracker
        .try_acquire_trunk(&project_id, "holder-task")
        .expect("hold trunk");

    // Contended trunk queues immediately with landing=false without spawning a landing worker (t1717).
    assert!(!spawn_land_completed_task(
        &env.state,
        &tracker,
        &cache,
        contended.id.clone(),
        10_000,
        2_200,
    ));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut contended_flags = Vec::new();
    while contended_flags.is_empty() && std::time::Instant::now() < deadline {
        for ev in env.drain_events() {
            if ev["type"] == "task.changed" && ev["task"]["id"] == contended.id {
                if let Some(flag) = ev["task"]["landing"].as_bool() {
                    contended_flags.push(flag);
                }
            }
        }
        if contended_flags.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    assert_eq!(
        env.state.db.get_task(&contended.id).expect("get").unwrap().status,
        "landing_queued"
    );
    assert!(!tracker.is_task_landing(&contended.id));
    assert_eq!(
        contended_flags,
        vec![false],
        "trunk-contended queue must broadcast landing=false"
    );

    // 3. Normal completion hands ownership to LandingGuard and emits [true, false].
    tracker.release_trunk(&project_id, "holder-task");
    assert!(spawn_land_completed_task(
        &env.state,
        &tracker,
        &cache,
        contended.id.clone(),
        10_000,
        3_000,
    ));

    // The terminal event follows multiple Git processes on the worker pool.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut landed_flags = Vec::new();
    while (landed_flags.len() < 2 || landed_flags.last() != Some(&false))
        && std::time::Instant::now() < deadline
    {
        for ev in env.drain_events() {
            if ev["type"] == "task.changed" && ev["task"]["id"] == contended.id {
                if let Some(flag) = ev["task"]["landing"].as_bool() {
                    landed_flags.push(flag);
                }
            }
        }
        if landed_flags.len() < 2 || landed_flags.last() != Some(&false) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    assert_eq!(
        env.state.db.get_task(&contended.id).expect("get").unwrap().status,
        "completed"
    );
    assert!(!tracker.is_task_landing(&contended.id));
    assert!(
        landed_flags.len() >= 2
            && landed_flags[..landed_flags.len() - 1].iter().all(|&f| f)
            && landed_flags.last() == Some(&false),
        "normal completion via spawn_land_completed_task must emit landing=[true, ..., false], got: {landed_flags:?}"
    );
}

#[tokio::test]
async fn spawn_land_completed_task_broadcasts_landing_false_for_leave_branch_and_check_failure() {
    let mut env = TestEnv::new("spawn-leave-and-fail");
    let repo = env.tmp.0.join("repo");
    init_git_repo(&repo);

    // 1. LeaveBranch early exit clears the slot AND broadcasts task.changed with landing=false.
    let leave_proj = env.insert_git_project("proj-leave", "leave-proj", &repo, json!({}));
    let tracker = env.state.runtime_tracker.clone();
    let cache = CheckPassCache::new();
    let leave_task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "leave branch task".to_string(),
            project_id: Some(leave_proj),
            branch: Some("warmstart/t1710-leave".to_string()),
            finish_policy: "leave-branch".to_string(),
            ..Default::default()
        },
        1_000,
    )
    .expect("create leave-branch task");

    // LeaveBranch never marks landing or spawns a landing worker (t1717).
    assert!(!spawn_land_completed_task(
        &env.state,
        &tracker,
        &cache,
        leave_task.id.clone(),
        10_000,
        2_000,
    ));
    assert!(!tracker.is_task_landing(&leave_task.id));
    assert!(
        env.drain_events().iter().all(|ev| !(ev["type"] == "task.changed" && ev["task"]["id"] == leave_task.id && ev["task"]["landing"] == true)),
        "LeaveBranch must never emit landing=true"
    );

    // 2. Check failure moves to awaiting_human and emits [true, false], ending with landing=false.
    // Disable autoResolveRetry so this test exercises the direct awaiting_human hold path.
    env.state
        .db
        .put_setting("autoResolveRetry", &json!(false), 2_000)
        .expect("disable autoResolveRetry");
    let fail_repo = env.tmp.0.join("fail-repo");
    init_git_repo(&fail_repo);
    git_text(&fail_repo, &["checkout", "-b", "warmstart/t1710-fail-check"]);
    commit_file(&fail_repo, "fail.txt", "boom\n", "commit before failing check");
    git_text(&fail_repo, &["checkout", "main"]);
    let fail_proj = env.insert_git_project(
        "proj-fail-check",
        "fail-check-proj",
        &fail_repo,
        json!({ "check": ["exit 2"] }),
    );
    let fail_task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "failing check task".to_string(),
            project_id: Some(fail_proj),
            branch: Some("warmstart/t1710-fail-check".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        2_100,
    )
    .expect("create failing-check task");

    assert!(spawn_land_completed_task(
        &env.state,
        &tracker,
        &cache,
        fail_task.id.clone(),
        10_000,
        2_200,
    ));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut fail_events = Vec::new();
    while (fail_events.len() < 2 || fail_events.last().map(|(_, f)| *f) != Some(false))
        && std::time::Instant::now() < deadline
    {
        for ev in env.drain_events() {
            if ev["type"] == "task.changed" && ev["task"]["id"] == fail_task.id {
                if let (Some(status), Some(flag)) = (
                    ev["task"]["status"].as_str(),
                    ev["task"]["landing"].as_bool(),
                ) {
                    fail_events.push((status.to_string(), flag));
                }
            }
        }
        if fail_events.len() < 2 || fail_events.last().map(|(_, f)| *f) != Some(false) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    assert_eq!(
        env.state.db.get_task(&fail_task.id).expect("get").unwrap().status,
        "awaiting_human"
    );
    assert!(!tracker.is_task_landing(&fail_task.id));
    let fail_flags: Vec<bool> = fail_events.iter().map(|(_, flag)| *flag).collect();
    assert!(
        fail_flags.len() >= 2
            && fail_flags[..fail_flags.len() - 1].iter().all(|&f| f)
            && fail_flags.last() == Some(&false),
        "check failure via spawn_land_completed_task must emit landing=[true, ..., false], got: {fail_flags:?}"
    );
    assert_eq!(
        fail_events.last().cloned(),
        Some(("awaiting_human".to_string(), false)),
        "final task.changed after check failure must report awaiting_human with landing=false"
    );
}

#[test]
fn rebase_conflict_auto_retries_once_then_holds_on_repeat() {
    let mut env = TestEnv::new("conflict-auto-retry");
    let repo = env.tmp.0.join("repo");
    init_git_repo(&repo);

    git_text(&repo, &["checkout", "-b", "warmstart/t1-conflict"]);
    commit_file(&repo, "README.md", "branch side\n", "branch edit");
    git_text(&repo, &["checkout", "main"]);
    let main_sha = commit_file(&repo, "README.md", "main side\n", "main edit");

    let project_id = env.insert_git_project(
        "proj-rc",
        "conflict-proj",
        &repo,
        json!({
            "landing": { "strategy": "merge-local", "target": "main" },
            "check": ["node -e \"process.exit(0)\""]
        }),
    );
    let task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "conflicting task".to_string(),
            project_id: Some(project_id.clone()),
            branch: Some("warmstart/t1-conflict".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1_000,
    )
    .expect("create task");

    let tracker = env.state.runtime_tracker.clone();
    let cache = CheckPassCache::new();
    let first = land_completed_task(&env.state, &tracker, &cache, &task.id, 10_000, 2_000)
        .expect("first land_completed_task");
    match first {
        AutoLandResult::AutoRetried {
            task_id,
            cause,
            reason,
        } => {
            assert_eq!(task_id, task.id);
            assert_eq!(cause, "conflicted");
            assert!(reason.contains("rebase conflict"), "reason: {reason}");
        }
        other => panic!("expected AutoRetried, got {other:?}"),
    }

    let after_first = env.state.db.get_task(&task.id).expect("get task").unwrap();
    assert_eq!(after_first.status, "ready");
    assert!(after_first.resolve_retry_asked_at.is_some());
    assert!(after_first.conflict_asked_at.is_some());
    assert_eq!(
        git_text(&repo, &["rev-parse", "main"]).to_ascii_lowercase(),
        main_sha
    );
    assert!(GitBackend
        .branch_exists(&repo, "warmstart/t1-conflict")
        .expect("branch preserved"));
    assert!(!repo.join(".git").join("rebase-merge").exists());
    assert!(!repo.join(".git").join("rebase-apply").exists());
    assert!(!tracker.is_task_landing(&task.id));
    assert_eq!(tracker.trunk_holder(&project_id), None);

    let msgs = task_messages(&env, &task.id);
    assert!(msgs
        .iter()
        .any(|(_, ev, _)| ev.as_deref() == Some("landing.failed")));
    assert_eq!(
        msgs.iter()
            .filter(|(text, _, _)| text == "Retrying once automatically")
            .count(),
        1
    );
    let instruction = msgs
        .iter()
        .rev()
        .find(|(text, _, _)| text.contains("does not rebase cleanly"))
        .map(|(text, _, _)| text.as_str())
        .expect("expected rebase instruction message");
    assert!(instruction.contains("warmstart/t1-conflict"));
    assert!(instruction.contains("main"));
    assert!(instruction.contains("node -e \"process.exit(0)\""));

    let landing_flags: Vec<bool> = env
        .drain_events()
        .into_iter()
        .filter(|ev| ev["type"] == "task.changed" && ev["task"]["id"] == task.id)
        .filter_map(|ev| ev["task"]["landing"].as_bool())
        .collect();
    assert!(
        landing_flags.len() >= 2
            && landing_flags[..landing_flags.len() - 1].iter().all(|&f| f)
            && landing_flags.last() == Some(&false),
        "expected landing=[true, ..., false], got: {landing_flags:?}"
    );

    // A second failure after the automatic retry has been spent must hold for human review.
    let second = land_completed_task(&env.state, &tracker, &cache, &task.id, 10_000, 3_000)
        .expect("second land_completed_task");
    match second {
        AutoLandResult::Held { task_id, reason } => {
            assert_eq!(task_id, task.id);
            assert!(reason.contains("rebase conflict"), "reason: {reason}");
        }
        other => panic!("expected Held on repeat failure, got {other:?}"),
    }

    let after_second = env.state.db.get_task(&task.id).expect("get task").unwrap();
    assert_eq!(after_second.status, "awaiting_human");
    assert_eq!(
        task_messages(&env, &task.id)
            .iter()
            .filter(|(text, _, _)| text == "Retrying once automatically")
            .count(),
        1
    );
}

#[test]
fn rebase_conflict_skips_auto_retry_when_setting_disabled_while_manual_works() {
    let env = TestEnv::new("conflict-auto-off");
    let repo = env.tmp.0.join("repo");
    init_git_repo(&repo);

    git_text(&repo, &["checkout", "-b", "warmstart/t1-off"]);
    commit_file(&repo, "README.md", "branch side\n", "branch edit");
    git_text(&repo, &["checkout", "main"]);
    commit_file(&repo, "README.md", "main side\n", "main edit");

    let project_id = env.insert_git_project(
        "proj-off",
        "conflict-off",
        &repo,
        json!({ "landing": { "strategy": "merge-local", "target": "main" } }),
    );
    let task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "auto retry disabled".to_string(),
            project_id: Some(project_id),
            branch: Some("warmstart/t1-off".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1_000,
    )
    .expect("create task");

    env.state
        .db
        .put_setting("autoResolveRetry", &json!(false), 1_000)
        .expect("disable autoResolveRetry");

    let tracker = RuntimeTracker::new();
    let cache = CheckPassCache::new();
    let outcome = land_completed_task(&env.state, &tracker, &cache, &task.id, 10_000, 2_000)
        .expect("land_completed_task");
    assert!(
        matches!(outcome, AutoLandResult::Held { .. }),
        "expected Held when autoResolveRetry is false, got {outcome:?}"
    );

    let after_hold = env.state.db.get_task(&task.id).expect("get task").unwrap();
    assert_eq!(after_hold.status, "awaiting_human");
    assert_eq!(after_hold.resolve_retry_asked_at, None);
    assert_eq!(
        task_messages(&env, &task.id)
            .iter()
            .filter(|(text, _, _)| text == "Retrying once automatically")
            .count(),
        0
    );

    let (status, resp) = dispatch_rpc(
        &env.state,
        &RpcRequest {
            id: RpcId::Number(1),
            method: "task.resolveRetry".to_string(),
            params: Some(json!({ "id": task.id })),
        },
    );
    assert_eq!(status, 200);
    let result = match resp {
        warmstart_protocol::RpcResponse::Ok(ok) => {
            assert!(ok.ok);
            ok.result
        }
        other => panic!("expected manual resolveRetry ok, got {other:?}"),
    };
    assert_eq!(result["started"], true);

    let after_manual = env.state.db.get_task(&task.id).expect("get task").unwrap();
    assert_eq!(after_manual.status, "ready");
    assert_eq!(after_manual.resolve_retry_asked_at, None);
}

#[test]
fn queued_landing_conflict_auto_retries_after_trunk_frees() {
    let env = TestEnv::new("queued-conflict-auto");
    let repo = env.tmp.0.join("repo");
    init_git_repo(&repo);

    git_text(&repo, &["checkout", "-b", "warmstart/t1-qconflict"]);
    commit_file(&repo, "README.md", "branch side\n", "branch edit");
    git_text(&repo, &["checkout", "main"]);
    commit_file(&repo, "README.md", "main side\n", "main edit");

    let project_id = env.insert_git_project(
        "proj-qc",
        "queued-conflict-proj",
        &repo,
        json!({ "landing": { "strategy": "merge-local", "target": "main" } }),
    );
    let task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "queued conflicting task".to_string(),
            project_id: Some(project_id.clone()),
            branch: Some("warmstart/t1-qconflict".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        1_000,
    )
    .expect("create task");

    let tracker = RuntimeTracker::new();
    let cache = CheckPassCache::new();
    tracker
        .try_acquire_trunk(&project_id, "other-task")
        .expect("acquire trunk");

    let queued = land_completed_task(&env.state, &tracker, &cache, &task.id, 10_000, 2_000)
        .expect("queue task");
    assert!(matches!(queued, AutoLandResult::Queued { .. }));

    tracker.release_trunk(&project_id, "other-task");
    assert_eq!(
        retry_queued_landings(&env.state, &tracker, &cache, 10_000, 3_000),
        0
    );

    let after = env.state.db.get_task(&task.id).expect("get task").unwrap();
    assert_eq!(after.status, "ready");
    assert!(after.resolve_retry_asked_at.is_some());
    assert!(task_messages(&env, &task.id)
        .iter()
        .any(|(text, _, _)| text.contains("does not rebase cleanly")));
}

#[test]
fn failing_check_mentioning_conflict_auto_retries_with_checks_cause() {
    let env = TestEnv::new("check-mentioning-conflict");
    let repo = env.tmp.0.join("repo");
    init_git_repo(&repo);

    git_text(&repo, &["checkout", "-b", "warmstart/t1-check-conflict"]);
    commit_file(&repo, "work.txt", "change\n", "work commit");
    git_text(&repo, &["checkout", "main"]);

    #[cfg(windows)]
    let fail_cmd = "echo FAIL rebase conflict test 1>&2 && exit /b 1";
    #[cfg(not(windows))]
    let fail_cmd = "echo 'FAIL rebase conflict test' >&2 && exit 1";

    let project_id = env.insert_git_project(
        "proj-cc",
        "check-conflict-proj",
        &repo,
        json!({
            "landing": { "strategy": "merge-local", "target": "main" },
            "check": [fail_cmd]
        }),
    );
    let task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "check mentions conflict".to_string(),
            project_id: Some(project_id),
            branch: Some("warmstart/t1-check-conflict".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1_000,
    )
    .expect("create task");

    let tracker = RuntimeTracker::new();
    let cache = CheckPassCache::new();
    let outcome = land_completed_task(&env.state, &tracker, &cache, &task.id, 10_000, 2_000)
        .expect("land_completed_task");
    match outcome {
        AutoLandResult::AutoRetried { cause, .. } => {
            assert_eq!(cause, "checksFailed");
        }
        other => panic!("expected AutoRetried(checksFailed), got {other:?}"),
    }

    let msgs = task_messages(&env, &task.id);
    assert!(msgs
        .iter()
        .any(|(text, _, _)| text.contains("project verification checks failed")));
    assert!(!msgs
        .iter()
        .any(|(text, _, _)| text.contains("does not rebase cleanly")));
}

#[test]
fn auto_land_leases_pool_worktree_so_concurrent_dispatch_cannot_steal_it() {
    use std::time::{Duration, Instant};

    let env = TestEnv::new("lease-pool-wt");
    let repo = env.tmp.0.join("repo");
    init_git_repo(&repo);

    let pool_dir = PathBuf::from(format!("{}_workspaces", repo.display()));
    let backend = GitBackend;
    let mut pool = WorktreePool::new(&backend, &repo, &pool_dir).expect("open pool");
    let slots = pool.ensure(1, "main").expect("ensure 1 slot");
    let ws1 = slots[0].clone();
    pool.prepare(1, "warmstart/t-land", "main")
        .expect("prepare ws1");
    commit_file(&ws1, "feature.txt", "land me\n", "feature commit");

    let started_marker = env.tmp.0.join("check-started.txt");
    let release_marker = env.tmp.0.join("check-release.txt");

    #[cfg(windows)]
    let gate_cmd = {
        let script = env.tmp.0.join("gate.ps1");
        let ps = format!(
            "Set-Content -Path '{}' -Value 'started'\n\
             $deadline = (Get-Date).AddSeconds(15)\n\
             while (-not (Test-Path '{}') -and (Get-Date) -lt $deadline) {{ Start-Sleep -Milliseconds 50 }}\n\
             if (-not (Test-Path '{}')) {{ exit 1 }}\n",
            started_marker.display(),
            release_marker.display(),
            release_marker.display(),
        );
        std::fs::write(&script, ps).expect("write gate.ps1");
        format!(
            "powershell -NoProfile -ExecutionPolicy Bypass -File \"{}\"",
            script.display()
        )
    };
    #[cfg(not(windows))]
    let gate_cmd = {
        let script = env.tmp.0.join("gate.sh");
        let sh = format!(
            "echo started > '{}'\n\
             i=0\n\
             while [ ! -f '{}' ] && [ $i -lt 300 ]; do sleep 0.05; i=$((i+1)); done\n\
             test -f '{}'\n",
            started_marker.display(),
            release_marker.display(),
            release_marker.display(),
        );
        std::fs::write(&script, sh).expect("write gate.sh");
        format!("sh \"{}\"", script.display())
    };

    let project_id = env.insert_git_project(
        "proj-lease",
        "lease-proj",
        &repo,
        json!({
            "poolSize": 1,
            "landing": { "strategy": "merge-local", "target": "main" },
            "check": [gate_cmd]
        }),
    );
    let project = env
        .state
        .db
        .get_project(&project_id)
        .expect("get project")
        .unwrap();

    let land_task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "task landing".to_string(),
            project_id: Some(project_id.clone()),
            branch: Some("warmstart/t-land".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        1_000,
    )
    .expect("create land task");
    let other_task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "other task".to_string(),
            project_id: Some(project_id.clone()),
            branch: Some("warmstart/t-other".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        1_000,
    )
    .expect("create other task");

    let tracker = RuntimeTracker::new();
    let cache = CheckPassCache::new();

    let state_bg = env.state.clone();
    let tracker_bg = tracker.clone();
    let cache_bg = cache.clone();
    let land_task_id = land_task.id.clone();
    let handle = std::thread::spawn(move || {
        land_completed_task(&state_bg, &tracker_bg, &cache_bg, &land_task_id, 20_000, 2_000)
    });

    let deadline = Instant::now() + Duration::from_secs(45);
    while !started_marker.exists() && Instant::now() < deadline {
        if handle.is_finished() {
            panic!("landing finished before reaching the check: {:?}", handle.join());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        started_marker.exists(),
        "check command did not start within 45s"
    );

    assert!(
        tracker.is_workspace_leased(&ws1),
        "auto_land must lease PoolWorktree while running verification checks"
    );
    let hold = claim_task_workspace(&env.state, &tracker, &other_task, &project);
    assert!(
        hold.is_err(),
        "concurrent claim_task_workspace must be held while auto_land leases ws1, got {hold:?}"
    );
    assert!(
        ws1.join("feature.txt").exists(),
        "ws1 files must remain intact while auto_land is verifying"
    );

    std::fs::write(&release_marker, "go").expect("write release marker");
    let result = handle
        .join()
        .expect("join land thread")
        .expect("land_completed_task");
    assert!(
        matches!(result, AutoLandResult::Landed { verified: true, .. }),
        "expected Landed(verified: true), got {result:?}"
    );
    assert!(
        !tracker.is_workspace_leased(&ws1),
        "auto_land must release PoolWorktree lease after landing"
    );
    let claimed = claim_task_workspace(&env.state, &tracker, &other_task, &project);
    assert!(
        claimed.is_ok(),
        "claim_task_workspace should succeed once auto_land finishes: {claimed:?}"
    );
}

#[test]
fn auto_land_queues_when_pool_worktree_is_leased_by_another_holder() {
    let env = TestEnv::new("queue-leased-wt");
    let repo = env.tmp.0.join("repo");
    init_git_repo(&repo);

    let pool_dir = PathBuf::from(format!("{}_workspaces", repo.display()));
    let backend = GitBackend;
    let mut pool = WorktreePool::new(&backend, &repo, &pool_dir).expect("open pool");
    let slots = pool.ensure(1, "main").expect("ensure 1 slot");
    let ws1 = slots[0].clone();
    pool.prepare(1, "warmstart/t-contended", "main")
        .expect("prepare ws1");
    commit_file(&ws1, "work.txt", "contended change\n", "work commit");

    let project_id = env.insert_git_project(
        "proj-ql",
        "queue-leased-proj",
        &repo,
        json!({
            "poolSize": 1,
            "landing": { "strategy": "merge-local", "target": "main" }
        }),
    );
    let task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "contended landing".to_string(),
            project_id: Some(project_id),
            branch: Some("warmstart/t-contended".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        1_000,
    )
    .expect("create task");

    let tracker = RuntimeTracker::new();
    let cache = CheckPassCache::new();
    let lease = tracker
        .try_acquire_workspace_guard(ws1.clone(), "dispatch:other")
        .expect("acquire external lease");

    let queued = land_completed_task(&env.state, &tracker, &cache, &task.id, 10_000, 2_000)
        .expect("queue contended landing");
    assert!(
        matches!(queued, AutoLandResult::Queued { .. }),
        "expected Queued when ws1 is leased, got {queued:?}"
    );
    assert!(
        !tracker.is_task_landing(&task.id),
        "landing flag must be cleared after queueing"
    );
    let after_queue = env.state.db.get_task(&task.id).expect("get task").unwrap();
    assert_eq!(after_queue.status, "landing_queued");

    drop(lease);
    let landed = land_completed_task(&env.state, &tracker, &cache, &task.id, 10_000, 3_000)
        .expect("land after lease release");
    assert!(
        matches!(landed, AutoLandResult::Landed { .. }),
        "expected Landed after lease release, got {landed:?}"
    );
    assert!(!tracker.is_workspace_leased(&ws1));
}

#[tokio::test]
async fn missing_target_branch_holds_queued_task_instead_of_cycling() {
    let mut env = TestEnv::new("missing-target-no-loop");
    let repo = env.tmp.0.join("repo");
    std::fs::create_dir_all(&repo).expect("create repo dir");
    git_text(&repo, &["init", "-b", "master"]);
    git_text(&repo, &["config", "user.email", "test@warmstart.local"]);
    git_text(&repo, &["config", "user.name", "Warmstart Test"]);
    // Create an orphan task branch commit while HEAD remains an unborn `master`,
    // matching keylease / t1852 where neither `main` nor `origin/main` resolves.
    git_text(&repo, &["checkout", "--orphan", "warmstart/t1-design"]);
    commit_file(&repo, "docs/design.md", "# design\n", "docs: add design");
    git_text(&repo, &["symbolic-ref", "HEAD", "refs/heads/master"]);

    let project_id = env.insert_git_project(
        "proj-missing-target",
        "keylease-test",
        &repo,
        json!({ "landing": { "finish": "commit-and-merge", "target": "main" } }),
    );
    let task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "design vault".to_string(),
            project_id: Some(project_id),
            branch: Some("warmstart/t1-design".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        1_000,
    )
    .expect("create task");
    env.state
        .db
        .write(|tx| {
            tx.execute(
                "update tasks set status = 'landing_queued', updated_at = ? where id = ?",
                (1_500i64, &task.id),
            )?;
            Ok(())
        })
        .expect("mark landing_queued");

    let tracker = env.state.runtime_tracker.clone();
    let cache = CheckPassCache::new();
    assert_eq!(
        spawn_queued_landings(&env.state, &tracker, &cache, 10_000, 2_000),
        1
    );

    let mut landing_flags = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        for ev in env.drain_events() {
            if ev["type"] == "task.changed" && ev["task"]["id"] == task.id {
                if let Some(flag) = ev["task"]["landing"].as_bool() {
                    landing_flags.push(flag);
                }
            }
        }
        if landing_flags.last() == Some(&false) && !tracker.is_task_landing(&task.id) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        landing_flags.last(),
        Some(&false),
        "expected landing to settle with landing=false, got {landing_flags:?}"
    );

    let after = env.state.db.get_task(&task.id).expect("get task").unwrap();
    assert_eq!(after.status, "awaiting_human");
    assert!(
        after
            .hold_reason
            .as_deref()
            .is_some_and(|r| r.contains("neither main nor origin/main resolves")),
        "unexpected hold_reason: {:?}",
        after.hold_reason
    );
    assert!(!tracker.is_task_landing(&task.id));
    assert!(task_messages(&env, &task.id)
        .iter()
        .any(|(text, event, _)| {
            event.as_deref() == Some("landing.failed")
                && text.contains("neither main nor origin/main resolves")
        }));
    assert_eq!(
        spawn_queued_landings(&env.state, &tracker, &cache, 10_000, 3_000),
        0,
        "held task must not be re-queued for landing"
    );
}

#[tokio::test]
async fn unexpected_auto_land_error_holds_queued_task_instead_of_cycling() {
    let mut env = TestEnv::new("unexpected-err-no-loop");
    let non_git = env.tmp.0.join("not-a-repo");
    std::fs::create_dir_all(&non_git).expect("create non-git dir");

    let project_id = env.insert_git_project(
        "proj-non-git",
        "non-git-proj",
        &non_git,
        json!({ "landing": { "finish": "commit-and-merge", "target": "main" } }),
    );
    let task = create_task(
        &env.state.db,
        TaskCreateInput {
            title: "queued task on broken repo".to_string(),
            project_id: Some(project_id),
            branch: Some("warmstart/t1-broken".to_string()),
            finish_policy: "commit-and-merge".to_string(),
            ..Default::default()
        },
        1_000,
    )
    .expect("create task");
    env.state
        .db
        .write(|tx| {
            tx.execute(
                "update tasks set status = 'landing_queued', updated_at = ? where id = ?",
                (1_500i64, &task.id),
            )?;
            Ok(())
        })
        .expect("mark landing_queued");

    let tracker = env.state.runtime_tracker.clone();
    let cache = CheckPassCache::new();
    assert_eq!(
        spawn_queued_landings(&env.state, &tracker, &cache, 10_000, 2_000),
        1
    );

    let mut landing_flags = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        for ev in env.drain_events() {
            if ev["type"] == "task.changed" && ev["task"]["id"] == task.id {
                if let Some(flag) = ev["task"]["landing"].as_bool() {
                    landing_flags.push(flag);
                }
            }
        }
        if landing_flags.last() == Some(&false) && !tracker.is_task_landing(&task.id) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        landing_flags.last(),
        Some(&false),
        "expected landing to settle with landing=false, got {landing_flags:?}"
    );

    let after = env.state.db.get_task(&task.id).expect("get task").unwrap();
    assert_eq!(after.status, "awaiting_human");
    assert!(
        after.hold_reason.as_deref().is_some_and(|r| !r.is_empty()),
        "expected non-empty hold_reason on error, got {:?}",
        after.hold_reason
    );
    assert!(!tracker.is_task_landing(&task.id));
    assert!(task_messages(&env, &task.id)
        .iter()
        .any(|(_, event, _)| event.as_deref() == Some("landing.failed")));
    assert_eq!(
        spawn_queued_landings(&env.state, &tracker, &cache, 10_000, 3_000),
        0,
        "held task must not be re-queued for landing"
    );
}
