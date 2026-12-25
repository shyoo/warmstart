//! SQLite WAL store backed by bundled `rusqlite`.
//!
//! Populated in Wave 1 (Gate 0 Spike C + `v0.3.18` baseline schema at `user_version = 101`).

pub use warmstart_protocol::SCHEMA_BASELINE_VERSION;

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("unsupported database schema version {found}; upgrade via Warmstart v0.3.18 first (minimum supported: {minimum})")]
    UnsupportedSchemaVersion { found: u32, minimum: u32 },
}
