//! Task lifecycle, atomic split/delegation, cross-adapter peer quality review,
//! landing coordinator, questions, and approval policy engine.
//!
//! Ported from `src/daemon/{tasks,cancel,split,delegation,review,reviewer,qualitysql,landing,finish,questions,approvals}.ts`
//! at baseline `v0.3.18`.

pub mod approvals;
pub mod landing;
pub mod lifecycle;
pub mod questions;
pub mod review;
pub mod split;

use std::time::{SystemTime, UNIX_EPOCH};

use uuid::Uuid;
use warmstart_protocol::TaskStatus;

pub type Result<T> = std::result::Result<T, WorkflowError>;

#[derive(Debug, thiserror::Error)]
pub enum WorkflowError {
    #[error(transparent)]
    Db(#[from] warmstart_db::DbError),
    #[error(transparent)]
    Vcs(#[from] warmstart_vcs::VcsError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("validation failed: {}", .0.join("; "))]
    ValidationFailed(Vec<String>),
    #[error("no eligible peer reviewer ({} candidate(s) rejected)", .0.len())]
    NoEligibleReviewer(Vec<review::CandidateRejection>),
}

/// Current wall-clock timestamp in Unix milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Generate a prefixed unique identifier using UUID v4.
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4().simple())
}

/// Serialize a [`TaskStatus`] to its canonical SQLite/wire snake_case string.
pub fn status_to_str(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Ready => "ready",
        TaskStatus::Blocked => "blocked",
        TaskStatus::Scheduled => "scheduled",
        TaskStatus::Assigned => "assigned",
        TaskStatus::Running => "running",
        TaskStatus::AwaitingHuman => "awaiting_human",
        TaskStatus::WaitingWorkers => "waiting_workers",
        TaskStatus::Idle => "idle",
        TaskStatus::PausedQuota => "paused_quota",
        TaskStatus::PausedUser => "paused_user",
        TaskStatus::LandingQueued => "landing_queued",
        TaskStatus::Cancelling => "cancelling",
        TaskStatus::Cancelled => "cancelled",
        TaskStatus::Completed => "completed",
        TaskStatus::Failed => "failed",
    }
}

/// Parse a canonical snake_case task status string into a [`TaskStatus`].
pub fn parse_status(value: &str) -> Result<TaskStatus> {
    match value {
        "ready" => Ok(TaskStatus::Ready),
        "blocked" => Ok(TaskStatus::Blocked),
        "scheduled" => Ok(TaskStatus::Scheduled),
        "assigned" => Ok(TaskStatus::Assigned),
        "running" => Ok(TaskStatus::Running),
        "awaiting_human" => Ok(TaskStatus::AwaitingHuman),
        "waiting_workers" => Ok(TaskStatus::WaitingWorkers),
        "idle" => Ok(TaskStatus::Idle),
        "paused_quota" => Ok(TaskStatus::PausedQuota),
        "paused_user" => Ok(TaskStatus::PausedUser),
        "landing_queued" => Ok(TaskStatus::LandingQueued),
        "cancelling" => Ok(TaskStatus::Cancelling),
        "cancelled" => Ok(TaskStatus::Cancelled),
        "completed" => Ok(TaskStatus::Completed),
        "failed" => Ok(TaskStatus::Failed),
        other => Err(WorkflowError::InvalidInput(format!(
            "unknown task status: {other}"
        ))),
    }
}
