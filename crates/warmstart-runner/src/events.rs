//! Structured events emitted by live stream and PTY sessions.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::peephole::TaskActivityEvent;
use crate::streamlog::SessionStreamLine;

/// Lifecycle state of a live session process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Starting,
    Live,
    Closing,
    Closed,
    Failed,
}

/// Event emitted by [`crate::SessionRegistry`] onto its broadcast channel.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum RunnerEvent {
    #[serde(rename = "session.changed")]
    SessionChanged {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "workerId")]
        worker_id: String,
        state: SessionState,
        pid: Option<u32>,
    },
    #[serde(rename = "session.data")]
    SessionData {
        #[serde(rename = "sessionId")]
        session_id: String,
        data: String,
    },
    #[serde(rename = "session.stream.raw")]
    SessionStream {
        #[serde(rename = "sessionId")]
        session_id: String,
        event: Value,
    },
    #[serde(rename = "session.stream")]
    SessionStreamLine {
        #[serde(rename = "sessionId")]
        session_id: String,
        line: SessionStreamLine,
    },
    #[serde(rename = "session.exit")]
    SessionExit {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "exitCode")]
        exit_code: Option<i32>,
        #[serde(rename = "deliberateClose")]
        deliberate_close: bool,
    },
    #[serde(rename = "task.activity")]
    TaskActivity {
        #[serde(flatten)]
        activity: TaskActivityEvent,
    },
}
