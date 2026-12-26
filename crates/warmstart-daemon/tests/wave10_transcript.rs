use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::{broadcast, watch};
use warmstart_adapters::AdapterRegistry;
use warmstart_cost::{CostModelCatalog, RunUsage};
use warmstart_daemon::performance::TimingMetrics;
use warmstart_daemon::rpc::RpcState;
use warmstart_daemon::runtime::transcript_tailer::{
    parse_transcript_line, poll_all_live, poll_session, sum_usage_block, PollSessionResult,
    TranscriptEvent, TranscriptTailer, UsageTotals,
};
use warmstart_db::{Db, Run, Session};
use warmstart_runner::SessionRegistry;

const NOW: i64 = 1_800_000_000_000;
const SONNET: &str = "claude-sonnet-5-5";
const MUSE: &str = "muse-spark-1.3-contributor";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("clean test directory");
    }
}

struct Fixture {
    state: RpcState,
    tailer: TranscriptTailer,
    path: PathBuf,
    _dir: TempDir,
}

impl Fixture {
    fn new(adapter: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("warmstart-wave10-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let dir = TempDir(dir);
        let path = dir.0.join("session.jsonl");
        let db = Arc::new(Db::open(dir.0.join("warmstart.db")).unwrap());
        db.write(|tx| {
            tx.execute(
                "insert into workers (id, adapter_id, label, isolation_root, created_at)
                 values ('worker', ?, 'fixture', ?, 0)",
                (adapter, dir.0.to_str().unwrap()),
            )?;
            tx.execute(
                "insert into sessions (id, worker_id, adapter_id, transport, cwd, state,
                                       transcript_path, started_at)
                 values ('session', 'worker', ?, 'pty', ?, 'live', ?, 0)",
                (adapter, dir.0.to_str().unwrap(), path.to_str().unwrap()),
            )?;
            tx.execute(
                "insert into runs (id, session_id, worker_id, adapter_id, started_at, ended_at)
                 values ('previous', 'session', 'worker', ?, 0, 1),
                        ('run', 'session', 'worker', ?, 1, null)",
                (adapter, adapter),
            )?;
            Ok(())
        })
        .unwrap();
        let cost_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../costmodels");
        let cost_models = Arc::new(CostModelCatalog::load_from_dir(cost_dir).unwrap());
        let (events_tx, _) = broadcast::channel(32);
        let (shutdown_tx, _) = watch::channel(false);
        let state = RpcState::new(
            db,
            cost_models,
            Arc::new(AdapterRegistry::builtin()),
            Arc::new(SessionRegistry::default()),
            Arc::new(TimingMetrics::default()),
            events_tx,
            "test".into(),
            0,
            shutdown_tx,
            dir.0.clone(),
        );
        Self {
            state,
            tailer: TranscriptTailer::default(),
            path,
            _dir: dir,
        }
    }

