//! Authoritative eligibility gates, objective weight vector, 12-term scoring, and reserve engine.
//!
//! Populated in Wave 3 (Phase 4).

#[derive(Debug, thiserror::Error)]
pub enum SchedulerError {
    #[error("{0}")]
    Message(String),
}
