use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use warmstart_db::{Db, NewProject, NewRun, NewWorker};
use warmstart_protocol::{ModelClass, TaskStatus};
use warmstart_vcs::{
    git, GitBackend, OriginAction, OriginApproval, RepoTrust, Rescue, VcsBackend, WorkspaceChanges,
    WorkspaceEntry,
};
use warmstart_workflow::approvals::{
    add_rule, evaluate, list_rules, record_approval, remove_rule, RuleEffect,
};
use warmstart_workflow::landing::{
    build_loose_end_for_branch, coordinate_landing, dismiss_loose_end,
    filter_undismissed_loose_ends, is_loose_end_dismissed, undismiss_loose_end, ExecutedLand,
    LandingOutcome, LandingRequest, LandingStrategy, LooseEndKind, TaskCommitInput,
};
use warmstart_workflow::lifecycle::{
    add_dependency, admit, admit_blocked, admit_scheduled, attach_dependency, cancel_task,
    complete_by_signal, complete_run_for_await_human, create_task, delete_task, detach_dependency,
    handle_clean_exit, resume_task, set_status, CallerKind, CancelOptions, DeleteOptions,
    DependencyRequirement, StatusExtra, TaskCreateInput,
};
use warmstart_workflow::questions::{create_question, open_questions, NewQuestionInput};
use warmstart_workflow::review::{
    authorship_of, cancel_review, complete_review, composite, create_pending_review,
    graded_adapters_of, refuse_review, revoke_reviews, select_peer_reviewer,
    AdapterReviewCapability, DimensionScore, PendingReviewInput, ReviewDimension, ReviewScores,
    RUBRIC_VERSION,
};
use warmstart_workflow::split::{
    apply_split, delegation_of_child, delegation_status_for, delegations_for,
    ensure_delegation_token, report_delegation_if_settled, set_delegation_policy, validate_split,
    verify_delegation_token, DelegationChildDefaults, SplitPiece, SplitPlan, MAX_SPLIT_PIECES,
};
use warmstart_workflow::WorkflowError;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart_wf_{label}_{}_{}",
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

fn open_temp_db(dir: &TempDir) -> Db {
    Db::open(dir.path().join("test.sqlite")).expect("open sqlite db")
}

fn seed_worker(db: &Db, id: &str, adapter_id: &str, enabled: bool, grading_enabled: bool) {
    let mut w = db
        .insert_worker(&NewWorker {
            id: id.into(),
            adapter_id: adapter_id.into(),
            label: id.into(),
            isolation_root: format!("iso/{id}"),
            created_at: 1000,
        })
        .expect("insert worker");
    w.enabled = enabled;
    w.grading_enabled = grading_enabled;
    db.update_worker(&w).expect("update worker");
}

fn seed_work_run(db: &Db, run_id: &str, task_id: &str, worker_id: &str, adapter_id: &str) {
    db.insert_run(&NewRun {
        id: run_id.into(),
        worker_id: worker_id.into(),
        started_at: 1000,
        task_id: Some(task_id.into()),
        project_id: None,
        session_id: None,
        adapter_id: Some(adapter_id.into()),
        model: Some("test-model".into()),
    })
    .expect("insert run");
}

fn seed_project(db: &Db, id: &str, root: &Path) {
    db.insert_project(&NewProject {
        id: id.into(),
        name: id.into(),
        root: root.to_string_lossy().to_string(),
        vcs: "git".into(),
        created_at: 1000,
    })
    .expect("insert project");
}

struct MockVcs {
    baseline: String,
    own_commits: usize,
}

impl VcsBackend for MockVcs {
    fn add_workspace(&self, _: &Path, _: &Path, _: &str) -> warmstart_vcs::Result<()> {
        Ok(())
    }
    fn list_workspaces(&self, _: &Path) -> warmstart_vcs::Result<Vec<WorkspaceEntry>> {
        Ok(vec![])
    }
    fn current_branch(&self, _: &Path) -> warmstart_vcs::Result<Option<String>> {
        Ok(Some("warmstart/t1-test".into()))
    }
    fn changes(&self, _: &Path) -> warmstart_vcs::Result<WorkspaceChanges> {
        Ok(WorkspaceChanges::default())
    }
    fn branch_exists(&self, _: &Path, _: &str) -> warmstart_vcs::Result<bool> {
        Ok(true)
    }
    fn create_branch(&self, _: &Path, _: &str, _: &str) -> warmstart_vcs::Result<()> {
        Ok(())
    }
    fn switch_branch(&self, _: &Path, _: &str, _: Option<&str>) -> warmstart_vcs::Result<()> {
        Ok(())
    }
    fn catch_up_empty_branch(&self, _: &Path, _: &str, _: &str) -> warmstart_vcs::Result<()> {
        Ok(())
    }
    fn detach_workspace(&self, _: &Path, _: &str) -> warmstart_vcs::Result<()> {
        Ok(())
    }
    fn rescue_dirty(&self, _: &Path, _: &str) -> warmstart_vcs::Result<Option<Rescue>> {
        Ok(None)
    }
    fn landed_ref(&self, _: &Path, _: &str) -> warmstart_vcs::Result<String> {
        Ok(self.baseline.clone())
    }
    fn commits_only_on(
        &self,
        _: &Path,
        _: &str,
        _: &str,
        _: &[&str],
    ) -> warmstart_vcs::Result<usize> {
        Ok(self.own_commits)
    }
}

fn init_git_repo_with_origin(dir: &TempDir) -> (PathBuf, PathBuf) {
    let bare = dir.path().join("origin.git");
    let work = dir.path().join("work");
    fs::create_dir_all(&bare).unwrap();
    fs::create_dir_all(&work).unwrap();

    git(&bare, &["init", "--bare", "-b", "main"]).unwrap();
    git(&work, &["init", "-b", "main"]).unwrap();
    git(&work, &["config", "user.name", "Test User"]).unwrap();
    git(&work, &["config", "user.email", "test@example.com"]).unwrap();
    fs::write(work.join("README.md"), "base\n").unwrap();
    git(&work, &["add", "README.md"]).unwrap();
    git(&work, &["commit", "-m", "initial"]).unwrap();
    git(
        &work,
        &["remote", "add", "origin", bare.to_str().expect("utf8 path")],
    )
    .unwrap();
    git(&work, &["push", "-u", "origin", "main"]).unwrap();

    (work, bare)
}

