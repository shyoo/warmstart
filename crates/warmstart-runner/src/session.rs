//! Live session registry and stream/PTY executors.
//!
//! Mirrors `src/daemon/sessions.ts`:
//! - **A worker is not a session.** `worker_id` identifies an account/quota; `session_id`
//!   identifies a live OS process and its context.
//! - Stream sessions run with real pipes (`tokio::process::Command`), scrubbed
//!   `warmstart_os::spawn_env()`, and `warmstart_adapters::StreamParser`.
//! - Interactive PTY sessions run inside `warmstart_pty::PtySession` with scrubbed env.
//! - Per-session `/agent` bearer tokens are injected via `WARMSTART_AGENT_TOKEN` and revoked on exit.
//! - Deliberate closes mark `SessionState::Closing` before stopping the owned child handle.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{broadcast, mpsc, oneshot};
use uuid::Uuid;
use warmstart_adapters::{StreamDecoder, StreamEvent, StreamParser, Transport};
use warmstart_db::Db;
use warmstart_pty::{strip_ansi, PtyConfig, PtyEvent, PtySession};

use crate::agent_auth::AgentTokenStore;
use crate::compaction::CompactionGuard;
use crate::events::{RunnerEvent, SessionState};
use crate::peephole::{OutputFraming, PeepholeBuffer};
use crate::stall::StallDetector;
use crate::streamlog::{
    describe_stream, SessionStreamLine, SpawnAsked, StreamLineDraft, STREAM_LOG_LINES,
};
use crate::RunnerError;

/// Bounded scrollback retained per session (256 KB, matching `sessions.ts`).
pub const SCROLLBACK_BYTES: usize = 256 * 1024;
/// Bounded scrollback retained per exited session for post-exit inspection.
const FINISHED_SCROLLBACK_BYTES: usize = 64 * 1024;
/// Maximum number of exited sessions whose scrollback and diagnostics are kept in memory.
pub const FINISHED_SESSIONS_LIMIT: usize = 6;
/// Bounded non-protocol diagnostic tail per stream session.
pub const DIAGNOSTIC_LINES: usize = 5;
pub const DIAGNOSTIC_CHARS: usize = 300;
const EVENTS_CAPACITY: usize = 4096;

/// Metadata snapshot for one session (distinct from its owning worker account).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    pub session_id: String,
    pub worker_id: String,
    pub adapter_id: String,
    pub transport: String,
    pub cwd: PathBuf,
    pub task_id: Option<String>,
    pub run_id: Option<String>,
    pub state: SessionState,
    pub pid: Option<u32>,
    pub started_at: i64,
    pub closed_at: Option<i64>,
    pub prompted_at: Option<i64>,
    pub last_activity_at: Option<i64>,
}

/// Returns `true` when seeing `event` proves a model request was under way (cache TTL evidence).
///
/// Excludes `Init`, `Result`, `Usage`, and `BackgroundTasks` (matching `NO_REQUEST_EVIDENCE`
/// in `src/daemon/sessions.ts`).
pub fn is_request_evidence(event: &StreamEvent) -> bool {
    !matches!(
        event,
        StreamEvent::Init { .. }
            | StreamEvent::Result { .. }
            | StreamEvent::Usage { .. }
            | StreamEvent::BackgroundTasks { .. }
    )
}

/// Configuration for spawning a piped stream session (`--print` / JSONL).
pub struct StreamSpawnSpec {
    pub session_id: Option<String>,
    pub worker_id: String,
    pub adapter_id: String,
    pub command: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env_overrides: BTreeMap<String, String>,
    pub task_id: Option<String>,
    pub run_id: Option<String>,
    pub output_framing: OutputFraming,
    pub decoder: Box<dyn StreamDecoder>,
    /// If set, mints a per-session `/agent` token and injects `WARMSTART_AGENT_TOKEN` + `WARMSTART_AGENT_URL`.
    pub agent_url: Option<String>,
}

