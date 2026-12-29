//! Phase 2 Suite B — Full Debate Lifecycle & Human Interaction Matrix.
//!
//! Exercises the real `task.debate`, `task.debateState`, `prompt_dispatch`, `agent.debateRound`,
//! `question.answer`, `task.message`, citation/flip reporting, and `task.estimatePreview` paths.

mod common;

use common::{now_ms, rpc_ok, seed_project, seed_worker, start_test_daemon, TempDir, TestGitRepo};
use serde_json::json;
use uuid::Uuid;
use warmstart_daemon::runtime::debate::{citation_report, flip_report};
use warmstart_daemon::runtime::prompt_dispatch::{build_task_prompt_for_caps, PromptToolCaps};
use warmstart_protocol::TaskStatus;
use warmstart_workflow::lifecycle::{append_task_message, create_task, set_status, StatusExtra, TaskCreateInput};

fn seed_running_run(
    daemon: &warmstart_daemon::RunningDaemon,
    project_id: &str,
    task_id: &str,
    worker_id: &str,
    adapter_id: &str,
    session_id: &str,
    cwd: &std::path::Path,
) {
    let now = now_ms();
    let run_id = format!("r-{}", Uuid::new_v4().simple());
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into sessions (id, worker_id, adapter_id, transport, project_id, cwd, state, started_at, purpose)
                 values (?, ?, ?, 'stream', ?, ?, 'live', ?, 'work')",
                (session_id, worker_id, adapter_id, project_id, cwd.to_string_lossy().as_ref(), now),
            )?;
            tx.execute(
                "insert into runs (id, task_id, project_id, session_id, worker_id, adapter_id, started_at, kind)
                 values (?, ?, ?, ?, ?, ?, ?, 'work')",
                (&run_id, task_id, project_id, session_id, worker_id, adapter_id, now),
            )?;
            Ok(())
        })
        .expect("seed running run");
    let _ = set_status(
        &daemon.db,
        task_id,
        TaskStatus::Running,
        StatusExtra {
            assignee: Some(Some(worker_id.to_string())),
            ..Default::default()
        },
        now,
    );
}

#[tokio::test]
async fn debate_e2e_roster_validation_and_homogeneous_allowed() {
    let tmp = TempDir::new("deb-val");
    let repo = TestGitRepo::init(tmp.path(), "repo");
    let daemon = start_test_daemon(&tmp, "deb-val").await;
    let proj = seed_project(&daemon, "deb-proj", &repo.work);
    let w1 = seed_worker(&daemon, &tmp, "Claude1", "claude-code", "claude-sonnet-5", false);

    // 1 seat rejected.
    let one = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "title": "Too few",
            "projectId": proj.id,
            "rounds": 2,
            "exchange": "full",
            "seats": [{ "workerId": w1.id }]
        })),
    )
    .await;
    assert_eq!(one["ok"], false, "1 seat must be rejected: {one}");

    // 6 seats rejected.
    let six = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "title": "Too many",
            "projectId": proj.id,
            "rounds": 2,
            "exchange": "full",
            "seats": [
                { "workerId": w1.id }, { "workerId": w1.id }, { "workerId": w1.id },
                { "workerId": w1.id }, { "workerId": w1.id }, { "workerId": w1.id }
            ]
        })),
    )
    .await;
    assert_eq!(six["ok"], false, "6 seats must be rejected: {six}");

    // Invalid rounds / exchange rejected.
    let bad_rounds = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "title": "Bad rounds",
            "projectId": proj.id,
            "rounds": 6,
            "exchange": "full",
            "seats": [{ "workerId": w1.id }, { "workerId": w1.id }]
        })),
    )
    .await;
    assert_eq!(bad_rounds["ok"], false);

    let bad_ex = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "title": "Bad exchange",
            "projectId": proj.id,
            "rounds": 2,
            "exchange": "telepathy",
            "seats": [{ "workerId": w1.id }, { "workerId": w1.id }]
        })),
    )
    .await;
    assert_eq!(bad_ex["ok"], false);

    // Homogeneous 2-seat debate on the same account IS allowed, with sessionSharing='off' & nonGradable=true.
    let ok = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "title": "Homogeneous allowed",
            "projectId": proj.id,
            "rounds": 2,
            "exchange": "digest",
            "seats": [{ "workerId": w1.id }, { "workerId": w1.id }]
        })),
    )
    .await;
    assert_eq!(ok["ok"], true, "homogeneous debate should succeed: {ok}");
    let seqs = ok["seatSeqs"].as_array().unwrap();
    assert_eq!(seqs.len(), 2);

    let tasks = rpc_ok(&daemon, "task.list", None).await;
    for seq in seqs {
        let s = tasks.as_array().unwrap().iter().find(|t| t["seq"] == *seq).unwrap();
        assert_eq!(s["sessionSharing"], "off");
        assert_eq!(s["nonGradable"], true);
        assert_eq!(s["finishPolicy"], "report-only");
    }

    daemon.shutdown().await;
}