    fn append(&self, bytes: &[u8]) {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    fn line(&self, value: Value) {
        self.append(format!("{value}\n").as_bytes());
    }

    fn poll(&self) -> PollSessionResult {
        poll_session(&self.state, &self.tailer, "session", NOW)
    }

    fn run(&self) -> Run {
        self.state.db.get_run("run").unwrap().unwrap()
    }

    fn session(&self) -> Session {
        self.state.db.get_session("session").unwrap().unwrap()
    }
}

fn assistant(request_id: &str, model: &str, usage: Value) -> Value {
    json!({
        "type": "assistant", "requestId": request_id, "effort": "high",
        "message": {"model": model, "usage": usage},
    })
}

#[test]
fn iterations_are_authoritative_and_empty_iterations_fall_back() {
    let usage = json!({
        "input_tokens": 99, "output_tokens": 99, "cache_read_input_tokens": 99,
        "cache_creation_input_tokens": 99, "output_tokens_details": {"thinking_tokens": 8},
        "iterations": [
            {"input_tokens": 2, "output_tokens": 3, "cache_read_input_tokens": 5,
             "cache_creation": {"ephemeral_1h_input_tokens": 7, "ephemeral_5m_input_tokens": 11}},
            {"input_tokens": 13, "output_tokens": 17, "cache_read_input_tokens": 19,
             "cache_creation_input_tokens": 23}
        ]
    });
    assert_eq!(
        sum_usage_block(&usage),
        UsageTotals {
            input: 15,
            output: 20,
            thinking: 8,
            cache_read: 24,
            cache_write_1h: 7,
            cache_write_5m: 34,
        }
    );
    assert_eq!(
        sum_usage_block(&json!({
            "iterations": [], "input_tokens": 9, "cache_creation_input_tokens": 12,
        })),
        UsageTotals {
            input: 9,
            cache_write_5m: 12,
            ..UsageTotals::default()
        }
    );
}

#[test]
fn cache_write_tiers_price_separately_and_unknown_usage_keeps_price_unknown() {
    let fixture = Fixture::new("claude-code");
    let mut events = fixture.state.events_tx.subscribe();
    fixture.line(assistant("r1", SONNET, json!({
        "input_tokens": 1000, "output_tokens": 500, "cache_read_input_tokens": 1000,
        "cache_creation": {"ephemeral_1h_input_tokens": 2000, "ephemeral_5m_input_tokens": 4000},
    })));
    assert_eq!(fixture.poll().context_tokens, Some(8000));
    let run = fixture.run();
    assert_eq!(run.cache_write_tokens, 6000);
    let cm = fixture
        .state
        .cost_models
        .get(run.cost_model_id.as_deref().unwrap())
        .unwrap();
    let base = cm.list_price_usd(
        SONNET,
        RunUsage {
            input_tokens: 1000,
            output_tokens: 500,
            cache_read_tokens: 1000,
            cache_write_tokens: 0,
        },
    );
    // Sonnet 5.5 lists $2/MTok input. The Anthropic fixture lists 2x and 1.25x writes.
    assert!((run.list_usd.unwrap() - (base.value().unwrap() + 0.008 + 0.010)).abs() < 1e-12);
    let run_event: Value = serde_json::from_str(&events.try_recv().unwrap()).unwrap();
    let session_event: Value = serde_json::from_str(&events.try_recv().unwrap()).unwrap();
    assert_eq!(run_event["type"], "run.changed");
    assert_eq!(run_event["run"]["cacheWriteTokens"], 6000);
    assert_eq!(session_event["type"], "session.changed");
    assert_eq!(session_event["session"]["contextTokens"], 8000);

    fixture.line(assistant(
        "r2",
        "unlisted-model",
        json!({"input_tokens": 100}),
    ));
    assert_eq!(fixture.poll().turns_credited, 1);
    let run = fixture.run();
    assert_eq!(run.list_usd, None);
    assert_eq!(run.input_tokens, 1100);
    fixture.line(assistant("r3", SONNET, json!({"input_tokens": 500})));
    fixture.poll();
    assert_eq!(fixture.run().list_usd, None);
}

#[test]
fn synthetic_and_unrelated_records_do_not_reach_the_meter() {
    let fixture = Fixture::new("claude-code");
    let synthetic = assistant("synthetic", "<synthetic>", json!({"input_tokens": 4}));
    assert_eq!(parse_transcript_line(&synthetic.to_string()), None);
    fixture.line(synthetic);
    fixture.line(json!({"type": "user"}));
    fixture.append(b"corrupt\n");
    assert_eq!(fixture.poll(), PollSessionResult::default());
    assert_eq!(fixture.run().input_tokens, 0);
    assert_eq!(fixture.session().context_tokens, None);
}

#[test]
fn compact_boundary_resets_the_counter_and_preserves_last_measured_context() {
    let fixture = Fixture::new("claude-code");
    fixture.line(assistant(
        "r1",
        SONNET,
        json!({"input_tokens": 100, "output_tokens": 5}),
    ));
    fixture.poll();
    assert_eq!(fixture.session().tokens_since_compact, 105);
    let boundary = json!({
        "type": "system", "subtype": "compact_boundary",
        "timestamp": "1970-01-01T00:00:02.345Z",
        "compactMetadata": {"trigger": "auto", "preTokens": 100, "durationMs": 50},
    });
    assert_eq!(
        parse_transcript_line(&boundary.to_string()),
        Some(TranscriptEvent::CompactBoundary {
            trigger: Some("auto".into()),
            pre_tokens: Some(100),
            duration_ms: Some(50),
            ts_ms: Some(2345),
        })
    );
    fixture.line(boundary);
    let result = fixture.poll();
    assert_eq!(result.compact_boundaries, 1);
    assert_eq!(fixture.session().tokens_since_compact, 0);
    assert_eq!(fixture.session().context_tokens, Some(100));
    assert_eq!(fixture.run().output_tokens, 5);
}

#[test]
fn partial_utf8_lines_and_replayed_snapshots_credit_only_positive_deltas() {
    let fixture = Fixture::new("claude-code");
    assert_eq!(fixture.poll(), PollSessionResult::default());
    let snapshot = |input, output| {
        assistant(
            "réq",
            SONNET,
            json!({
                "input_tokens": input, "output_tokens": output, "cache_read_input_tokens": 1000,
            }),
        )
    };
    let first = snapshot(20, 2).to_string();
    let split_at = first.find('é').unwrap() + 1;
    let (head, tail) = first.as_bytes().split_at(split_at);
    fixture.append(head);
    assert_eq!(fixture.poll(), PollSessionResult::default());
    fixture.append(tail);
    assert_eq!(fixture.poll(), PollSessionResult::default());
    fixture.append(b"\r\n");
    assert_eq!(fixture.poll().turns_credited, 1);

    fixture.line(snapshot(20, 2));
    fixture.line(snapshot(10, 1));
    fixture.line(snapshot(20, 5));
    fixture.line(snapshot(22, 5));
    let result = fixture.poll();
    assert_eq!(result.events_processed, 4);
    assert_eq!(result.turns_credited, 2);
    assert_eq!(result.context_tokens, Some(1022));
    assert_eq!(fixture.poll(), PollSessionResult::default());
    fixture.tailer.forget_session("session");
    assert_eq!(fixture.poll().turns_credited, 0);

    let run = fixture.run();
    assert_eq!(
        (run.input_tokens, run.output_tokens, run.cache_read_tokens),
        (22, 5, 1000)
    );
    assert_eq!(fixture.session().tokens_since_compact, 27);
    assert_eq!(
        fixture
            .state
            .db
            .get_run("previous")
            .unwrap()
            .unwrap()
            .input_tokens,
        0
    );
}

#[test]
fn muse_model_calls_credit_fresh_input_and_keep_unpublished_prices_null() {
    let fixture = Fixture::new("muse-code");
    let record = json!({
        "recorded_at": NOW * 1000 + 600,
        "payload_type": "runtime.session",
        "payload": {
            "run_id": "vendor-run", "source_run_record_id": "model-call",
            "event": {"kind": "model_completed", "model": MUSE, "usage": {
                "input_tokens": 24679, "cache_read_tokens": 0, "cached_tokens": 24433,
                "cache_write_tokens": 13, "output_tokens": 24, "reasoning_tokens": 12,
            }},
        },
    });
    assert_eq!(
        parse_transcript_line(&record.to_string()),
        Some(TranscriptEvent::Turn {
            request_id: Some("model-call".into()),
            model: Some(MUSE.into()),
            effort: None,
            totals: UsageTotals {
                input: 233,
                output: 24,
                thinking: 12,
                cache_read: 24433,
                cache_write_1h: 13,
                cache_write_5m: 0
            },
            context_tokens: 24679,
            ts_ms: Some(NOW + 1),
        })
    );
    fixture.line(record.clone());
    fixture.line(record);
    assert_eq!(poll_all_live(&fixture.state, &fixture.tailer, NOW), 2);
    let run = fixture.run();
    assert_eq!(
        (
            run.input_tokens,
            run.output_tokens,
            run.cache_read_tokens,
            run.cache_write_tokens
        ),
        (233, 24, 24433, 13)
    );
    assert_eq!(run.list_usd, None);
    assert_eq!(fixture.session().context_tokens, Some(24679));
    assert_eq!(fixture.session().tokens_since_compact, 270);
    let thinking = fixture
        .state
        .db
        .read(|conn| {
            Ok(
                conn.query_row("select thinking_tokens from turns", [], |row| {
                    row.get::<_, i64>(0)
                })?,
            )
        })
        .unwrap();
    assert_eq!(thinking, 12);
}

#[test]
fn stream_metered_and_closed_sessions_are_skipped() {
    let record = assistant("r1", SONNET, json!({"input_tokens": 5}));
    let stream = Fixture::new("openai-compatible");
    stream.line(record.clone());
    assert_eq!(stream.poll(), PollSessionResult::default());
    let closed = Fixture::new("claude-code");
    closed
        .state
        .db
        .write(|tx| {
            tx.execute("update sessions set state = 'closed', closed_at = 2", [])?;
            Ok(())
        })
        .unwrap();
    closed.line(record);
    assert_eq!(poll_all_live(&closed.state, &closed.tailer, NOW), 0);
    assert_eq!(closed.poll(), PollSessionResult::default());
}
