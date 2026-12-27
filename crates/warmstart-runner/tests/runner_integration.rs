use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value};
use warmstart_adapters::{StreamDecoder, StreamEvent};
use warmstart_runner::{
    AgentTokenStore, OutputFraming, PtySpawnSpec, RunnerEvent, SessionRegistry, StreamSpawnSpec,
};

struct TestJsonDecoder;

impl StreamDecoder for TestJsonDecoder {
    fn decode(&mut self, record: &Map<String, Value>) -> Vec<StreamEvent> {
        match record.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                let text = record
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                vec![StreamEvent::text(text)]
            }
            Some("tool") => {
                let summary = record
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("[Tool]")
                    .to_string();
                vec![StreamEvent::ToolUse {
                    name: "run".to_string(),
                    summary,
                    detail: None,
                }]
            }
            Some("result") => vec![StreamEvent::Result {
                text: Some("done".to_string()),
                cost_usd: None,
                is_error: false,
                terminal_reason: None,
            }],
            other => vec![StreamEvent::other(other.unwrap_or("unknown"))],
        }
    }
}

#[tokio::test]
async fn stream_session_scrubs_env_decodes_jsonl_populates_peephole_and_revokes_token() {
    let tokens = Arc::new(AgentTokenStore::with_daemon_token("daemon-token-never-leaked"));
    let registry = Arc::new(SessionRegistry::new(Arc::clone(&tokens), None));
    let mut rx = registry.subscribe();

    // Attempt to sneak denied keys in via env_overrides — runner must scrub them.
    let mut env_overrides = BTreeMap::new();
    env_overrides.insert("CLAUDE_CODE_HOST_SESSION_ID".to_string(), "leak".to_string());
    env_overrides.insert("ANTHROPIC_API_KEY".to_string(), "sk-leak".to_string());
    env_overrides.insert("WARMSTART_TEST_KEEP".to_string(), "ok-value".to_string());

    let mut script_guard: Option<PathBuf> = None;
    let (command, args) = if cfg!(windows) {
        let script = std::env::temp_dir().join(format!(
            "warmstart-runner-test-{}-{}.cmd",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let contents = [
            "@echo off",
            r#"echo {"type":"assistant","text":"hello from stream"}"#,
            r#"echo {"type":"tool","summary":"[run: check]"}"#,
            r#"echo {"type":"result"}"#,
            "echo env_claude=[%CLAUDE_CODE_HOST_SESSION_ID%] env_anth=[%ANTHROPIC_API_KEY%] env_keep=[%WARMSTART_TEST_KEEP%] 1>&2",
            "",
        ]
        .join("\r\n");
        std::fs::write(&script, contents).expect("write test cmd script");
        let path_str = script.to_string_lossy().into_owned();
        script_guard = Some(script);
        (
            PathBuf::from("cmd.exe"),
            vec!["/d".to_string(), "/c".to_string(), path_str],
        )
    } else {
        (
            PathBuf::from("sh"),
            vec![
                "-c".to_string(),
                "printf '{\"type\":\"assistant\",\"text\":\"hello from stream\"}\\n{\"type\":\"tool\",\"summary\":\"[run: check]\"}\\n{\"type\":\"result\"}\\n'; printf 'env_claude=[%s] env_anth=[%s] env_keep=[%s]\\n' \"$CLAUDE_CODE_HOST_SESSION_ID\" \"$ANTHROPIC_API_KEY\" \"$WARMSTART_TEST_KEEP\" >&2"
                    .to_string(),
            ],
        )
    };

    let sid = registry
        .spawn_stream(StreamSpawnSpec {
            session_id: Some("sess-stream-1".to_string()),
            worker_id: "worker-a".to_string(),
            adapter_id: "claude-code".to_string(),
            command,
            args,
            cwd: std::env::temp_dir(),
            env_overrides,
            task_id: Some("task-1".to_string()),
            run_id: Some("run-1".to_string()),
            output_framing: OutputFraming::Message,
            decoder: Box::new(TestJsonDecoder),
            agent_url: Some("http://127.0.0.1:12345/agent".to_string()),
        })
        .expect("spawn stream session");

    assert_eq!(tokens.active_count(), 1);
    assert_eq!(registry.sessions_for_worker("worker-a").len(), 1);

    let mut saw_stream_assistant = false;
    let mut saw_activity = false;
    let mut exit_deliberate = None;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await else {
            continue;
        };
        match ev {
            RunnerEvent::SessionStream { session_id, event } if session_id == sid => {
                if event["kind"] == "assistant_text"
                    && event["text"].as_str() == Some("hello from stream")
                {
                    saw_stream_assistant = true;
                }
            }
            RunnerEvent::TaskActivity { activity } if activity.task_id == "task-1" => {
                if activity.text == "hello from stream" {
                    saw_activity = true;
                }
            }
            RunnerEvent::SessionExit {
                session_id,
                deliberate_close,
                ..
            } if session_id == sid => {
                exit_deliberate = Some(deliberate_close);
                break;
            }
            _ => {}
        }
    }

    assert!(saw_stream_assistant, "expected decoded assistant_text event");
    assert!(saw_activity, "expected task.activity peephole event");
    assert_eq!(exit_deliberate, Some(false));

    // Token must be revoked on exit.
    assert_eq!(tokens.active_count(), 0);
    assert!(registry.get(&sid).is_none());

    // Peephole retained lines for task inspection after exit.
    let lines = registry.peephole.activity_for("task-1");
    assert!(lines.iter().any(|l| l.text == "hello from stream"));
    assert!(lines.iter().any(|l| l.text == "[run: check]"));

    // Diagnostics captured stderr proving denied env keys were stripped.
    let diag = registry.diagnostics(&sid).expect("stderr diagnostics");
    if let Some(p) = script_guard {
        let _ = std::fs::remove_file(p);
    }
    assert!(diag.contains("env_claude=[]"), "CLAUDE* leaked: {diag}");
    assert!(diag.contains("env_anth=[]"), "ANTHROPIC_* leaked: {diag}");
    assert!(diag.contains("env_keep=[ok-value]"), "safe env dropped: {diag}");
}

#[tokio::test]
async fn deliberate_close_and_multiple_sessions_per_worker() {
    let registry = Arc::new(SessionRegistry::default());
    let mut rx = registry.subscribe();

    let (cmd, args) = if cfg!(windows) {
        (PathBuf::from("cmd.exe"), vec!["/d".to_string(), "/c".to_string(), "set /p _=".to_string()])
    } else {
        (PathBuf::from("sh"), vec!["-c".to_string(), "cat".to_string()])
    };

    let s1 = registry
        .spawn_stream(StreamSpawnSpec {
            session_id: None,
            worker_id: "worker-shared".to_string(),
            adapter_id: "claude-code".to_string(),
            command: cmd.clone(),
            args: args.clone(),
            cwd: std::env::temp_dir(),
            env_overrides: BTreeMap::new(),
            task_id: None,
            run_id: None,
            output_framing: OutputFraming::Message,
            decoder: Box::new(TestJsonDecoder),
            agent_url: Some("http://127.0.0.1:9999/agent".to_string()),
        })
        .expect("spawn s1");

    let s2 = registry
        .spawn_stream(StreamSpawnSpec {
            session_id: None,
            worker_id: "worker-shared".to_string(),
            adapter_id: "claude-code".to_string(),
            command: cmd,
            args,
            cwd: std::env::temp_dir(),
            env_overrides: BTreeMap::new(),
            task_id: None,
            run_id: None,
            output_framing: OutputFraming::Message,
            decoder: Box::new(TestJsonDecoder),
            agent_url: Some("http://127.0.0.1:9999/agent".to_string()),
        })
        .expect("spawn s2");

    // One worker holds two distinct sessions with distinct tokens.
    assert_eq!(registry.sessions_for_worker("worker-shared").len(), 2);
    assert_ne!(s1, s2);
    assert_eq!(registry.agent_tokens.active_count(), 2);

    // Close s1 deliberately; s2 stays live.
    assert!(registry.close_and_wait(&s1, Duration::from_secs(5)).await);
    assert_eq!(registry.sessions_for_worker("worker-shared").len(), 1);
    assert_eq!(registry.agent_tokens.active_count(), 1);

    let mut saw_deliberate = false;
    while let Ok(ev) = rx.try_recv() {
        if let RunnerEvent::SessionExit {
            session_id,
            deliberate_close,
            ..
        } = ev
        {
            if session_id == s1 {
                saw_deliberate = deliberate_close;
            }
        }
    }
    assert!(saw_deliberate, "expected deliberate_close=true for s1");

    assert!(registry.close_and_wait(&s2, Duration::from_secs(5)).await);
    assert_eq!(registry.sessions_for_worker("worker-shared").len(), 0);
    assert_eq!(registry.agent_tokens.active_count(), 0);
}

#[tokio::test]
async fn pty_session_emits_data_and_exit() {
    let registry = Arc::new(SessionRegistry::default());
    let mut rx = registry.subscribe();

    let (command, args) = if cfg!(windows) {
        (
            "cmd.exe".to_string(),
            vec!["/d".to_string(), "/c".to_string(), "echo warmstart-pty-ok".to_string()],
        )
    } else {
        (
            "sh".to_string(),
            vec!["-c".to_string(), "echo warmstart-pty-ok".to_string()],
        )
    };

    let sid = registry
        .spawn_pty(PtySpawnSpec {
            session_id: Some("sess-pty-1".to_string()),
            worker_id: "worker-pty".to_string(),
            adapter_id: "antigravity-cli".to_string(),
            command,
            args,
            cwd: std::env::temp_dir(),
            cols: 100,
            rows: 30,
            env_overrides: BTreeMap::new(),
            task_id: None,
            run_id: None,
            agent_url: None,
        })
        .expect("spawn pty session");

    let mut output = String::new();
    let mut exited = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await else {
            continue;
        };
        match ev {
            RunnerEvent::SessionData { session_id, data } if session_id == sid => {
                output.push_str(&data);
            }
            RunnerEvent::SessionExit { session_id, .. } if session_id == sid => {
                exited = true;
                break;
            }
            _ => {}
        }
    }

    assert!(exited, "PTY session should exit cleanly");
    assert!(
        output.contains("warmstart-pty-ok"),
        "expected PTY output marker, got: {output:?}"
    );
}

