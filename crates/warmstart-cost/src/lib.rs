//! Versioned cost model catalog, layered money pricing, and quota accounting.
//!
//! Populated in Wave 2 (Phase 3).

#[derive(Debug, thiserror::Error)]
pub enum CostError {
    #[error("{0}")]
    Message(String),
}