#[tokio::test]
async fn debate_e2e_prompt_attachments_lens_and_seat_contract() {
    let tmp = TempDir::new("deb-prompt");
    let repo = TestGitRepo::init(tmp.path(), "repo");
    let daemon = start_test_daemon(&tmp, "deb-prompt").await;
    let proj = seed_project(&daemon, "prompt-proj", &repo.work);
    let w1 = seed_worker(&daemon, &tmp, "ClaudeA", "claude-code", "claude-sonnet-5", false);
    let w2 = seed_worker(&daemon, &tmp, "CodexB", "openai-compatible", "gpt-5.6-terra", false);

    // Attach a file to be bound to the parent debate and inherited by both seats.
    let att_file = tmp.path().join("spec.txt");
    std::fs::write(&att_file, "debate attachment body").unwrap();
    let att_id = format!("att-{}", Uuid::new_v4().simple());
    daemon
        .db
        .write(|tx| {
            tx.execute(
                "insert into attachments (id, kind, media_type, file, bytes, created_at)
                 values (?, 'file', 'text/plain', ?, 22, ?)",
                (&att_id, att_file.to_string_lossy().as_ref(), now_ms()),
            )?;
            Ok(())
        })
        .unwrap();

    let created = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "title": "Short UI title",
            "prompt": "Detailed operator prompt comparing WAL vs rollback journal in src/index.ts",
            "attachmentIds": [att_id],
            "projectId": proj.id,
            "rounds": 2,
            "exchange": "full",
            "seats": [
                { "workerId": w1.id, "lens": "durability and crash recovery" },
                { "workerId": w2.id, "lens": "write latency and NTFS behavior" }
            ]
        })),
    )
    .await;
    assert_eq!(created["ok"], true, "got: {created}");
    let seqs = created["seatSeqs"].as_array().unwrap();
    let tasks = rpc_ok(&daemon, "task.list", None).await;
    let seat1_id = tasks.as_array().unwrap().iter().find(|t| t["seq"] == seqs[0]).unwrap()["id"].as_str().unwrap().to_string();
    let seat2_id = tasks.as_array().unwrap().iter().find(|t| t["seq"] == seqs[1]).unwrap()["id"].as_str().unwrap().to_string();

    let seat1 = daemon.db.get_task(&seat1_id).unwrap().unwrap();
    let seat2 = daemon.db.get_task(&seat2_id).unwrap().unwrap();
    let p1 = build_task_prompt_for_caps(&daemon.rpc_state, &seat1, Some(&proj), &repo.work, false, false, PromptToolCaps::mcp_only());
    let p2 = build_task_prompt_for_caps(&daemon.rpc_state, &seat2, Some(&proj), &repo.work, false, false, PromptToolCaps { mcp: false, agent_cli: true });

    for (prompt, expected_lens) in [
        (&p1, "durability and crash recovery"),
        (&p2, "write latency and NTFS behavior"),
    ] {
        assert!(prompt.contains("Detailed operator prompt comparing WAL vs rollback journal"), "missing parent prompt: {prompt}");
        assert!(prompt.contains("spec.txt"), "missing inherited parent attachment: {prompt}");
        assert!(prompt.contains(expected_lens), "missing lens '{expected_lens}': {prompt}");
        assert!(prompt.contains("NOT a position to hold"), "lens must be framed as evidence base: {prompt}");
        assert!(prompt.contains("Confidence:"), "missing confidence instruction: {prompt}");
        assert!(prompt.contains("report-only"), "missing report-only framing: {prompt}");
    }

    daemon.shutdown().await;
}

