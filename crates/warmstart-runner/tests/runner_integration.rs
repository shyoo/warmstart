use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value};
use warmstart_adapters::{StreamDecoder, StreamEvent};
use warmstart_runner::{
    AgentTokenStore, OutputFraming, PtySpawnSpec, RunnerEvent, SessionRegistry, StreamLineKind,
    StreamSpawnSpec, STREAM_LOG_LINES,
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
async fn close_and_wait_finishes_with_inherited_stdout() {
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
    let descendant_pids = if cfg!(any(windows, target_os = "linux")) {
        let root_pid = registry.get(&sid).and_then(|r| r.pid).expect("root pid");
        let spawn_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let before =
                warmstart_os::stall::sample_process_tree(root_pid).expect("sample before close");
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
        }
    } else {
        Vec::new()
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

#[tokio::test]
async fn codex_spaced_cmd_shim_stdin_eof_and_argv_round_trip() {
    let Some(node_bin) = warmstart_os::which("node") else {
        return;
    };
    let tmp = std::env::temp_dir().join(format!(
        "warmstart codex space {}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&tmp).expect("create spaced temp dir");
    let js_path = tmp.join("mock-codex.cjs");
    std::fs::write(
        &js_path,
        r#"
let prompt = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (chunk) => { prompt += chunk; });
process.stdin.on('end', () => {
  const argv = process.argv.slice(2);
  process.stdout.write(JSON.stringify({ type: 'thread.started', thread_id: 'thr-123' }) + '\n');
  process.stdout.write(JSON.stringify({
    type: 'item.completed',
    item: {
      id: 'msg-1',
      type: 'agent_message',
      phase: 'final_answer',
      text: JSON.stringify({ argv, prompt: prompt.trim() })
    }
  }) + '\n');
  process.stdout.write(JSON.stringify({
    type: 'turn.completed',
    usage: { input_tokens: 100, cached_input_tokens: 20, output_tokens: 15 }
  }) + '\n');
  process.exit(0);
});
"#,
    )
    .expect("write mock-codex.cjs");

    let shim_path = if cfg!(windows) {
        let p = tmp.join("codex.CMD");
        std::fs::write(
            &p,
            format!(
                "@ECHO off\r\n\"{}\" \"{}\" %*\r\n",
                node_bin.display(),
                js_path.display()
            ),
        )
        .expect("write codex.CMD");
        p
    } else {
        let p = tmp.join("codex");
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\nexec \"{}\" \"{}\" \"$@\"\n",
                node_bin.display(),
                js_path.display()
            ),
        )
        .expect("write codex sh shim");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
        }
        p
    };

    let launch = warmstart_os::launchable(&shim_path);
    let expected_args = vec![
        "exec".to_string(),
        "--json".to_string(),
        "--dangerously-bypass-approvals-and-sandbox".to_string(),
        "--cd".to_string(),
        r"C:\Dev\warmstart_workspaces\ws1".to_string(),
        "--skip-git-repo-check".to_string(),
        "--model".to_string(),
        "gpt-6.2-sol".to_string(),
        "-c".to_string(),
        "model_reasoning_effort=medium".to_string(),
        "-c".to_string(),
        r#"mcp_servers.warmstart.command="C:\\Users\\First Last\\bin\\warmstart-mcp.exe""#
            .to_string(),
        "-c".to_string(),
        "mcp_servers.warmstart.args=[]".to_string(),
        "-c".to_string(),
        r#"mcp_servers.warmstart.env.WARMSTART_DATA_DIR="C:\\Users\\First Last\\warmstart""#
            .to_string(),
    ];
    let mut args = launch.prefix_args;
    args.extend(expected_args.iter().cloned());

    let registry = Arc::new(SessionRegistry::default());
    let mut rx = registry.subscribe();
    let decoder = warmstart_adapters::AdapterRegistry::builtin()
        .get("openai-compatible")
        .expect("openai-compatible adapter")
        .stream_decoder(warmstart_adapters::DecodeOptions::default());

    let sid = registry
        .spawn_stream(StreamSpawnSpec {
            session_id: Some("sess-codex-roundtrip".to_string()),
            worker_id: "worker-codex".to_string(),
            adapter_id: "openai-compatible".to_string(),
            command: launch.command,
            args,
            cwd: tmp.clone(),
            env_overrides: BTreeMap::new(),
            task_id: Some("task-codex".to_string()),
            run_id: Some("run-codex".to_string()),
            output_framing: OutputFraming::Message,
            decoder,
            agent_url: None,
        })
        .expect("spawn codex shim stream");

    registry
        .write_input(&sid, b"Hello codex EOF prompt\n")
        .expect("write prompt");
    registry.end_input(&sid).expect("close stdin EOF");

    let mut saw_init = false;
    let mut saw_text: Option<String> = None;
    let mut saw_usage = false;
    let mut exit_code: Option<Option<i32>> = None;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await else {
            continue;
        };
        match ev {
            RunnerEvent::SessionStream { session_id, event } if session_id == sid => {
                match event["kind"].as_str() {
                    Some("init") if event["session_id"].as_str() == Some("thr-123") => {
                        saw_init = true;
                    }
                    Some("assistant_text") => {
                        saw_text = event["text"].as_str().map(ToOwned::to_owned);
                    }
                    Some("usage") => {
                        assert_eq!(event["usage"]["input"], 80);
                        assert_eq!(event["usage"]["cacheRead"], 20);
                        assert_eq!(event["usage"]["output"], 15);
                        saw_usage = true;
                    }
                    _ => {}
                }
            }
            RunnerEvent::SessionExit {
                session_id,
                exit_code: code,
                ..
            } if session_id == sid => {
                exit_code = Some(code);
                break;
            }
            _ => {}
        }
    }

    let _ = std::fs::remove_dir_all(&tmp);

    assert_eq!(exit_code, Some(Some(0)), "diagnostics: {:?}", registry.diagnostics(&sid));
    assert!(saw_init, "expected thread.started -> Init");
    assert!(saw_usage, "expected turn.completed -> Usage");
    let text = saw_text.expect("expected decoded agent_message");
    let payload: Value = serde_json::from_str(&text).expect("parse mock echo json");
    let got_argv: Vec<String> = payload["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(got_argv, expected_args);
    assert_eq!(payload["prompt"], "Hello codex EOF prompt");
}