#[test]
fn set_status_admits_dependents_from_inside_and_respects_requirement() {
    let dir = TempDir::new("set_status_admit");
    let db = open_temp_db(&dir);

    let a = create_task(
        &db,
        TaskCreateInput {
            title: "prereq".into(),
            ..Default::default()
        },
        1000,
    )
    .unwrap();
    let b_completed = create_task(
        &db,
        TaskCreateInput {
            title: "needs completed".into(),
            status: Some(TaskStatus::Blocked),
            ..Default::default()
        },
        1001,
    )
    .unwrap();
    let c_settled = create_task(
        &db,
        TaskCreateInput {
            title: "needs settled".into(),
            status: Some(TaskStatus::Blocked),
            ..Default::default()
        },
        1002,
    )
    .unwrap();

    attach_dependency(
        &db,
        &b_completed.id,
        &a.id,
        DependencyRequirement::Completed,
        1003,
    )
    .unwrap();
    attach_dependency(
        &db,
        &c_settled.id,
        &a.id,
        DependencyRequirement::Settled,
        1004,
    )
    .unwrap();

    // Non-settled transition must NOT admit dependents.
    set_status(&db, &a.id, TaskStatus::Running, StatusExtra::default(), 1010).unwrap();
    assert_eq!(db.get_task(&b_completed.id).unwrap().unwrap().status, "blocked");
    assert_eq!(db.get_task(&c_settled.id).unwrap().unwrap().status, "blocked");

    // Failing `a` admits `settled` dependent inside set_status, leaves `completed` dependent blocked.
    set_status(&db, &a.id, TaskStatus::Failed, StatusExtra::default(), 1020).unwrap();
    assert_eq!(db.get_task(&c_settled.id).unwrap().unwrap().status, "ready");
    assert_eq!(db.get_task(&b_completed.id).unwrap().unwrap().status, "blocked");

    // Completing `a` admits `completed` dependent directly inside set_status.
    set_status(&db, &a.id, TaskStatus::Completed, StatusExtra::default(), 1030).unwrap();
    assert_eq!(db.get_task(&b_completed.id).unwrap().unwrap().status, "ready");

    // Detaching edge and re-admitting works cleanly.
    let d = create_task(
        &db,
        TaskCreateInput {
            title: "detachable".into(),
            ..Default::default()
        },
        1031,
    )
    .unwrap();
    let e = create_task(
        &db,
        TaskCreateInput {
            title: "waits on d".into(),
            ..Default::default()
        },
        1032,
    )
    .unwrap();
    assert_eq!(
        attach_dependency(&db, &e.id, &d.id, DependencyRequirement::Completed, 1033).unwrap(),
        TaskStatus::Blocked
    );
    assert_eq!(detach_dependency(&db, &e.id, &d.id, 1034).unwrap(), TaskStatus::Ready);
}

#[test]
fn admit_blocked_backstop_and_admit_scheduled_work() {
    let dir = TempDir::new("backstop");
    let db = open_temp_db(&dir);

    let a = create_task(
        &db,
        TaskCreateInput {
            title: "a".into(),
            ..Default::default()
        },
        1000,
    )
    .unwrap();
    let b = create_task(
        &db,
        TaskCreateInput {
            title: "b".into(),
            status: Some(TaskStatus::Blocked),
            ..Default::default()
        },
        1001,
    )
    .unwrap();
    add_dependency(&db, &b.id, &a.id, DependencyRequirement::Completed).unwrap();

    // Simulate out-of-band DB update bypassing set_status.
    db.write(|tx| {
        tx.execute("update tasks set status = 'completed' where id = ?", (&a.id,))?;
        Ok(())
    })
    .unwrap();
    assert_eq!(db.get_task(&b.id).unwrap().unwrap().status, "blocked");

    let released = admit_blocked(&db, 1010).unwrap();
    assert_eq!(released, 1);
    assert_eq!(db.get_task(&b.id).unwrap().unwrap().status, "ready");

    // Scheduled tasks release only when due.
    let future = create_task(
        &db,
        TaskCreateInput {
            title: "future".into(),
            not_before: Some(5000),
            ..Default::default()
        },
        1000,
    )
    .unwrap();
    assert_eq!(future.status, "scheduled");
    assert_eq!(admit_scheduled(&db, 4999).unwrap(), 0);
    assert_eq!(admit_scheduled(&db, 5000).unwrap(), 1);
    assert_eq!(db.get_task(&future.id).unwrap().unwrap().status, "ready");
}

#[test]
fn conversation_parent_settled_edge_never_reparks_non_blocked() {
    let dir = TempDir::new("conv");
    let db = open_temp_db(&dir);

    let conv = create_task(
        &db,
        TaskCreateInput {
            title: "conv".into(),
            kind: "conversation".into(),
            ..Default::default()
        },
        1000,
    )
    .unwrap();
    let child = create_task(
        &db,
        TaskCreateInput {
            title: "child".into(),
            ..Default::default()
        },
        1001,
    )
    .unwrap();
    add_dependency(&db, &conv.id, &child.id, DependencyRequirement::Settled).unwrap();

    // Ready conversation must NOT be re-parked by an unmet `settled` edge.
    assert_eq!(admit(&db, &conv.id, 1002).unwrap(), TaskStatus::Ready);

    // If explicitly blocked, settling the child releases it.
    set_status(&db, &conv.id, TaskStatus::Blocked, StatusExtra::default(), 1003).unwrap();
    set_status(&db, &child.id, TaskStatus::Cancelled, StatusExtra::default(), 1004).unwrap();
    assert_eq!(db.get_task(&conv.id).unwrap().unwrap().status, "ready");
}