/// Configuration for spawning an interactive PTY session via `warmstart-pty`.
pub struct PtySpawnSpec {
    pub session_id: Option<String>,
    pub worker_id: String,
    pub adapter_id: String,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub cols: u16,
    pub rows: u16,
    pub env_overrides: BTreeMap<String, String>,
    pub task_id: Option<String>,
    pub run_id: Option<String>,
    pub agent_url: Option<String>,
}

enum ControlMsg {
    Write(Vec<u8>),
    EndInput,
    Resize { cols: u16, rows: u16 },
    Close,
}

struct LiveSession {
    record: SessionRecord,
    control_tx: mpsc::UnboundedSender<ControlMsg>,
    scrollback: String,
    diagnostics: VecDeque<String>,
    stream_log: VecDeque<SessionStreamLine>,
    closing: bool,
    end_waiters: Vec<oneshot::Sender<Option<i32>>>,
}

#[derive(Default)]
struct RegistryInner {
    live: HashMap<String, LiveSession>,
    finished_scrollback: VecDeque<(String, String)>,
    finished_diagnostics: VecDeque<(String, VecDeque<String>)>,
    finished_stream_logs: VecDeque<(String, VecDeque<SessionStreamLine>)>,
}

/// Central live session executor & registry.
pub struct SessionRegistry {
    inner: Mutex<RegistryInner>,
    events_tx: broadcast::Sender<RunnerEvent>,
    stream_seq: AtomicU64,
    pub agent_tokens: Arc<AgentTokenStore>,
    pub peephole: Arc<PeepholeBuffer>,
    pub compaction: Arc<CompactionGuard>,
    pub stall: Arc<StallDetector>,
    pub db: Option<Arc<Db>>,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self::new(Arc::new(AgentTokenStore::new()), None)
    }
}

impl SessionRegistry {
    pub fn new(agent_tokens: Arc<AgentTokenStore>, db: Option<Arc<Db>>) -> Self {
        let (events_tx, _) = broadcast::channel(EVENTS_CAPACITY);
        Self {
            inner: Mutex::new(RegistryInner::default()),
            events_tx,
            stream_seq: AtomicU64::new(0),
            agent_tokens,
            peephole: Arc::new(PeepholeBuffer::default()),
            compaction: Arc::new(CompactionGuard::new()),
            stall: Arc::new(StallDetector::new()),
            db,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<RunnerEvent> {
        self.events_tx.subscribe()
    }

    pub fn get(&self, session_id: &str) -> Option<SessionRecord> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .live
            .get(session_id)
            .map(|s| s.record.clone())
    }

    pub fn list_live(&self) -> Vec<SessionRecord> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .live
            .values()
            .map(|s| s.record.clone())
            .collect()
    }

