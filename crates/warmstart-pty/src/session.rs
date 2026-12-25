//! Cross-platform PTY / ConPTY session wrapper backed by `portable-pty`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use thiserror::Error;

use crate::backscroll::{BackscrollBuffer, DEFAULT_SCROLLBACK_BYTES};
use crate::termquery::{QueryConfig, TerminalAnswerer};

#[derive(Debug, Error)]
pub enum PtyError {
    #[error("invalid PTY dimensions: cols={cols}, rows={rows}")]
    InvalidDimensions { cols: u16, rows: u16 },
    #[error("failed to spawn PTY session: {0}")]
    Spawn(String),
    #[error("failed to resize PTY session: {0}")]
    Resize(String),
    #[error("failed to write to PTY session: {0}")]
    Write(String),
    #[error("PTY I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Message(String),
}

/// Scrub host environment matching `spawnEnv()` in `AGENTS.md`: prefix-deny `CLAUDE*` and
/// `ANTHROPIC_*`, and ensure `TERM=xterm-256color` when absent.
pub fn scrubbed_host_env() -> BTreeMap<String, String> {
    scrub_env_iter(std::env::vars())
}

pub fn scrub_env_iter<I>(vars: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut env = BTreeMap::new();
    for (key, value) in vars {
        let upper = key.to_ascii_uppercase();
        if upper.starts_with("CLAUDE") || upper.starts_with("ANTHROPIC_") {
            continue;
        }
        env.insert(key, value);
    }
    if !env.keys().any(|k| k.eq_ignore_ascii_case("TERM")) {
        env.insert("TERM".to_string(), "xterm-256color".to_string());
    }
    env
}

/// Configuration for spawning a `PtySession`.
#[derive(Debug, Clone)]
pub struct PtyConfig {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub cols: u16,
    pub rows: u16,
    pub env: BTreeMap<String, String>,
    /// When `true` (default), clears inherited environment before applying `env`.
    pub clear_env: bool,
    pub max_scrollback_bytes: usize,
    /// When `Some`, automatically replies to matching terminal queries (CPR, DA1, DA2, OSC, DECRQM).
    pub auto_answer_queries: Option<QueryConfig>,
}

impl PtyConfig {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            cols: 120,
            rows: 36,
            env: scrubbed_host_env(),
            clear_env: true,
            max_scrollback_bytes: DEFAULT_SCROLLBACK_BYTES,
            auto_answer_queries: None,
        }
    }

    pub fn with_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_size(mut self, cols: u16, rows: u16) -> Self {
        self.cols = cols;
        self.rows = rows;
        self
    }

    pub fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = env;
        self
    }

    pub fn with_env_var(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    pub fn with_scrollback_bytes(mut self, max_bytes: usize) -> Self {
        self.max_scrollback_bytes = max_bytes;
        self
    }

    pub fn with_query_responder(mut self, config: QueryConfig) -> Self {
        self.auto_answer_queries = Some(config);
        self
    }
}

/// Events emitted by the PTY background reader thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyEvent {
    Output(Vec<u8>),
    Eof,
}

/// Exit status reported by a terminated PTY child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyExitStatus {
    pub exit_code: u32,
    pub signal: Option<String>,
    pub success: bool,
}

impl From<portable_pty::ExitStatus> for PtyExitStatus {
    fn from(status: portable_pty::ExitStatus) -> Self {
        let rendered = status.to_string();
        let signal = rendered
            .strip_prefix("Terminated by ")
            .map(str::to_string);
        Self {
            exit_code: status.exit_code(),
            signal,
            success: status.success(),
        }
    }
}

/// Grace window after child exit before closing ConPTY master so trailing output drains.
const CONPTY_DRAIN_AFTER_EXIT: Duration = Duration::from_millis(60);
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

type ExitState = Arc<(Mutex<Option<Result<PtyExitStatus, String>>>, Condvar)>;

/// A live cross-platform pseudo-terminal session backed by `portable-pty` (ConPTY on Windows).
pub struct PtySession {
    pid: Option<u32>,
    size: (u16, u16),
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    writer: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
    exit_state: ExitState,
    backscroll: Arc<Mutex<BackscrollBuffer>>,
    queries_answered: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
    reader_handle: Option<JoinHandle<()>>,
    waiter_handle: Option<JoinHandle<()>>,
}