#[tokio::test]
async fn close_and_wait_kills_grandchild_inheriting_stdout() {
    let tokens = Arc::new(AgentTokenStore::new());
    let registry = Arc::new(SessionRegistry::new(tokens, None));
    let (command, args) = if cfg!(windows) {
        (
            std::path::PathBuf::from("cmd.exe"),
            vec![
                "/d".to_string(),
                "/c".to_string(),
                "echo READY & ping -n 60 127.0.0.1".to_string(),
            ],
        )
    } else {
        (
            std::path::PathBuf::from("sh"),
            vec![
                "-c".to_string(),
                "sh -c 'echo READY; sleep 60' & wait".to_string(),
            ],
        )
    };

    let mut rx = registry.subscribe();
    let sid = registry
        .spawn_stream(StreamSpawnSpec {
            session_id: Some("sess-tree-kill".to_string()),
            worker_id: "worker-tree".to_string(),
            adapter_id: "claude-code".to_string(),
            command,
            args,
            cwd: std::env::temp_dir(),
            env_overrides: BTreeMap::new(),
            task_id: None,
            run_id: None,
            output_framing: OutputFraming::Message,
            decoder: Box::new(TestJsonDecoder),
            agent_url: None,
        })
        .expect("spawn nested stream session");

    let root_pid = registry.get(&sid).and_then(|r| r.pid).expect("root pid");

    // Wait until the grandchild prints READY so we know it is running with inherited stdout.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut ready = false;
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(RunnerEvent::SessionData { session_id, data })) =
            tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
        {
            if session_id == sid && data.contains("READY") {
                ready = true;
                break;
            }
        }
    }
    assert!(ready, "grandchild should emit READY with inherited stdout");

    // Poll briefly for the spawned child/grandchild process to appear in the process snapshot.
    let spawn_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let descendant_pids: Vec<u32> = loop {
        let before = warmstart_os::stall::sample_process_tree(root_pid).expect("sample before close");
        let found: Vec<u32> = before
            .processes
            .iter()
            .filter(|p| p.pid != root_pid && !p.name.eq_ignore_ascii_case("conhost.exe"))
            .map(|p| p.pid)
            .collect();
        if !found.is_empty() {
            break found;
        }
        assert!(
            tokio::time::Instant::now() < spawn_deadline,
            "expected non-conhost descendant under {root_pid}, got {:?}",
            before.processes
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    let closed = registry.close_and_wait(&sid, Duration::from_secs(5)).await;
    assert!(closed, "close_and_wait must not hang on grandchild stdout pipe");
    assert!(registry.get(&sid).is_none(), "session should be removed after exit");

    // Wait briefly for OS process table teardown and verify every descendant exited.
    let gone_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let still_alive: Vec<u32> = descendant_pids
            .iter()
            .copied()
            .filter(|&pid| {
                warmstart_os::stall::sample_process_tree(pid)
                    .is_some_and(|s| !s.processes.is_empty())
            })
            .collect();
        if still_alive.is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < gone_deadline,
            "descendant pid(s) survived close_and_wait: {still_alive:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