#[tokio::test]
async fn debate_e2e_verdicts_typed_reply_parked_message_discuss_and_citations() {
    let tmp = TempDir::new("deb-int");
    let repo = TestGitRepo::init(tmp.path(), "repo");
    let daemon = start_test_daemon(&tmp, "deb-int").await;
    let proj = seed_project(&daemon, "int-proj", &repo.work);
    let w1 = seed_worker(&daemon, &tmp, "ClaudeA", "claude-code", "claude-sonnet-5", false);
    let w2 = seed_worker(&daemon, &tmp, "CodexB", "openai-compatible", "gpt-5.6-terra", false);
    let now = now_ms();

    let created = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "title": "Debate verdict & citation matrix",
            "prompt": "Check citations and verdicts",
            "projectId": proj.id,
            "rounds": 2,
            "exchange": "full",
            "seats": [{ "workerId": w1.id }, { "workerId": w2.id }]
        })),
    )
    .await;
    let parent_id = created["task"]["id"].as_str().unwrap().to_string();
    let seqs = created["seatSeqs"].as_array().unwrap();
    let tasks = rpc_ok(&daemon, "task.list", None).await;
    let seat1_id = tasks.as_array().unwrap().iter().find(|t| t["seq"] == seqs[0]).unwrap()["id"].as_str().unwrap().to_string();
    let seat2_id = tasks.as_array().unwrap().iter().find(|t| t["seq"] == seqs[1]).unwrap()["id"].as_str().unwrap().to_string();

    // Seat 1 cites an existing file, a missing file, an https URL, and a traversal path.
    let s1_r1 = "Checked src/index.ts, ghost/missing.ts, https://example.com/ignored.html, and ../../etc/shadow.conf.\nConfidence: High";
    append_task_message(&daemon.db, &seat1_id, "agent", s1_r1, None, None, None, now + 1).unwrap();
    append_task_message(&daemon.db, &seat2_id, "agent", "Checked README.md.\nConfidence: Medium", None, None, None, now + 2).unwrap();
    let _ = set_status(&daemon.db, &seat1_id, TaskStatus::Completed, StatusExtra::default(), now + 3);
    let _ = set_status(&daemon.db, &seat2_id, TaskStatus::Completed, StatusExtra::default(), now + 4);

    let cites = citation_report(s1_r1, Some(&repo.work));
    assert!(cites.iter().any(|c| c.path == "src/index.ts" && c.exists), "{cites:?}");
    assert!(cites.iter().any(|c| c.path == "ghost/missing.ts" && !c.exists), "{cites:?}");
    assert!(cites.iter().any(|c| c.path.contains("shadow.conf") && !c.exists), "{cites:?}");
    assert!(!cites.iter().any(|c| c.path.contains("example.com")), "URL must be excluded: {cites:?}");

    let board = rpc_ok(&daemon, "task.debateState", Some(json!({ "id": parent_id }))).await;
    let seat1_cites = board["seats"][0]["rounds"][0]["citations"].as_array().unwrap();
    assert!(seat1_cites.iter().any(|c| c["path"] == "src/index.ts" && c["exists"] == true));
    assert!(seat1_cites.iter().any(|c| c["path"] == "ghost/missing.ts" && c["exists"] == false));

    // Flip report: words-alone vs new citation.
    let no_new = flip_report(&[s1_r1.to_string(), "Revised citing src/index.ts only.".to_string()], Some(&repo.work)).unwrap();
    assert!(no_new.new_paths.is_empty());
    assert_eq!(no_new.repeated, 1);
    let with_new = flip_report(&[s1_r1.to_string(), "Revised after reading docs/notes.md.".to_string()], Some(&repo.work)).unwrap();
    assert_eq!(with_new.new_paths.len(), 1);
    assert_eq!(with_new.new_paths[0].path, "docs/notes.md");

    // Seed organizer run and test convergence validation (short dissent & empty confidence/unresolved refused).
    seed_running_run(&daemon, &proj.id, &parent_id, &w1.id, "claude-code", "sess-org-1", &repo.work);
    let short_dissent = rpc_ok(
        &daemon,
        "agent.debateRound",
        Some(json!({
            "sessionId": "sess-org-1",
            "converged": true,
            "agreement": "Use WAL.",
            "dissent": "None.",
            "confidence": "High",
            "unresolved": "Nothing."
        })),
    )
    .await;
    assert_eq!(short_dissent["ok"], false, "short dissent must be refused: {short_dissent}");

    let no_conf = rpc_ok(
        &daemon,
        "agent.debateRound",
        Some(json!({
            "sessionId": "sess-org-1",
            "converged": true,
            "agreement": "Use WAL.",
            "dissent": "Seat 2 raised write amplification concerns during small random updates.",
            "confidence": "",
            "unresolved": "Measure fsync."
        })),
    )
    .await;
    assert_eq!(no_conf["ok"], false, "empty confidence must be refused: {no_conf}");

    // Valid convergence parks the parent on a 5-way verdict card.
    let conv = rpc_ok(
        &daemon,
        "agent.debateRound",
        Some(json!({
            "sessionId": "sess-org-1",
            "converged": true,
            "agreement": "Use WAL with chunked storage.",
            "dissent": "Seat 2 raised write amplification concerns during small random updates.",
            "confidence": "High — verified against src/index.ts.",
            "unresolved": "Measure NTFS fsync latency under concurrent load."
        })),
    )
    .await;
    assert_eq!(conv["ok"], true, "got: {conv}");

    // Sending a thread reply via task.message while the debate verdict card is parked resolves
    // the verdict (here: explicit typed verdict prefix) and closes the open question!
    let msg_res = rpc_ok(
        &daemon,
        "task.message",
        Some(json!({
            "id": parent_id,
            "text": "Ask follow-up questions about NTFS flushing first"
        })),
    )
    .await;
    assert_eq!(msg_res["ok"], true, "got: {msg_res}");
    assert_eq!(msg_res["task"]["kind"], "conversation");
    assert_eq!(msg_res["task"]["debate"]["verdict"], "discuss");

    let open_qs = rpc_ok(&daemon, "question.list", Some(json!({ "taskId": parent_id }))).await;
    assert!(
        open_qs.as_array().unwrap().is_empty(),
        "parked debate question must be closed when answered via task.message: {open_qs}"
    );

    // Even after kind transitioned to 'conversation', the prompt still includes ## Debate Verdict!
    let fresh_parent = daemon.db.get_task(&parent_id).unwrap().unwrap();
    let verdict_prompt = build_task_prompt_for_caps(&daemon.rpc_state, &fresh_parent, Some(&proj), &repo.work, false, false, PromptToolCaps::mcp_only());
    assert!(verdict_prompt.contains("## Debate Verdict"), "missing verdict section after discuss transition: {verdict_prompt}");

    // Post-split child tasks must NEVER appear as seats in task.debateState.
    let split_child = create_task(
        &daemon.db,
        TaskCreateInput {
            title: "Follow-up split piece".to_string(),
            project_id: Some(proj.id.clone()),
            parent_task_id: Some(parent_id.clone()),
            kind: "work".to_string(),
            ..Default::default()
        },
        now + 50,
    )
    .unwrap();
    let board_after = rpc_ok(&daemon, "task.debateState", Some(json!({ "id": parent_id }))).await;
    let returned_ids: Vec<&str> = board_after["seats"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["taskId"].as_str().unwrap())
        .collect();
    assert_eq!(returned_ids.len(), 2);
    assert!(!returned_ids.contains(&split_child.id.as_str()));

    // Cost preview for debate kind returns positive token estimate.
    let est = rpc_ok(
        &daemon,
        "task.estimatePreview",
        Some(json!({ "title": "Debate preview", "kind": "debate" })),
    )
    .await;
    assert!(est["totalTokens"].as_i64().is_some_and(|t| t > 0), "got: {est}");

    daemon.shutdown().await;
}

