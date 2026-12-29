//! Phase 4 — `warmstart-workflow` edge-case suite covering lifecycle dependent admission,
//! approval rule precedence, questions, landing strategy resolution, and cross-adapter reviews.

use std::sync::atomic::{AtomicUsize, Ordering};
use warmstart_db::{Db, NewWorker};
use warmstart_protocol::TaskStatus;
use warmstart_workflow::approvals::{add_rule, evaluate, RuleEffect};
use warmstart_workflow::landing::LandingStrategy;
use warmstart_workflow::lifecycle::{
    add_dependency, admit, create_task, set_status, DependencyRequirement, StatusExtra,
    TaskCreateInput,
};
use warmstart_workflow::questions::{
    answer_question, create_question_with_timing, get_question, NewQuestionInput,
};
use warmstart_workflow::review::{
    complete_review, composite, create_pending_review, DimensionScore, PendingReviewInput,
    ReviewScores, RUBRIC_DIMENSIONS, RUBRIC_VERSION,
};

fn mem_db() -> Db {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "warmstart-wf-edge-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp db dir");
    Db::open(dir.join("warmstart.db")).expect("open temp db")
}

#[test]
fn lifecycle_distinguishes_completed_vs_settled_dependencies() {
    let db = mem_db();
    let now = 1_000_000;
    let dep = create_task(
        &db,
        TaskCreateInput {
            title: "Upstream".into(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let wait_completed = create_task(
        &db,
        TaskCreateInput {
            title: "Needs completed".into(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let wait_settled = create_task(
        &db,
        TaskCreateInput {
            title: "Needs settled".into(),
            ..Default::default()
        },
        now,
    )
    .unwrap();

    add_dependency(&db, &wait_completed.id, &dep.id, DependencyRequirement::Completed).unwrap();
    add_dependency(&db, &wait_settled.id, &dep.id, DependencyRequirement::Settled).unwrap();
    admit(&db, &wait_completed.id, now).unwrap();
    admit(&db, &wait_settled.id, now).unwrap();

    assert_eq!(db.get_task(&wait_completed.id).unwrap().unwrap().status, "blocked");
    assert_eq!(db.get_task(&wait_settled.id).unwrap().unwrap().status, "blocked");

    // Failing upstream satisfies `Settled` but NOT `Completed`.
    set_status(&db, &dep.id, TaskStatus::Failed, StatusExtra::default(), now + 10).unwrap();
    admit(&db, &wait_completed.id, now + 11).unwrap();
    admit(&db, &wait_settled.id, now + 11).unwrap();

    assert_eq!(db.get_task(&wait_completed.id).unwrap().unwrap().status, "blocked");
    assert_eq!(db.get_task(&wait_settled.id).unwrap().unwrap().status, "ready");
}

#[test]
fn approval_rules_respect_allow_and_deny_precedence() {
    let db = mem_db();
    add_rule(&db, None, "bash", "git *", RuleEffect::Allow, "human", 1000).unwrap();
    add_rule(&db, None, "bash", "git push*", RuleEffect::Deny, "human", 1001).unwrap();

    assert_eq!(
        evaluate(&db, None, "bash", Some("git status"), None)
            .unwrap()
            .effect,
        RuleEffect::Allow
    );
    assert_eq!(
        evaluate(&db, None, "bash", Some("git push origin main"), None)
            .unwrap()
            .effect,
        RuleEffect::Deny
    );
}

#[test]
fn question_round_trip_parks_and_answers_cleanly() {
    let db = mem_db();
    let t = create_task(
        &db,
        TaskCreateInput {
            title: "Ask question".into(),
            ..Default::default()
        },
        1000,
    )
    .unwrap();
    let q = create_question_with_timing(
        &db,
        NewQuestionInput {
            id: None,
            session_id: "sess-1".into(),
            run_id: None,
            task_id: Some(t.id.clone()),
            project_id: None,
            origin: "agent".into(),
            kind: "text".into(),
            question: "Which option?".into(),
            header: None,
            options_json: None,
            wait_ms: None,
            action_json: None,
        },
        None,
        Some(1000),
        1000,
    )
    .unwrap();
    let changed = answer_question(&db, &q.id, r#"{"text":"A"}"#, "human", 1500).unwrap();
    assert!(changed);
    let answered = get_question(&db, &q.id).unwrap().expect("answered question");
    assert_eq!(answered.answered_at, Some(1500));
    assert_eq!(answered.answered_by.as_deref(), Some("human"));
}

#[test]
fn landing_strategy_trunk_lease_and_origin_action_invariants() {
    assert!(!LandingStrategy::LeaveBranch.requires_trunk_lease());
    assert!(LandingStrategy::MergeLocal.requires_trunk_lease());
    assert!(!LandingStrategy::MergeBranch.requires_trunk_lease());
    assert!(LandingStrategy::CommitAndPush.requires_trunk_lease());
    assert!(!LandingStrategy::PullRequest.requires_trunk_lease());
    assert!(!LandingStrategy::CommitAndVerify.requires_trunk_lease());

    assert!(LandingStrategy::LeaveBranch.origin_action().is_none());
    assert!(LandingStrategy::MergeLocal.origin_action().is_none());
    assert!(LandingStrategy::MergeBranch.origin_action().is_none());
    assert!(LandingStrategy::CommitAndPush.origin_action().is_some());
    assert!(LandingStrategy::PullRequest.origin_action().is_some());
}

#[test]
fn review_refuses_same_adapter_even_across_distinct_workers() {
    let db = mem_db();
    let now = 1_000_000;
    db.insert_worker(&NewWorker {
        id: "w-claude-1".into(),
        adapter_id: "claude-code".into(),
        label: "C1".into(),
        isolation_root: "/tmp/c1".into(),
        created_at: now,
    })
    .unwrap();
    db.insert_worker(&NewWorker {
        id: "w-claude-2".into(),
        adapter_id: "claude-code".into(),
        label: "C2".into(),
        isolation_root: "/tmp/c2".into(),
        created_at: now,
    })
    .unwrap();
    db.insert_worker(&NewWorker {
        id: "w-codex-1".into(),
        adapter_id: "openai-compatible".into(),
        label: "X1".into(),
        isolation_root: "/tmp/x1".into(),
        created_at: now,
    })
    .unwrap();
    let task = create_task(
        &db,
        TaskCreateInput {
            title: "Cross-adapter review".into(),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    db.write(|tx| {
        tx.execute(
            "insert into runs (id, task_id, worker_id, adapter_id, model, started_at, ended_at, outcome, kind)
             values ('r-author', ?, 'w-claude-1', 'claude-code', 'claude-sonnet-5', ?, ?, 'completed', 'work')",
            (&task.id, now, now + 100),
        )?;
        tx.execute(
            "insert into runs (id, task_id, worker_id, adapter_id, model, started_at, kind)
             values ('r-self', ?, 'w-claude-2', 'claude-code', 'claude-opus-5-5', ?, 'quality_review')",
            (&task.id, now + 200),
        )?;
        tx.execute(
            "insert into runs (id, task_id, worker_id, adapter_id, model, started_at, kind)
             values ('r-peer', ?, 'w-codex-1', 'openai-compatible', 'gpt-5.6-terra', ?, 'quality_review')",
            (&task.id, now + 300),
        )?;
        Ok(())
    })
    .unwrap();

    // Different worker ID, SAME adapter => MUST be refused!
    let self_err = create_pending_review(
        &db,
        PendingReviewInput {
            id: None,
            task_id: task.id.clone(),
            run_id: "r-self".into(),
            reviewer_worker_id: "w-claude-2".into(),
            reviewer_adapter: "claude-code".into(),
            reviewer_model: Some("claude-opus-5-5".into()),
            base_sha: None,
            head_sha: None,
            blinded: true,
        },
        now + 200,
    );
    assert!(self_err.is_err(), "same-adapter review must fail");

    let peer = create_pending_review(
        &db,
        PendingReviewInput {
            id: None,
            task_id: task.id.clone(),
            run_id: "r-peer".into(),
            reviewer_worker_id: "w-codex-1".into(),
            reviewer_adapter: "openai-compatible".into(),
            reviewer_model: Some("gpt-5.6-terra".into()),
            base_sha: None,
            head_sha: None,
            blinded: true,
        },
        now + 300,
    )
    .expect("peer review created");

    let mut scores = ReviewScores::new();
    for dim in RUBRIC_DIMENSIONS {
        scores.insert(
            dim,
            DimensionScore {
                score: Some(8.0),
                rationale: "solid".into(),
            },
        );
    }
    assert_eq!(composite(&scores, RUBRIC_VERSION), Some(8.0));
    let done = complete_review(&db, &peer.id, &scores, "good", &[], false, now + 400).unwrap();
    assert_eq!(done.composite, Some(8.0));
    assert_eq!(done.status, "complete");
}