    /// Return all live sessions currently running on `worker_id`.
    pub fn sessions_for_worker(&self, worker_id: &str) -> Vec<SessionRecord> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .live
            .values()
            .filter(|s| s.record.worker_id == worker_id)
            .map(|s| s.record.clone())
            .collect()
    }

    pub fn scrollback(&self, session_id: &str) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = inner.live.get(session_id) {
            return Some(s.scrollback.clone());
        }
        inner
            .finished_scrollback
            .iter()
            .rev()
            .find(|(id, _)| id == session_id)
            .map(|(_, data)| data.clone())
    }

    pub fn diagnostics(&self, session_id: &str) -> Option<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let lines = inner
            .live
            .get(session_id)
            .map(|s| &s.diagnostics)
            .or_else(|| {
                inner
                    .finished_diagnostics
                    .iter()
                    .rev()
                    .find(|(id, _)| id == session_id)
                    .map(|(_, d)| d)
            })?;
        if lines.is_empty() {
            None
        } else {
            Some(lines.iter().cloned().collect::<Vec<_>>().join(" / "))
        }
    }

    pub fn stream_log(&self, session_id: &str) -> Vec<SessionStreamLine> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = inner.live.get(session_id) {
            return s.stream_log.iter().cloned().collect();
        }
        inner
            .finished_stream_logs
            .iter()
            .rev()
            .find(|(id, _)| id == session_id)
            .map(|(_, lines)| lines.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Spawn a piped stream session using `warmstart_adapters::StreamParser`.
    pub fn spawn_stream(self: &Arc<Self>, spec: StreamSpawnSpec) -> Result<String, RunnerError> {
        let session_id = spec
            .session_id
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let mut env = build_scrubbed_env(&spec.env_overrides);
        if let Some(agent_url) = &spec.agent_url {
            let token = self.agent_tokens.issue_agent_token(&session_id);
            env.insert("WARMSTART_AGENT_TOKEN".to_string(), token);
            env.insert("WARMSTART_AGENT_URL".to_string(), agent_url.clone());
        }

        let inv = warmstart_os::format_cmd_invocation(&spec.command, &spec.args);
        let mut cmd = Command::new(&inv.command);
        cmd.args(&inv.args)
            .current_dir(&spec.cwd)
            .env_clear()
            .envs(&env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            if let Some(raw) = &inv.raw_tail_arg {
                cmd.raw_arg(raw);
            }
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                self.agent_tokens.revoke_agent_token(&session_id);
                return Err(RunnerError::Io(err));
            }
        };

        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let (control_tx, mut control_rx) = mpsc::unbounded_channel::<ControlMsg>();
        let started_at = now_ms();
        let record = SessionRecord {
            session_id: session_id.clone(),
            worker_id: spec.worker_id,
            adapter_id: spec.adapter_id,
            transport: transport_label(Transport::Stream).to_string(),
            cwd: spec.cwd,
            task_id: spec.task_id.clone(),
            run_id: spec.run_id.clone(),
            state: SessionState::Live,
            pid,
            started_at,
            closed_at: None,
            prompted_at: None,
            last_activity_at: None,
        };

        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.live.insert(
                session_id.clone(),
                LiveSession {
                    record: record.clone(),
                    control_tx,
                    scrollback: String::new(),
                    diagnostics: VecDeque::new(),
                    stream_log: VecDeque::new(),
                    closing: false,
                    end_waiters: Vec::new(),
                },
            );
        }
        self.emit_changed(&record);

        let registry = Arc::clone(self);
        let sid = session_id.clone();
        let task_id = spec.task_id;
        let run_id = spec.run_id;
        let framing = spec.output_framing;
        let mut parser = StreamParser::new(spec.decoder);

        tokio::spawn(async move {
            // Drain stdout lines into StreamParser.
            let out_reg = Arc::clone(&registry);
            let out_sid = sid.clone();
            let out_task = tokio::spawn(async move {
                let Some(stdout) = stdout else {
                    return;
                };
                let mut reader = stdout;
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                            out_reg.append_scrollback(&out_sid, &chunk);
                            let _ = out_reg.events_tx.send(RunnerEvent::SessionData {
                                session_id: out_sid.clone(),
                                data: chunk.clone(),
                            });
                            let events = parser.push(&chunk);
                            for ev in events {
                                out_reg.handle_stream_event(
                                    &out_sid,
                                    task_id.as_deref(),
                                    run_id.as_deref(),
                                    framing,
                                    ev,
                                );
                            }
                        }
                    }
                }
            });

            // Capture stderr lines into bounded diagnostics tail + session.data.
            let err_reg = Arc::clone(&registry);
            let err_sid = sid.clone();
            let err_task = tokio::spawn(async move {
                let Some(stderr) = stderr else {
                    return;
                };
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    err_reg.append_diagnostic(&err_sid, &line);
                    err_reg.append_scrollback(&err_sid, &format!("{line}\n"));
                    let _ = err_reg.events_tx.send(RunnerEvent::SessionData {
                        session_id: err_sid.clone(),
                        data: format!("{line}\n"),
                    });
                }
            });

            let mut stdin_opt = stdin;
            let mut closed_by_control = false;
            let exit_code: Option<i32> = loop {
                tokio::select! {
                    msg = control_rx.recv() => {
                        match msg {
                            Some(ControlMsg::Write(bytes)) => {
                                if let Some(stdin) = stdin_opt.as_mut() {
                                    let _ = stdin.write_all(&bytes).await;
                                    let _ = stdin.flush().await;
                                }
                                registry.mark_prompted(&sid);
                            }
                            Some(ControlMsg::EndInput) => {
                                stdin_opt.take();
                            }
                            Some(ControlMsg::Resize { .. }) => {}
                            Some(ControlMsg::Close) => {
                                closed_by_control = true;
                                stdin_opt.take();
                                if let Some(pid) = child.id() {
                                    let _ = tokio::task::spawn_blocking(move || {
                                        warmstart_os::kill_process_tree(pid);
                                    })
                                    .await;
                                }
                                let _ = child.kill().await;
                            }
                            None => {}
                        }
                    }
                    status = child.wait() => {
                        break status.ok().and_then(|s| s.code());
                    }
                }
            };

            if closed_by_control {
                let mut out_task = out_task;
                if tokio::time::timeout(Duration::from_secs(2), &mut out_task)
                    .await
                    .is_err()
                {
                    out_task.abort();
                }
                let mut err_task = err_task;
                if tokio::time::timeout(Duration::from_secs(2), &mut err_task)
                    .await
                    .is_err()
                {
                    err_task.abort();
                }
            } else {
                let _ = out_task.await;
                let _ = err_task.await;
            }
            registry.finalize_exit(&sid, exit_code);
        });

        Ok(session_id)
    }

    /// Spawn an interactive PTY session backed by `warmstart_pty::PtySession`.
    pub fn spawn_pty(self: &Arc<Self>, spec: PtySpawnSpec) -> Result<String, RunnerError> {
        let session_id = spec
            .session_id
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let mut env = build_scrubbed_env(&spec.env_overrides);
        if !env.keys().any(|k| k.eq_ignore_ascii_case("TERM")) {
            env.insert("TERM".to_string(), "xterm-256color".to_string());
        }
        if let Some(agent_url) = &spec.agent_url {
            let token = self.agent_tokens.issue_agent_token(&session_id);
            env.insert("WARMSTART_AGENT_TOKEN".to_string(), token);
            env.insert("WARMSTART_AGENT_URL".to_string(), agent_url.clone());
        }

        let cfg = PtyConfig::new(spec.command)
            .with_args(spec.args)
            .with_cwd(&spec.cwd)
            .with_size(spec.cols.max(1), spec.rows.max(1))
            .with_env(env);

        let (pty_session, pty_rx) = match PtySession::spawn(cfg) {
            Ok(pair) => pair,
            Err(err) => {
                self.agent_tokens.revoke_agent_token(&session_id);
                return Err(RunnerError::Pty(err.to_string()));
            }
        };

        let pid = pty_session.pid();
        let (control_tx, mut control_rx) = mpsc::unbounded_channel::<ControlMsg>();
        let started_at = now_ms();
        let record = SessionRecord {
            session_id: session_id.clone(),
            worker_id: spec.worker_id,
            adapter_id: spec.adapter_id,
            transport: transport_label(Transport::Pty).to_string(),
            cwd: spec.cwd,
            task_id: spec.task_id,
            run_id: spec.run_id,
            state: SessionState::Live,
            pid,
            started_at,
            closed_at: None,
            prompted_at: None,
            last_activity_at: None,
        };

        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.live.insert(
                session_id.clone(),
                LiveSession {
                    record: record.clone(),
                    control_tx,
                    scrollback: String::new(),
                    diagnostics: VecDeque::new(),
                    stream_log: VecDeque::new(),
                    closing: false,
                    end_waiters: Vec::new(),
                },
            );
        }
        self.emit_changed(&record);

        let pty_arc = Arc::new(Mutex::new(Some(pty_session)));
        let ctrl_pty = Arc::clone(&pty_arc);
        let ctrl_reg = Arc::clone(self);
        let ctrl_sid = session_id.clone();

        tokio::spawn(async move {
            while let Some(msg) = control_rx.recv().await {
                match msg {
                    ControlMsg::Write(bytes) => {
                        if let Ok(guard) = ctrl_pty.lock() {
                            if let Some(p) = guard.as_ref() {
                                let _ = p.write(&bytes);
                            }
                        }
                        ctrl_reg.mark_prompted(&ctrl_sid);
                    }
                    ControlMsg::EndInput => {}
                    ControlMsg::Resize { cols, rows } => {
                        if let Ok(mut guard) = ctrl_pty.lock() {
                            if let Some(p) = guard.as_mut() {
                                let _ = p.resize(cols, rows);
                            }
                        }
                    }
                    ControlMsg::Close => {
                        let pid = ctrl_pty
                            .lock()
                            .ok()
                            .and_then(|g| g.as_ref().and_then(|p| p.pid()));
                        if let Some(pid) = pid {
                            let _ = tokio::task::spawn_blocking(move || {
                                warmstart_os::kill_process_tree(pid);
                            })
                            .await;
                        }
                        if let Ok(mut guard) = ctrl_pty.lock() {
                            if let Some(mut p) = guard.take() {
                                let _ = p.kill();
                            }
                        }
                        break;
                    }
                }
            }
        });

        let reader_reg = Arc::clone(self);
        let reader_sid = session_id.clone();
        let reader_pty = Arc::clone(&pty_arc);
        tokio::task::spawn_blocking(move || {
            for ev in pty_rx {
                match ev {
                    PtyEvent::Output(bytes) => {
                        let text = String::from_utf8_lossy(&bytes).into_owned();
                        reader_reg.append_scrollback(&reader_sid, &text);
                        let _ = reader_reg.events_tx.send(RunnerEvent::SessionData {
                            session_id: reader_sid.clone(),
                            data: text,
                        });
                    }
                    PtyEvent::Eof => break,
                }
            }
            let exit_code = reader_pty
                .lock()
                .ok()
                .and_then(|mut g| g.take())
                .and_then(|p| p.wait().ok())
                .map(|s| s.exit_code as i32);
            reader_reg.finalize_exit(&reader_sid, exit_code);
        });

        Ok(session_id)
    }

    pub fn write_input(&self, session_id: &str, data: &[u8]) -> Result<(), RunnerError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let session = inner
            .live
            .get(session_id)
            .ok_or_else(|| RunnerError::NotFound(session_id.to_string()))?;
        session
            .control_tx
            .send(ControlMsg::Write(data.to_vec()))
            .map_err(|_| RunnerError::Message(format!("session '{session_id}' input closed")))
    }

    pub fn end_input(&self, session_id: &str) -> Result<(), RunnerError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let session = inner
            .live
            .get(session_id)
            .ok_or_else(|| RunnerError::NotFound(session_id.to_string()))?;
        session
            .control_tx
            .send(ControlMsg::EndInput)
            .map_err(|_| RunnerError::Message(format!("session '{session_id}' input closed")))
    }

    pub fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<(), RunnerError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let session = inner
            .live
            .get(session_id)
            .ok_or_else(|| RunnerError::NotFound(session_id.to_string()))?;
        session
            .control_tx
            .send(ControlMsg::Resize { cols, rows })
            .map_err(|_| RunnerError::Message(format!("session '{session_id}' closed")))
    }

    /// Ask a live session to close cleanly, marking `SessionState::Closing` first.
    pub fn close_session(&self, session_id: &str) -> bool {
        let record = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(session) = inner.live.get_mut(session_id) else {
                return false;
            };
            session.closing = true;
            session.record.state = SessionState::Closing;
            let _ = session.control_tx.send(ControlMsg::Close);
            session.record.clone()
        };
        self.agent_tokens.revoke_agent_token(session_id);
        self.emit_changed(&record);
        true
    }

    /// Ask a live session to close and wait until its exit event lands (or `timeout` elapses).
    pub async fn close_and_wait(&self, session_id: &str, timeout: Duration) -> bool {
        let rx = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(session) = inner.live.get_mut(session_id) else {
                return true;
            };
            let (tx, rx) = oneshot::channel();
            session.end_waiters.push(tx);
            rx
        };
        self.close_session(session_id);
        tokio::time::timeout(timeout, rx).await.is_ok()
    }

    fn handle_stream_event(
        &self,
        session_id: &str,
        task_id: Option<&str>,
        run_id: Option<&str>,
        framing: OutputFraming,
        event: StreamEvent,
    ) {
        if is_request_evidence(&event) {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(s) = inner.live.get_mut(session_id) {
                s.record.last_activity_at = Some(now_ms());
            }
        }
        if matches!(event, StreamEvent::Compact { .. }) {
            self.compaction.note_compaction_landed(session_id);
        }

        if let Some(tid) = task_id {
            let now = now_ms();
            let emitted = match &event {
                StreamEvent::ToolUse { summary, .. } => {
                    if let Some(rid) = run_id {
                        self.peephole.note_reply_boundary(rid);
                    }
                    self.peephole
                        .note_activity(tid, &format!("{summary}\n"), run_id, OutputFraming::Message, now)
                }
                StreamEvent::Thinking { start: true, .. } => self.peephole.note_activity(
                    tid,
                    "[thinking…]\n",
                    run_id,
                    OutputFraming::Message,
                    now,
                ),
                StreamEvent::AssistantText { text, .. } => {
                    if let Some(rid) = run_id {
                        self.peephole.note_reply_text(rid, text, framing);
                    }
                    self.peephole
                        .note_assistant_activity(tid, text, run_id, framing, now)
                }
                _ => Vec::new(),
            };
            for activity in emitted {
                let _ = self.events_tx.send(RunnerEvent::TaskActivity { activity });
            }
        }

        let asked = if matches!(event, StreamEvent::Init { .. }) {
            self.db
                .as_ref()
                .and_then(|db| db.get_session(session_id).ok().flatten())
                .filter(|row| row.model.is_some() || row.effort.is_some())
                .map(|row| SpawnAsked {
                    model: row.model,
                    effort: row.effort,
                    permission_mode: None,
                })
        } else {
            None
        };
        if let Some(draft) = describe_stream(&event, asked.as_ref()) {
            let line = self.note_stream_line(session_id, draft, now_ms());
            let _ = self.events_tx.send(RunnerEvent::SessionStreamLine {
                session_id: session_id.to_string(),
                line,
            });
        }

        if let Ok(value) = serde_json::to_value(&event) {
            let _ = self.events_tx.send(RunnerEvent::SessionStream {
                session_id: session_id.to_string(),
                event: value,
            });
        }
    }

    fn note_stream_line(
        &self,
        session_id: &str,
        draft: StreamLineDraft,
        ts: i64,
    ) -> SessionStreamLine {
        let seq = self.stream_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let line = draft.into_line(seq, ts);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = inner.live.get_mut(session_id) {
            s.stream_log.push_back(line.clone());
            while s.stream_log.len() > STREAM_LOG_LINES {
                s.stream_log.pop_front();
            }
        }
        line
    }

    fn mark_prompted(&self, session_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = inner.live.get_mut(session_id) {
            s.record.prompted_at = Some(now_ms());
        }
    }

    fn append_scrollback(&self, session_id: &str, chunk: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = inner.live.get_mut(session_id) {
            s.scrollback.push_str(chunk);
            if s.scrollback.len() > SCROLLBACK_BYTES {
                let cut = s.scrollback.len() - SCROLLBACK_BYTES;
                let mut start = cut;
                while start < s.scrollback.len() && !s.scrollback.is_char_boundary(start) {
                    start += 1;
                }
                s.scrollback.drain(..start);
            }
        }
    }

    fn append_diagnostic(&self, session_id: &str, line: &str) {
        let clean = strip_ansi(line.as_bytes());
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            return;
        }
        let capped = if trimmed.chars().count() > DIAGNOSTIC_CHARS {
            let mut s: String = trimmed.chars().take(DIAGNOSTIC_CHARS).collect();
            s.push('…');
            s
        } else {
            trimmed.to_string()
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = inner.live.get_mut(session_id) {
            s.diagnostics.push_back(capped);
            while s.diagnostics.len() > DIAGNOSTIC_LINES {
                s.diagnostics.pop_front();
            }
        }
    }

    fn finalize_exit(&self, session_id: &str, exit_code: Option<i32>) {
        let (record, deliberate_close, waiters) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(mut live) = inner.live.remove(session_id) else {
                return;
            };
            let deliberate = live.closing;
            live.record.closed_at = Some(now_ms());
            live.record.state = if deliberate || exit_code == Some(0) {
                SessionState::Closed
            } else {
                SessionState::Failed
            };

            // Retain bounded scrollback & diagnostics for post-exit inspection.
            if !live.scrollback.is_empty() {
                if live.scrollback.len() > FINISHED_SCROLLBACK_BYTES {
                    let mut start = live.scrollback.len() - FINISHED_SCROLLBACK_BYTES;
                    while !live.scrollback.is_char_boundary(start) && start < live.scrollback.len()
                    {
                        start += 1;
                    }
                    live.scrollback.drain(..start);
                }
                live.scrollback.shrink_to_fit();
                inner
                    .finished_scrollback
                    .push_back((session_id.to_string(), live.scrollback));
                while inner.finished_scrollback.len() > FINISHED_SESSIONS_LIMIT {
                    inner.finished_scrollback.pop_front();
                }
            }
            if !live.diagnostics.is_empty() {
                inner
                    .finished_diagnostics
                    .push_back((session_id.to_string(), live.diagnostics));
                while inner.finished_diagnostics.len() > FINISHED_SESSIONS_LIMIT {
                    inner.finished_diagnostics.pop_front();
                }
            }
            if !live.stream_log.is_empty() {
                inner
                    .finished_stream_logs
                    .push_back((session_id.to_string(), live.stream_log));
                while inner.finished_stream_logs.len() > FINISHED_SESSIONS_LIMIT {
                    inner.finished_stream_logs.pop_front();
                }
            }

            (live.record, deliberate, live.end_waiters)
        };

        self.agent_tokens.revoke_agent_token(session_id);
        self.stall.forget(session_id);
        self.compaction.clear(session_id);
        self.emit_changed(&record);
        let _ = self.events_tx.send(RunnerEvent::SessionExit {
            session_id: session_id.to_string(),
            exit_code,
            deliberate_close,
        });
        for waiter in waiters {
            let _ = waiter.send(exit_code);
        }
    }

    fn emit_changed(&self, record: &SessionRecord) {
        let _ = self.events_tx.send(RunnerEvent::SessionChanged {
            session_id: record.session_id.clone(),
            worker_id: record.worker_id.clone(),
            state: record.state,
            pid: record.pid,
        });
    }
}

fn build_scrubbed_env(overrides: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = warmstart_os::spawn_env();
    for (k, v) in overrides {
        if warmstart_os::is_denied_env_key(k) {
            continue;
        }
        if cfg!(windows) && k.eq_ignore_ascii_case("PATH") {
            let key = warmstart_os::path_key(&env);
            env.insert(key, v.clone());
        } else {
            env.insert(k.clone(), v.clone());
        }
    }
    warmstart_os::scrub_env(env)
}

fn transport_label(t: Transport) -> &'static str {
    match t {
        Transport::Stream => "stream",
        Transport::Pty => "pty",
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