#[tokio::test]
async fn stream_log_emits_structured_lines_retains_post_exit_and_caps_buffer() {
    struct BurstDecoder;
    impl StreamDecoder for BurstDecoder {
        fn decode(&mut self, record: &Map<String, Value>) -> Vec<StreamEvent> {
            match record.get("type").and_then(Value::as_str) {
                Some("burst") => {
                    let count = record.get("n").and_then(Value::as_u64).unwrap_or(0);
                    (1..=count)
                        .map(|i| StreamEvent::text(format!("msg-{i}")))
                        .collect()
                }
                _ => vec![],
            }
        }
    }

    let tokens = Arc::new(AgentTokenStore::with_daemon_token("tok"));
    let registry = Arc::new(SessionRegistry::new(tokens, None));
    assert!(registry.stream_log("unknown-session").is_empty());

    let mut rx = registry.subscribe();
    let burst_count = (STREAM_LOG_LINES + 25) as u64;
    let payload = format!(r#"{{"type":"burst","n":{burst_count}}}"#);
    let mut script_guard: Option<PathBuf> = None;
    let (command, args) = if cfg!(windows) {
        let script = std::env::temp_dir().join(format!(
            "warmstart-streamlog-cap-{}-{}.cmd",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let contents = format!("@echo off\r\necho {payload}\r\n");
        std::fs::write(&script, contents).expect("write burst cmd script");
        let path_str = script.to_string_lossy().into_owned();
        script_guard = Some(script);
        (
            PathBuf::from("cmd.exe"),
            vec!["/d".to_string(), "/c".to_string(), path_str],
        )
    } else {
        (
            PathBuf::from("sh"),
            vec!["-c".to_string(), format!("printf '%s\\n' '{payload}'")],
        )
    };

    let sid = registry
        .spawn_stream(StreamSpawnSpec {
            session_id: Some("sess-streamlog-cap".to_string()),
            worker_id: "worker-s".to_string(),
            adapter_id: "claude-code".to_string(),
            command,
            args,
            cwd: std::env::temp_dir(),
            env_overrides: BTreeMap::new(),
            task_id: None,
            run_id: None,
            output_framing: OutputFraming::Message,
            decoder: Box::new(BurstDecoder),
            agent_url: None,
        })
        .expect("spawn burst stream");

    let mut emitted_seqs = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await else {
            continue;
        };
        match ev {
            RunnerEvent::SessionStreamLine { session_id, line } if session_id == sid => {
                assert_eq!(line.kind, StreamLineKind::Text);
                emitted_seqs.push(line.seq);
            }
            RunnerEvent::SessionExit { session_id, .. } if session_id == sid => break,
            _ => {}
        }
    }
    if let Some(p) = script_guard {
        let _ = std::fs::remove_file(p);
    }

    assert_eq!(emitted_seqs.len() as u64, burst_count);
    assert!(emitted_seqs.windows(2).all(|w| w[0] < w[1]));

    // Post-exit stream_log stays retained and capped to the newest STREAM_LOG_LINES entries.
    let retained = registry.stream_log(&sid);
    assert_eq!(retained.len(), STREAM_LOG_LINES);
    assert_eq!(retained.first().unwrap().text, "msg-26");
    assert_eq!(
        retained.last().unwrap().text,
        format!("msg-{burst_count}")
    );
    assert_eq!(
        retained.last().unwrap().seq,
        *emitted_seqs.last().unwrap()
    );
}