#[test]
fn cycle_detection_and_self_dependency_are_rejected() {
    let dir = TempDir::new("cycles");
    let db = open_temp_db(&dir);

    let a = create_task(
        &db,
        TaskCreateInput {
            title: "a".into(),
            ..Default::default()
        },
        1000,
    )
    .unwrap();
    let b = create_task(
        &db,
        TaskCreateInput {
            title: "b".into(),
            ..Default::default()
        },
        1001,
    )
    .unwrap();
    let c = create_task(
        &db,
        TaskCreateInput {
            title: "c".into(),
            ..Default::default()
        },
        1002,
    )
    .unwrap();

    assert!(add_dependency(&db, &a.id, &a.id, DependencyRequirement::Completed).is_err());
    add_dependency(&db, &b.id, &a.id, DependencyRequirement::Completed).unwrap();
    add_dependency(&db, &c.id, &b.id, DependencyRequirement::Completed).unwrap();
    let err = add_dependency(&db, &a.id, &c.id, DependencyRequirement::Completed).unwrap_err();
    assert!(matches!(err, WorkflowError::Conflict(_)));
}

#[test]
fn completion_contract_requires_task_complete_signal_not_clean_exit() {
    let dir = TempDir::new("completion");
    let db = open_temp_db(&dir);

    seed_worker(&db, "w1", "claude-code", true, true);
    let task = create_task(
        &db,
        TaskCreateInput {
            title: "work".into(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1000,
    )
    .unwrap();
    let dep = create_task(
        &db,
        TaskCreateInput {
            title: "after".into(),
            status: Some(TaskStatus::Blocked),
            ..Default::default()
        },
        1001,
    )
    .unwrap();
    add_dependency(&db, &dep.id, &task.id, DependencyRequirement::Completed).unwrap();
    seed_work_run(&db, "run1", &task.id, "w1", "claude-code");

    // Clean exit code 0 without `task_complete` MUST NOT mark completed.
    let exit_out = handle_clean_exit(&db, &task.id, "run1", 0, 1010).unwrap();
    assert!(!exit_out.completed);
    assert_eq!(exit_out.resulting_status, TaskStatus::AwaitingHuman);
    assert_eq!(db.get_task(&task.id).unwrap().unwrap().status, "awaiting_human");
    assert_eq!(db.get_task(&dep.id).unwrap().unwrap().status, "blocked");
    assert_eq!(
        db.get_run("run1").unwrap().unwrap().outcome.as_deref(),
        Some("exited_without_signal")
    );

    // Explicit `task_complete` signal completes the task and admits dependent.
    seed_work_run(&db, "run2", &task.id, "w1", "claude-code");
    let done = complete_by_signal(&db, &task.id, Some("run2"), "finished work", 1020).unwrap();
    assert_eq!(done.status, "completed");
    assert_eq!(db.get_task(&dep.id).unwrap().unwrap().status, "ready");
    assert_eq!(
        db.get_run("run2").unwrap().unwrap().outcome.as_deref(),
        Some("completed")
    );
}

#[test]
fn cancel_winds_down_without_destroying_and_delete_is_human_only_preserving_runs() {
    let dir = TempDir::new("cancel_delete");
    let db = open_temp_db(&dir);

    seed_worker(&db, "w1", "claude-code", true, true);
    let parent = create_task(
        &db,
        TaskCreateInput {
            title: "parent".into(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1000,
    )
    .unwrap();
    let child = create_task(
        &db,
        TaskCreateInput {
            title: "child".into(),
            parent_task_id: Some(parent.id.clone()),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1001,
    )
    .unwrap();
    seed_work_run(&db, "rp", &parent.id, "w1", "claude-code");
    seed_work_run(&db, "rc", &child.id, "w1", "claude-code");

    // Human cancel defaults to paused_user and closes open runs without deleting them.
    let cres = cancel_task(
        &db,
        &parent.id,
        CancelOptions {
            reason: Some("hold".into()),
            by: "human".into(),
            target_status: None,
        },
        1010,
    )
    .unwrap();
    assert_eq!(cres.status, TaskStatus::PausedUser);
    assert_eq!(cres.cancelled_children, vec![child.id.clone()]);
    assert_eq!(cres.closed_runs, 2);
    assert!(db.get_run("rp").unwrap().is_some());
    assert!(db.get_run("rc").unwrap().is_some());
    assert_eq!(db.get_task(&child.id).unwrap().unwrap().status, "paused_user");

    // Resume clears cancel state and returns to ready.
    let resumed = resume_task(&db, &parent.id, 1020).unwrap();
    assert_eq!(resumed.status, "ready");
    assert!(resumed.cancel_json.is_none());

    // Delete is strictly human-only.
    let err = delete_task(
        &db,
        &parent.id,
        &CallerKind::Agent {
            task_id: Some(parent.id.clone()),
        },
        DeleteOptions::default(),
        1030,
    )
    .unwrap_err();
    assert!(matches!(err, WorkflowError::Forbidden(_)));

    let err_sys = delete_task(
        &db,
        &parent.id,
        &CallerKind::System,
        DeleteOptions::default(),
        1031,
    )
    .unwrap_err();
    assert!(matches!(err_sys, WorkflowError::Forbidden(_)));

    // Parent has a non-deleted child -> refused without force.
    let conflict = delete_task(
        &db,
        &parent.id,
        &CallerKind::Human,
        DeleteOptions::default(),
        1032,
    )
    .unwrap_err();
    assert!(matches!(conflict, WorkflowError::Conflict(_)));

    // Add open question + approval on child, then soft-delete child.
    create_question(
        &db,
        NewQuestionInput {
            id: Some("q1".into()),
            session_id: "s1".into(),
            run_id: Some("rc".into()),
            task_id: Some(child.id.clone()),
            project_id: None,
            origin: "mcp".into(),
            kind: "ask".into(),
            question: "proceed?".into(),
            header: None,
            options_json: None,
            wait_ms: Some(10_000),
            action_json: None,
        },
        1035,
    )
    .unwrap();
    record_approval(
        &db,
        warmstart_workflow::approvals::NewApprovalInput {
            id: Some("a1".into()),
            session_id: "s1".into(),
            run_id: Some("rc".into()),
            task_id: Some(child.id.clone()),
            project_id: None,
            origin: "mcp".into(),
            tool: "bash".into(),
            target: Some("rm -rf tmp".into()),
            summary: "cleanup".into(),
            policy_result: RuleEffect::Ask,
            matched_rule: None,
            deadline_at: None,
            escalate_after_ms: 60_000,
        },
        1036,
    )
    .unwrap();

    let soft = delete_task(
        &db,
        &child.id,
        &CallerKind::Human,
        DeleteOptions::default(),
        1040,
    )
    .unwrap();
    assert!(!soft.hard);
    assert_eq!(soft.voided_questions, 1);
    assert_eq!(soft.voided_approvals, 1);
    assert!(db.get_task(&child.id).unwrap().unwrap().deleted_at.is_some());
    assert!(open_questions(&db, Some(&child.id)).unwrap().is_empty());

    // Hard-delete detaches runs and never deletes them.
    let hard = delete_task(
        &db,
        &parent.id,
        &CallerKind::Human,
        DeleteOptions {
            force: true,
            hard: true,
        },
        1050,
    )
    .unwrap();
    assert!(hard.hard);
    assert_eq!(hard.detached_runs, 1);
    assert!(db.get_task(&parent.id).unwrap().is_none());
    let detached_run = db.get_run("rp").unwrap().expect("run MUST be preserved");
    assert!(detached_run.task_id.is_none());
}

#[test]
fn validate_and_apply_split_enforces_rules_and_reports_delegation_once() {
    let dir = TempDir::new("split");
    let db = open_temp_db(&dir);

    seed_project(&db, "p1", dir.path());
    seed_worker(&db, "w-ok", "claude-code", true, true);
    seed_worker(&db, "w-off", "claude-code", false, true);

    let parent = create_task(
        &db,
        TaskCreateInput {
            title: "parent".into(),
            project_id: Some("p1".into()),
            branch: Some("warmstart/t1-parent".into()),
            mandate_json: r#"{"allowed":["delegate","split"],"maxChildren":3,"allowedTiers":["low","med"]}"#.into(),
            ..Default::default()
        },
        1000,
    )
    .unwrap();
    let token = ensure_delegation_token(&db, &parent.id).unwrap();
    assert!(verify_delegation_token(&db, &parent.id, &token).unwrap());
    assert!(!verify_delegation_token(&db, &parent.id, "wrong").unwrap());

    // Policy cannot widen mandate max_children or tiers.
    let widen_err = set_delegation_policy(
        &db,
        &parent.id,
        &DelegationChildDefaults {
            max_children: Some(MAX_SPLIT_PIECES),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(matches!(widen_err, WorkflowError::Forbidden(_)));

    let widen_tier_err = set_delegation_policy(
        &db,
        &parent.id,
        &DelegationChildDefaults {
            allowed_tiers: Some(vec![ModelClass::High]),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(matches!(widen_tier_err, WorkflowError::Forbidden(_)));

    // Reject forward dep, self dep, duplicate instruction, disabled worker, bad token, high tier.
    let bad_plan = SplitPlan {
        delegation: true,
        delegation_token: Some("bad-token".into()),
        requested: true,
        pieces: vec![
            SplitPiece {
                instruction: "do step one".into(),
                depends_on: vec![1], // forward
                class: Some(ModelClass::High),
                worker: Some("w-off".into()),
                ..Default::default()
            },
            SplitPiece {
                instruction: "do  step   one".into(), // duplicate normalized
                depends_on: vec![1],                 // self
                ..Default::default()
            },
        ],
    };
    let errs = match validate_split(&db, &parent.id, &bad_plan).unwrap_err() {
        WorkflowError::ValidationFailed(e) => e,
        other => panic!("expected ValidationFailed, got {other:?}"),
    };
    assert!(errs.iter().any(|e| e.contains("token")));
    assert!(errs.iter().any(|e| e.contains("forward")));
    assert!(errs.iter().any(|e| e.contains("duplicate")));
    assert!(errs.iter().any(|e| e.contains("disabled")));
    assert!(errs.iter().any(|e| e.contains("itself")));
    assert!(errs.iter().any(|e| e.contains("High")));

    // Non-delegation split requires >= 2 pieces.
    let single_non_delegation = SplitPlan {
        delegation: false,
        delegation_token: None,
        requested: false,
        pieces: vec![SplitPiece {
            instruction: "only one".into(),
            ..Default::default()
        }],
    };
    assert!(matches!(
        validate_split(&db, &parent.id, &single_non_delegation),
        Err(WorkflowError::ValidationFailed(_))
    ));

    // Fan-out cap enforced (maxChildren = 3).
    let too_many = SplitPlan {
        delegation: true,
        delegation_token: Some(token.clone()),
        requested: false,
        pieces: (0..4)
            .map(|i| SplitPiece {
                instruction: format!("unique task {i}"),
                ..Default::default()
            })
            .collect(),
    };
    assert!(matches!(
        validate_split(&db, &parent.id, &too_many),
        Err(WorkflowError::ValidationFailed(_))
    ));

    // Valid delegation split with backward dep.
    let ok_plan = SplitPlan {
        delegation: true,
        delegation_token: Some(token),
        requested: true,
        pieces: vec![
            SplitPiece {
                instruction: "build module A".into(),
                worker: Some("w-ok".into()),
                class: Some(ModelClass::Med),
                ..Default::default()
            },
            SplitPiece {
                instruction: "wire module A".into(),
                depends_on: vec![0],
                class: Some(ModelClass::Low),
                ..Default::default()
            },
        ],
    };
    let applied = apply_split(&db, &parent.id, &ok_plan, 1050).unwrap();
    let del_id = applied.delegation_id.expect("delegation id");
    assert_eq!(applied.child_ids.len(), 2);
    assert_eq!(db.get_task(&parent.id).unwrap().unwrap().status, "blocked");
    assert_eq!(
        db.get_task(&applied.child_ids[0]).unwrap().unwrap().status,
        "ready"
    );
    assert_eq!(
        db.get_task(&applied.child_ids[1]).unwrap().unwrap().status,
        "blocked"
    );
    assert_eq!(delegations_for(&db, &parent.id).unwrap().len(), 1);
    assert_eq!(
        delegation_of_child(&db, &applied.child_ids[1])
            .unwrap()
            .unwrap()
            .id,
        del_id
    );

    // Before settling, report_delegation_if_settled returns None.
    assert!(report_delegation_if_settled(&db, &del_id, 1060).unwrap().is_none());

    // Complete child 0 -> automatically admits child 1!
    complete_by_signal(&db, &applied.child_ids[0], None, "done A", 1070).unwrap();
    assert_eq!(
        db.get_task(&applied.child_ids[1]).unwrap().unwrap().status,
        "ready"
    );
    assert_eq!(db.get_task(&parent.id).unwrap().unwrap().status, "blocked");

    // Settle child 1 -> parent automatically admitted AND delegation CAS fires exactly once!
    complete_by_signal(&db, &applied.child_ids[1], None, "done wire", 1080).unwrap();
    assert_eq!(db.get_task(&parent.id).unwrap().unwrap().status, "ready");
    let status = delegation_status_for(&db, &del_id).unwrap();
    assert!(status.all_settled);
    assert_eq!(status.completed, 2);

    assert!(report_delegation_if_settled(&db, &del_id, 1090).unwrap().is_some());
    assert!(report_delegation_if_settled(&db, &del_id, 1091).unwrap().is_none());
}

#[test]
fn peer_review_excludes_by_adapter_and_enforces_write_time_guard() {
    let dir = TempDir::new("review");
    let db = open_temp_db(&dir);

    // Two distinct accounts on `claude-code`, one on `openai-compatible`.
    seed_worker(&db, "w-claude-1", "claude-code", true, true);
    seed_worker(&db, "w-claude-2", "claude-code", true, true);
    seed_worker(&db, "w-codex-1", "openai-compatible", true, true);

    let task = create_task(
        &db,
        TaskCreateInput {
            title: "feature".into(),
            ..Default::default()
        },
        1000,
    )
    .unwrap();
    seed_work_run(&db, "work1", &task.id, "w-claude-1", "claude-code");

    let authorship = authorship_of(&db, &task.id).unwrap().unwrap();
    assert_eq!(authorship.subject_adapter, "claude-code");
    assert!(!authorship.mixed);

    let mut caps = HashMap::new();
    caps.insert(
        "claude-code".into(),
        AdapterReviewCapability {
            adapter_id: "claude-code".into(),
            has_read_only_mode: true,
            supports_stream_transport: true,
        },
    );
    caps.insert(
        "openai-compatible".into(),
        AdapterReviewCapability {
            adapter_id: "openai-compatible".into(),
            has_read_only_mode: true,
            supports_stream_transport: true,
        },
    );

    // Second Claude account MUST be excluded by adapter, so codex is chosen.
    let selected = select_peer_reviewer(&db, &task.id, &caps, &HashMap::new()).unwrap();
    assert_eq!(selected.worker_id, "w-codex-1");
    assert_eq!(selected.adapter_id, "openai-compatible");

    // Write-time guard refuses self-adapter even with a different worker ID.
    let self_err = create_pending_review(
        &db,
        PendingReviewInput {
            id: None,
            task_id: task.id.clone(),
            run_id: "rev-bad".into(),
            reviewer_worker_id: "w-claude-2".into(),
            reviewer_adapter: "claude-code".into(),
            reviewer_model: None,
            base_sha: None,
            head_sha: None,
            blinded: true,
        },
        1010,
    )
    .unwrap_err();
    assert!(matches!(self_err, WorkflowError::Forbidden(_)));

    // Write-time guard refuses empty reviewer identity.
    let empty_err = create_pending_review(
        &db,
        PendingReviewInput {
            id: None,
            task_id: task.id.clone(),
            run_id: "rev-empty".into(),
            reviewer_worker_id: "".into(),
            reviewer_adapter: "openai-compatible".into(),
            reviewer_model: None,
            base_sha: None,
            head_sha: None,
            blinded: true,
        },
        1011,
    )
    .unwrap_err();
    assert!(matches!(empty_err, WorkflowError::InvalidInput(_)));

    // Create & complete a valid cross-adapter review.
    let mut scores = ReviewScores::new();
    scores.insert(
        ReviewDimension::RequirementFidelity,
        DimensionScore {
            score: Some(8.0),
            rationale: "matches spec".into(),
        },
    );
    scores.insert(
        ReviewDimension::Correctness,
        DimensionScore {
            score: Some(9.0),
            rationale: "solid".into(),
        },
    );
    scores.insert(
        ReviewDimension::Tests,
        DimensionScore {
            score: None, // N/A must neither drag down nor produce 0
            rationale: "docs only".into(),
        },
    );
    // Weighted mean: (0.2*8 + 0.2*9) / 0.4 = 8.5
    assert_eq!(composite(&scores, RUBRIC_VERSION), Some(8.5));
    assert_eq!(composite(&ReviewScores::new(), RUBRIC_VERSION), None);

    let pending = create_pending_review(
        &db,
        PendingReviewInput {
            id: Some("rev1".into()),
            task_id: task.id.clone(),
            run_id: "rev-run-1".into(),
            reviewer_worker_id: selected.worker_id.clone(),
            reviewer_adapter: selected.adapter_id.clone(),
            reviewer_model: selected.model.clone(),
            base_sha: Some("aaa".into()),
            head_sha: Some("bbb".into()),
            blinded: true,
        },
        1020,
    )
    .unwrap();
    let done = complete_review(
        &db,
        &pending.id,
        &scores,
        "good patch",
        &["clean".into()],
        false,
        1030,
    )
    .unwrap();
    assert_eq!(done.composite, Some(8.5));
    assert_eq!(graded_adapters_of(&db, &task.id).unwrap().len(), 1);

    let t = db.get_task(&task.id).unwrap().unwrap();
    assert_eq!(t.quality_review_id.as_deref(), Some("rev1"));
    assert_eq!(t.quality_reviewer.as_deref(), Some("openai-compatible"));
    assert_eq!(t.quality_review_score, Some(8.5));
    assert_eq!(t.quality_review_count, 1);

    // No eligible peer remains now (claude excluded as author, codex already graded).
    let no_peer = select_peer_reviewer(&db, &task.id, &caps, &HashMap::new()).unwrap_err();
    match no_peer {
        WorkflowError::NoEligibleReviewer(reasons) => {
            assert_eq!(reasons.len(), 3);
            assert!(reasons.iter().any(|r| r.reason == "author_adapter"));
            assert!(reasons.iter().any(|r| r.reason == "already_graded"));
        }
        other => panic!("expected NoEligibleReviewer, got {other:?}"),
    }

    // Refuse / cancel / revoke semantics.
    revoke_reviews(&db, &task.id, "withdrawn", 1040).unwrap();
    let t_after = db.get_task(&task.id).unwrap().unwrap();
    assert_eq!(t_after.quality_review_count, 0);
    assert!(t_after.quality_review_score.is_none());
    assert!(t_after.quality_review_id.is_none());

    let p2 = create_pending_review(
        &db,
        PendingReviewInput {
            id: Some("rev2".into()),
            task_id: task.id.clone(),
            run_id: "rev-run-2".into(),
            reviewer_worker_id: "w-codex-1".into(),
            reviewer_adapter: "openai-compatible".into(),
            reviewer_model: None,
            base_sha: None,
            head_sha: None,
            blinded: true,
        },
        1050,
    )
    .unwrap();
    refuse_review(&db, &p2.id, "diff unreadable", 1051).unwrap();
    let p3 = create_pending_review(
        &db,
        PendingReviewInput {
            id: Some("rev3".into()),
            task_id: task.id.clone(),
            run_id: "rev-run-3".into(),
            reviewer_worker_id: "w-codex-1".into(),
            reviewer_adapter: "openai-compatible".into(),
            reviewer_model: None,
            base_sha: None,
            head_sha: None,
            blinded: true,
        },
        1052,
    )
    .unwrap();
    cancel_review(&db, &p3.id, "operator stopped", 1053).unwrap();
    assert_eq!(db.get_task(&task.id).unwrap().unwrap().quality_review_count, 0);
}

#[test]
fn landing_guards_busy_trunk_empty_commits_and_loose_ends() {
    let dir = TempDir::new("landing_mock");
    let db = open_temp_db(&dir);

    let task = create_task(
        &db,
        TaskCreateInput {
            title: "land me".into(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1000,
    )
    .unwrap();

    // 1. Empty commit guard (0 own commits).
    let empty_vcs = MockVcs {
        baseline: "origin/main".into(),
        own_commits: 0,
    };
    let req = LandingRequest {
        task_id: &task.id,
        project_id: "p1",
        workspace_path: dir.path(),
        branch: "warmstart/t1-land-me",
        target: "main",
        strategy: LandingStrategy::MergeLocal,
        trunk_busy_by: None,
        origin_approval: None,
        also_exclude_refs: &[],
    };
    let out = coordinate_landing(
        &db,
        &empty_vcs,
        &req,
        |_| RepoTrust::Own,
        |_| panic!("must not execute on empty commits"),
        1010,
    )
    .unwrap();
    assert!(matches!(out, LandingOutcome::EmptyCommitGuard { .. }));
    assert_eq!(db.get_task(&task.id).unwrap().unwrap().status, "awaiting_human");

    // 2. Busy trunk -> landing_queued hold (never failed), idempotent.
    let vcs = MockVcs {
        baseline: "origin/main".into(),
        own_commits: 2,
    };
    let busy_req = LandingRequest {
        trunk_busy_by: Some("other-task"),
        ..req.clone()
    };
    let q1 = coordinate_landing(
        &db,
        &vcs,
        &busy_req,
        |_| RepoTrust::Own,
        |_| panic!("must not execute when trunk busy"),
        1020,
    )
    .unwrap();
    assert!(matches!(q1, LandingOutcome::Queued { .. }));
    assert_eq!(db.get_task(&task.id).unwrap().unwrap().status, "landing_queued");

    let q2 = coordinate_landing(
        &db,
        &vcs,
        &busy_req,
        |_| RepoTrust::Own,
        |_| panic!("must not execute when trunk busy"),
        1025,
    )
    .unwrap();
    assert!(matches!(q2, LandingOutcome::Queued { .. }));

    // 3. Backstop base == head refuses to claim landed.
    let same_sha = coordinate_landing(
        &db,
        &vcs,
        &req,
        |_| RepoTrust::Own,
        |_| {
            Ok(ExecutedLand {
                base_sha: "abc123".into(),
                head_sha: "abc123".into(),
                commits: vec![],
            })
        },
        1030,
    )
    .unwrap();
    assert!(matches!(same_sha, LandingOutcome::EmptyCommitGuard { .. }));

    // 4. Loose end creation + dismissal persistence.
    let loose = build_loose_end_for_branch(
        &vcs,
        "p1",
        "proj",
        dir.path(),
        "warmstart/t1-land-me",
        "main",
        Some(1),
        None,
    )
    .unwrap()
    .expect("expected loose end");
    assert_eq!(loose.kind, LooseEndKind::Unlanded);
    assert_eq!(loose.count, 2);
    assert!(!is_loose_end_dismissed(&db, &loose.id).unwrap());

    dismiss_loose_end(&db, &loose.id, 1040).unwrap();
    assert!(is_loose_end_dismissed(&db, &loose.id).unwrap());
    assert!(filter_undismissed_loose_ends(&db, vec![loose.clone()])
        .unwrap()
        .is_empty());

    assert!(undismiss_loose_end(&db, &loose.id).unwrap());
    assert_eq!(
        filter_undismissed_loose_ends(&db, vec![loose]).unwrap().len(),
        1
    );
}

#[test]
fn landing_with_real_git_repo_enforces_origin_refusal_and_records_commits() {
    let dir = TempDir::new("landing_git");
    let (work, bare) = init_git_repo_with_origin(&dir);
    let db = open_temp_db(&dir);
    seed_project(&db, "p1", &work);

    // Create task branch with one commit ahead of main.
    git(&work, &["checkout", "-b", "warmstart/t1-feat"]).unwrap();
    fs::write(work.join("feature.txt"), "hello\n").unwrap();
    git(&work, &["add", "feature.txt"]).unwrap();
    git(&work, &["commit", "-m", "feat: add feature"]).unwrap();
    let base_sha = String::from_utf8(git(&work, &["rev-parse", "main"]).unwrap())
        .unwrap()
        .trim()
        .to_string();
    let head_sha = String::from_utf8(git(&work, &["rev-parse", "HEAD"]).unwrap())
        .unwrap()
        .trim()
        .to_string();

    let task = create_task(
        &db,
        TaskCreateInput {
            title: "feat".into(),
            project_id: Some("p1".into()),
            branch: Some("warmstart/t1-feat".into()),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1000,
    )
    .unwrap();

    let backend = GitBackend;
    let req_push = LandingRequest {
        task_id: &task.id,
        project_id: "p1",
        workspace_path: &work,
        branch: "warmstart/t1-feat",
        target: "main",
        strategy: LandingStrategy::CommitAndPush,
        trunk_busy_by: None,
        origin_approval: None,
        also_exclude_refs: &[],
    };

    // External/Unknown origin without approval MUST be refused.
    let refused = coordinate_landing(
        &db,
        &backend,
        &req_push,
        |_| RepoTrust::External,
        |_| panic!("must not push external repo without approval"),
        1010,
    )
    .unwrap();
    assert!(matches!(refused, LandingOutcome::RefusedOrigin { .. }));
    assert_eq!(db.get_task(&task.id).unwrap().unwrap().status, "awaiting_human");

    // Unknown trust also refused for PR.
    let req_pr = LandingRequest {
        strategy: LandingStrategy::PullRequest,
        ..req_push.clone()
    };
    let refused_pr = coordinate_landing(
        &db,
        &backend,
        &req_pr,
        |_| RepoTrust::Unknown,
        |_| panic!("must not open PR on unknown repo without approval"),
        1015,
    )
    .unwrap();
    assert!(matches!(refused_pr, LandingOutcome::RefusedOrigin { .. }));

    // Explicit approval matching origin URL and action permits landing and records range.
    let approval = OriginApproval {
        url: bare.to_str().unwrap(),
        action: OriginAction::Push,
    };
    let req_approved = LandingRequest {
        origin_approval: Some(&approval),
        ..req_push
    };
    let landed = coordinate_landing(
        &db,
        &backend,
        &req_approved,
        |_| RepoTrust::External,
        |baseline| {
            assert_eq!(baseline, "origin/main");
            Ok(ExecutedLand {
                base_sha: base_sha.clone(),
                head_sha: head_sha.clone(),
                commits: vec![TaskCommitInput {
                    sha: head_sha.clone(),
                    subject: Some("feat: add feature".into()),
                    authored_at: Some(1000),
                    target: Some("main".into()),
                    source: "landing".into(),
                    position: Some(0),
                }],
            })
        },
        1020,
    )
    .unwrap();
    assert_eq!(
        landed,
        LandingOutcome::Landed {
            strategy: LandingStrategy::CommitAndPush,
            base_sha: base_sha.clone(),
            head_sha: head_sha.clone(),
            commits_recorded: 1,
        }
    );

    let refreshed = db.get_task(&task.id).unwrap().unwrap();
    assert_eq!(refreshed.landed_base_sha.as_deref(), Some(base_sha.as_str()));
    assert_eq!(refreshed.landed_head_sha.as_deref(), Some(head_sha.as_str()));
    let commit_count: i64 = db
        .read(|conn| {
            let mut s = conn.prepare("select count(*) from task_commits where task_id = ?")?;
            let mut r = s.query((&task.id,))?;
            Ok(r.next()?.unwrap().get(0)?)
        })
        .unwrap();
    assert_eq!(commit_count, 1);
}

#[test]
fn approval_rules_deny_wins_with_workspace_token_and_glob() {
    let dir = TempDir::new("approvals");
    let db = open_temp_db(&dir);

    assert_eq!(
        evaluate(&db, Some("p1"), "write", Some("C:/ws/src/a.rs"), Some("C:/ws"))
            .unwrap()
            .effect,
        RuleEffect::Ask
    );

    let allow = add_rule(
        &db,
        Some("p1"),
        "write",
        "$WORKSPACE/src/**",
        RuleEffect::Allow,
        "human",
        1000,
    )
    .unwrap();
    assert_eq!(
        evaluate(&db, Some("p1"), "write", Some("C:/ws/src/a/b.rs"), Some("C:/ws"))
            .unwrap()
            .effect,
        RuleEffect::Allow
    );

    // Deny rule wins over allow rule.
    let deny = add_rule(
        &db,
        Some("p1"),
        "write",
        "$WORKSPACE/src/secrets/*",
        RuleEffect::Deny,
        "human",
        1001,
    )
    .unwrap();
    let eval = evaluate(
        &db,
        Some("p1"),
        "write",
        Some("C:/ws/src/secrets/key.pem"),
        Some("C:/ws"),
    )
    .unwrap();
    assert_eq!(eval.effect, RuleEffect::Deny);
    assert_eq!(eval.matched_rule_id.as_deref(), Some(deny.id.as_str()));

    assert_eq!(list_rules(&db, Some("p1")).unwrap().len(), 2);
    assert!(remove_rule(&db, &deny.id).unwrap());
    assert!(remove_rule(&db, &allow.id).unwrap());
    assert!(list_rules(&db, Some("p1")).unwrap().is_empty());
}

#[test]
fn awaiting_human_never_satisfies_deps_and_reopening_reblocks_ready_or_scheduled() {
    let dir = TempDir::new("await_human_reblock");
    let db = open_temp_db(&dir);

    assert!(!DependencyRequirement::Completed.satisfied_by(TaskStatus::AwaitingHuman));
    assert!(!DependencyRequirement::Settled.satisfied_by(TaskStatus::AwaitingHuman));

    let prereq = create_task(
        &db,
        TaskCreateInput {
            title: "Prerequisite".into(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1_000,
    )
    .unwrap();
    let dep_ready = create_task(
        &db,
        TaskCreateInput {
            title: "Ready dependent".into(),
            status: Some(TaskStatus::Blocked),
            ..Default::default()
        },
        1_001,
    )
    .unwrap();
    let dep_scheduled = create_task(
        &db,
        TaskCreateInput {
            title: "Scheduled dependent".into(),
            status: Some(TaskStatus::Blocked),
            not_before: Some(99_999),
            ..Default::default()
        },
        1_002,
    )
    .unwrap();
    let dep_running = create_task(
        &db,
        TaskCreateInput {
            title: "Running dependent".into(),
            status: Some(TaskStatus::Running),
            ..Default::default()
        },
        1_003,
    )
    .unwrap();
    let dep_awaiting = create_task(
        &db,
        TaskCreateInput {
            title: "AwaitingHuman dependent".into(),
            status: Some(TaskStatus::AwaitingHuman),
            ..Default::default()
        },
        1_004,
    )
    .unwrap();
    let dep_completed = create_task(
        &db,
        TaskCreateInput {
            title: "Completed dependent".into(),
            status: Some(TaskStatus::Completed),
            ..Default::default()
        },
        1_005,
    )
    .unwrap();

    for dep in [&dep_ready, &dep_scheduled, &dep_running, &dep_awaiting, &dep_completed] {
        add_dependency(&db, &dep.id, &prereq.id, DependencyRequirement::Completed).unwrap();
    }

    // Seed an open run for prereq and complete it for await_human.
    db.insert_worker(&NewWorker {
        id: "w-ah".into(),
        adapter_id: "claude-code".into(),
        label: "W".into(),
        isolation_root: dir.0.join("iso").to_string_lossy().into_owned(),
        created_at: 1_000,
    })
    .unwrap();
    db.insert_run(&NewRun {
        id: "run-ah".into(),
        task_id: Some(prereq.id.clone()),
        project_id: None,
        session_id: None,
        worker_id: "w-ah".into(),
        adapter_id: Some("claude-code".into()),
        model: None,
        started_at: 1_010,
    })
    .unwrap();

    let held = complete_run_for_await_human(
        &db,
        &prereq.id,
        Some("run-ah"),
        "Finished draft for review",
        "Finished and waiting for your review",
        1_020,
    )
    .unwrap();
    assert_eq!(held.status, "awaiting_human");
    assert_eq!(held.assignee.as_deref(), Some("human"));
    assert_eq!(
        held.hold_reason.as_deref(),
        Some("Finished and waiting for your review")
    );
    let run_row = db
        .read(|conn| {
            Ok(conn.query_row(
                "select ended_at, outcome, note from runs where id = 'run-ah'",
                (),
                |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?)),
            )?)
        })
        .unwrap();
    assert_eq!(run_row.0, Some(1_020));
    assert_eq!(run_row.1.as_deref(), Some("completed"));
    assert_eq!(run_row.2.as_deref(), Some("Finished draft for review"));
    let event_count: i64 = db
        .read(|conn| {
            Ok(conn.query_row(
                "select count(*) from task_messages where task_id = ? and event = 'task_complete'",
                (&prereq.id,),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(event_count, 1);

    // Dependents remain blocked while prereq is awaiting_human.
    assert_eq!(db.get_task(&dep_ready.id).unwrap().unwrap().status, "blocked");
    assert_eq!(db.get_task(&dep_scheduled.id).unwrap().unwrap().status, "blocked");

    // Completing prereq admits ready -> ready and scheduled -> scheduled.
    set_status(&db, &prereq.id, TaskStatus::Completed, StatusExtra::default(), 1_030).unwrap();
    assert_eq!(db.get_task(&dep_ready.id).unwrap().unwrap().status, "ready");
    assert_eq!(db.get_task(&dep_scheduled.id).unwrap().unwrap().status, "scheduled");

    // Moving prereq Completed -> AwaitingHuman immediately re-blocks ready and scheduled
    // without touching running, awaiting_human, or completed dependents.
    set_status(&db, &prereq.id, TaskStatus::AwaitingHuman, StatusExtra::default(), 1_040).unwrap();
    assert_eq!(db.get_task(&dep_ready.id).unwrap().unwrap().status, "blocked");
    assert_eq!(db.get_task(&dep_scheduled.id).unwrap().unwrap().status, "blocked");
    assert_eq!(db.get_task(&dep_running.id).unwrap().unwrap().status, "running");
    assert_eq!(db.get_task(&dep_awaiting.id).unwrap().unwrap().status, "awaiting_human");
    assert_eq!(db.get_task(&dep_completed.id).unwrap().unwrap().status, "completed");

    // Completing again re-admits, then Completed -> Ready also re-blocks.
    set_status(&db, &prereq.id, TaskStatus::Completed, StatusExtra::default(), 1_050).unwrap();
    assert_eq!(db.get_task(&dep_ready.id).unwrap().unwrap().status, "ready");
    assert_eq!(db.get_task(&dep_scheduled.id).unwrap().unwrap().status, "scheduled");

    set_status(&db, &prereq.id, TaskStatus::Ready, StatusExtra::default(), 1_060).unwrap();
    assert_eq!(db.get_task(&dep_ready.id).unwrap().unwrap().status, "blocked");
    assert_eq!(db.get_task(&dep_scheduled.id).unwrap().unwrap().status, "blocked");
    assert_eq!(db.get_task(&dep_running.id).unwrap().unwrap().status, "running");
    assert_eq!(db.get_task(&dep_awaiting.id).unwrap().unwrap().status, "awaiting_human");
    assert_eq!(db.get_task(&dep_completed.id).unwrap().unwrap().status, "completed");
}