#[tokio::test]
async fn debate_e2e_typed_question_answer_records_execute_verdict() {
    let tmp = TempDir::new("deb-typed");
    let repo = TestGitRepo::init(tmp.path(), "repo");
    let daemon = start_test_daemon(&tmp, "deb-typed").await;
    let proj = seed_project(&daemon, "typed-proj", &repo.work);
    let w1 = seed_worker(&daemon, &tmp, "ClaudeA", "claude-code", "claude-sonnet-5", false);
    let w2 = seed_worker(&daemon, &tmp, "CodexB", "openai-compatible", "gpt-5.6-terra", false);

    let created = rpc_ok(
        &daemon,
        "task.debate",
        Some(json!({
            "title": "Typed answer test",
            "projectId": proj.id,
            "rounds": 1,
            "exchange": "digest",
            "seats": [{ "workerId": w1.id }, { "workerId": w2.id }]
        })),
    )
    .await;
    let parent_id = created["task"]["id"].as_str().unwrap().to_string();
    let seqs = created["seatSeqs"].as_array().unwrap();
    let all_tasks = rpc_ok(&daemon, "task.list", None).await;
    for seq in seqs {
        let sid = all_tasks.as_array().unwrap().iter().find(|t| t["seq"] == *seq).unwrap()["id"].as_str().unwrap();
        let _ = set_status(&daemon.db, sid, TaskStatus::Completed, StatusExtra::default(), now_ms());
    }
    seed_running_run(&daemon, &proj.id, &parent_id, &w1.id, "claude-code", "sess-org-typed", &repo.work);

    let conv = rpc_ok(
        &daemon,
        "agent.debateRound",
        Some(json!({
            "sessionId": "sess-org-typed",
            "converged": true,
            "agreement": "Implement option A cleanly.",
            "dissent": "Seat 2 preferred option B citing lower upfront migration effort.",
            "confidence": "High.",
            "unresolved": "Check production telemetry after rollout."
        })),
    )
    .await;
    let qid = conv["questionId"].as_str().unwrap().to_string();

    // Free-text typed answer without clicking a button (t940 regression).
    let _ = rpc_ok(
        &daemon,
        "question.answer",
        Some(json!({
            "id": qid,
            "answer": { "optionIds": [], "text": "Execute as agreed — prioritize regression tests." }
        })),
    )
    .await;

    let task = rpc_ok(&daemon, "task.get", Some(json!({ "id": parent_id }))).await;
    assert_eq!(task["task"]["debate"]["verdict"], "execute");
    assert_eq!(task["task"]["status"], "ready");

    daemon.shutdown().await;
}