fn close_pty_handles(
    writer: &Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    master: &Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
) {
    if let Ok(mut w) = writer.lock() {
        w.take();
    }
    // Dropping MasterPty closes the Windows ConPTY pseudo-console (ClosePseudoConsole), which is
    // required for ReadFile on the output pipe to unblock and emit EOF after child exit.
    if let Ok(mut m) = master.lock() {
        m.take();
    }
}

impl PtySession {
    /// Spawn a new PTY session with explicit dimensions, working directory, and scrubbed env.
    pub fn spawn(config: PtyConfig) -> Result<(Self, Receiver<PtyEvent>), PtyError> {
        if config.cols == 0 || config.rows == 0 {
            return Err(PtyError::InvalidDimensions {
                cols: config.cols,
                rows: config.rows,
            });
        }

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: config.rows,
                cols: config.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| PtyError::Spawn(e.to_string()))?;

        let mut cmd = CommandBuilder::new(&config.program);
        cmd.args(&config.args);
        if let Some(ref cwd) = config.cwd {
            cmd.cwd(cwd);
        }
        if config.clear_env {
            cmd.env_clear();
        }
        for (k, v) in &config.env {
            cmd.env(k, v);
        }

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| PtyError::Spawn(e.to_string()))?;
        // Drop slave immediately so Unix masters observe EOF once the child exits.
        drop(pair.slave);

        let pid = child.process_id();
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| PtyError::Spawn(format!("failed to clone PTY reader: {e}")))?;
        let raw_writer = pair
            .master
            .take_writer()
            .map_err(|e| PtyError::Spawn(format!("failed to take PTY writer: {e}")))?;

        let master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>> =
            Arc::new(Mutex::new(Some(pair.master)));
        let writer: Arc<Mutex<Option<Box<dyn Write + Send>>>> =
            Arc::new(Mutex::new(Some(raw_writer)));
        let child_arc: Arc<Mutex<Box<dyn Child + Send + Sync>>> = Arc::new(Mutex::new(child));
        let exit_state: ExitState = Arc::new((Mutex::new(None), Condvar::new()));
        let backscroll = Arc::new(Mutex::new(BackscrollBuffer::new(
            config.max_scrollback_bytes,
        )));
        let queries_answered = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();

        let reader_writer = Arc::clone(&writer);
        let reader_backscroll = Arc::clone(&backscroll);
        let reader_answered = Arc::clone(&queries_answered);
        let reader_closed = Arc::clone(&closed);
        let query_cfg = config.auto_answer_queries;

        let reader_handle = thread::Builder::new()
            .name(format!("warmstart-pty-reader-{}", pid.unwrap_or(0)))
            .spawn(move || {
                let mut answerer = query_cfg.map(TerminalAnswerer::new);
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let chunk = buf[..n].to_vec();
                            if let Ok(mut ring) = reader_backscroll.lock() {
                                ring.push(&chunk);
                            }
                            if let Some(ref mut ans) = answerer {
                                let reply = ans.push(&chunk);
                                if !reply.is_empty() {
                                    reader_answered.store(ans.answered(), Ordering::Relaxed);
                                    if let Ok(mut wguard) = reader_writer.lock() {
                                        if let Some(ref mut w) = *wguard {
                                            let _ = w.write_all(&reply);
                                            let _ = w.flush();
                                        }
                                    }
                                }
                            }
                            if tx.send(PtyEvent::Output(chunk)).is_err() {
                                break;
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                    if reader_closed.load(Ordering::Acquire) {
                        break;
                    }
                }
                let _ = tx.send(PtyEvent::Eof);
            })
            .map_err(|e| PtyError::Spawn(format!("failed to start reader thread: {e}")))?;

        // Lightweight exit watcher: polls child completion so Windows ConPTY closes its
        // pseudo-console shortly after exit and emits PtyEvent::Eof even without caller kill().
        let watcher_child = Arc::clone(&child_arc);
        let watcher_exit = Arc::clone(&exit_state);
        let watcher_master = Arc::clone(&master);
        let watcher_writer = Arc::clone(&writer);
        let watcher_closed = Arc::clone(&closed);

        let waiter_handle = thread::Builder::new()
            .name(format!("warmstart-pty-waiter-{}", pid.unwrap_or(0)))
            .spawn(move || {
                loop {
                    let poll = {
                        let Ok(mut guard) = watcher_child.lock() else {
                            break;
                        };
                        guard.try_wait()
                    };
                    match poll {
                        Ok(Some(status)) => {
                            let (lock, cvar) = &*watcher_exit;
                            if let Ok(mut slot) = lock.lock() {
                                if slot.is_none() {
                                    *slot = Some(Ok(PtyExitStatus::from(status)));
                                }
                                cvar.notify_all();
                            }
                            if !watcher_closed.load(Ordering::Acquire) {
                                thread::sleep(CONPTY_DRAIN_AFTER_EXIT);
                            }
                            close_pty_handles(&watcher_writer, &watcher_master);
                            break;
                        }
                        Ok(None) => {
                            if watcher_closed.load(Ordering::Acquire) {
                                // kill() is responsible for waiting & closing.
                                break;
                            }
                            thread::sleep(EXIT_POLL_INTERVAL);
                        }
                        Err(err) => {
                            let (lock, cvar) = &*watcher_exit;
                            if let Ok(mut slot) = lock.lock() {
                                if slot.is_none() {
                                    *slot = Some(Err(err.to_string()));
                                }
                                cvar.notify_all();
                            }
                            close_pty_handles(&watcher_writer, &watcher_master);
                            break;
                        }
                    }
                }
            })
            .map_err(|e| PtyError::Spawn(format!("failed to start exit waiter thread: {e}")))?;

        Ok((
            Self {
                pid,
                size: (config.cols, config.rows),
                master,
                writer,
                child: child_arc,
                exit_state,
                backscroll,
                queries_answered,
                closed,
                reader_handle: Some(reader_handle),
                waiter_handle: Some(waiter_handle),
            },
            rx,
        ))
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    pub fn write(&self, data: &[u8]) -> Result<(), PtyError> {
        let mut guard = self
            .writer
            .lock()
            .map_err(|_| PtyError::Write("PTY writer mutex poisoned".to_string()))?;
        let Some(ref mut writer) = *guard else {
            return Err(PtyError::Write("PTY session is closed".to_string()));
        };
        writer
            .write_all(data)
            .map_err(|e| PtyError::Write(e.to_string()))?;
        writer
            .flush()
            .map_err(|e| PtyError::Write(e.to_string()))?;
        Ok(())
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), PtyError> {
        if cols == 0 || rows == 0 {
            return Err(PtyError::InvalidDimensions { cols, rows });
        }
        let guard = self
            .master
            .lock()
            .map_err(|_| PtyError::Resize("PTY master mutex poisoned".to_string()))?;
        let Some(ref master) = *guard else {
            return Err(PtyError::Resize("PTY session is closed".to_string()));
        };
        master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| PtyError::Resize(e.to_string()))?;
        self.size = (cols, rows);
        Ok(())
    }

    pub fn try_wait(&self) -> Result<Option<PtyExitStatus>, PtyError> {
        let (lock, _) = &*self.exit_state;
        if let Ok(slot) = lock.lock() {
            if let Some(ref res) = *slot {
                return match res {
                    Ok(status) => Ok(Some(status.clone())),
                    Err(msg) => Err(PtyError::Message(msg.clone())),
                };
            }
        }
        let mut child = self
            .child
            .lock()
            .map_err(|_| PtyError::Message("PTY child mutex poisoned".to_string()))?;
        match child.try_wait()? {
            Some(status) => {
                let converted = PtyExitStatus::from(status);
                if let Ok(mut slot) = lock.lock() {
                    if slot.is_none() {
                        *slot = Some(Ok(converted.clone()));
                    }
                    let (_, cvar) = &*self.exit_state;
                    cvar.notify_all();
                }
                Ok(Some(converted))
            }
            None => Ok(None),
        }
    }

    pub fn wait(&self) -> Result<PtyExitStatus, PtyError> {
        let (lock, cvar) = &*self.exit_state;
        let mut slot = lock
            .lock()
            .map_err(|_| PtyError::Message("PTY exit state mutex poisoned".to_string()))?;
        loop {
            if let Some(ref res) = *slot {
                return match res {
                    Ok(status) => Ok(status.clone()),
                    Err(msg) => Err(PtyError::Message(msg.clone())),
                };
            }
            slot = cvar
                .wait(slot)
                .map_err(|_| PtyError::Message("PTY exit state condvar poisoned".to_string()))?;
        }
    }

    pub fn backscroll_bytes(&self) -> Vec<u8> {
        self.backscroll
            .lock()
            .map(|b| b.snapshot_bytes())
            .unwrap_or_default()
    }

    pub fn backscroll_text(&self) -> String {
        self.backscroll
            .lock()
            .map(|b| b.snapshot_utf8_lossy())
            .unwrap_or_default()
    }

    pub fn queries_answered(&self) -> usize {
        self.queries_answered.load(Ordering::Relaxed)
    }

    /// Terminate the spawned child session and release PTY handles so the reader exits cleanly.
    /// Never kills by image name or bare PID — uses `portable-pty`'s `Child::kill()` handle.
    ///
    /// Note: calls `Child::kill()` rather than `ChildKiller::kill()` because `portable-pty 0.8.1`
    /// has an inverted `TerminateProcess` return-value check in `WinChildKiller::kill()` (returns
    /// `Err(last_os_error)` on success). `WinChild::kill()` masks that bug cleanly, and we confirm
    /// actual termination via `child.wait()`.
    pub fn kill(&mut self) -> Result<(), PtyError> {
        self.closed.store(true, Ordering::Release);
        let status_res = if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            child.wait().map(PtyExitStatus::from).map_err(|e| e.to_string())
        } else {
            Err("PTY child mutex poisoned".to_string())
        };
        let (lock, cvar) = &*self.exit_state;
        if let Ok(mut slot) = lock.lock() {
            if slot.is_none() {
                *slot = Some(status_res.clone());
            }
            cvar.notify_all();
        }
        close_pty_handles(&self.writer, &self.master);
        if let Some(handle) = self.waiter_handle.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.reader_handle.take() {
            let _ = handle.join();
        }
        status_res.map(|_| ()).map_err(PtyError::Message)
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        let mut final_status = None;
        if let Ok(mut child) = self.child.lock() {
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
                final_status = child.wait().ok().map(PtyExitStatus::from);
            }
        }
        if let Some(st) = final_status {
            let (lock, cvar) = &*self.exit_state;
            if let Ok(mut slot) = lock.lock() {
                if slot.is_none() {
                    *slot = Some(Ok(st));
                }
                cvar.notify_all();
            }
        }
        close_pty_handles(&self.writer, &self.master);
        if let Some(handle) = self.waiter_handle.take() {
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        if let Some(handle) = self.reader_handle.take() {
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_env_drops_claude_and_anthropic_and_sets_term() {
        let scrubbed = scrub_env_iter(vec![
            ("PATH".into(), "/usr/bin".into()),
            ("CLAUDECODE".into(), "1".into()),
            ("claude_session_id".into(), "abc".into()),
            ("ANTHROPIC_API_KEY".into(), "sk-secret".into()),
            ("anthropic_base_url".into(), "https://example.invalid".into()),
            ("CUSTOM_VAR".into(), "keep".into()),
        ]);
        assert_eq!(scrubbed.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert_eq!(scrubbed.get("CUSTOM_VAR").map(String::as_str), Some("keep"));
        assert_eq!(
            scrubbed.get("TERM").map(String::as_str),
            Some("xterm-256color")
        );
        assert!(!scrubbed.keys().any(|k| k.to_ascii_uppercase().starts_with("CLAUDE")));
        assert!(!scrubbed.keys().any(|k| k.to_ascii_uppercase().starts_with("ANTHROPIC_")));
    }

    #[test]
    fn spawn_rejects_zero_dimensions() {
        let cfg = PtyConfig::new("cmd.exe").with_size(0, 24);
        assert!(matches!(
            PtySession::spawn(cfg),
            Err(PtyError::InvalidDimensions { cols: 0, rows: 24 })
        ));
    }
}
