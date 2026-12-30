//! Native cross-platform OS primitives replacing shell/PowerShell probes.
//!
//! Modules:
//! - [`fspath`] — canonical path normalization, `same_path`, and `within_path`.
//! - [`which`] — PATH lookup respecting `PATHEXT` (Windows) and executable bits (Unix).
//! - [`spawn_env`] — scrubbed child environments prefix-denying `CLAUDE*` and `ANTHROPIC_*`.
//! - [`cow`] — native copy-on-write volume probe (ReFS / APFS / Linux btrfs & XFS).
//! - [`lock`] — single-instance lockfile with native ownership verification and fail-closed checks.
//! - [`stall`] — native process-tree CPU sampler, `tree_cpu_gain`, and `tree_process_turnover`.

#[cfg(windows)]
mod win32;

pub mod cow;
pub mod fspath;
pub mod lock;
pub mod spawn_env;
pub mod stall;
pub mod which;

pub use cow::{probe_cow_support, CowCapability, CowMechanism, CANT_CLONE_PREFIX};
pub use fspath::{canonical_path, normalize_lexical_path, same_path, within_path};
pub use lock::{
    acquire_lock, acquire_lock_with, is_pid_alive, lock_holder_verdict, read_lock, release_lock,
    AcquireLockOptions, AliveSignal, LockAttempt, LockGuard, LockReadResult, LockRecord,
    LockVerdict, ProcessProbeResult,
};
pub use spawn_env::{
    configure_command_env, hide_window, is_denied_env_key, kill_process_tree,
    process_owns_session, read_process_command_line, scrub_env, spawn_env,
    spawn_env_with_overrides,
};
pub use stall::{
    descendants_of, looks_stuck, sample_process_tree, stall_confirmed, tree_cpu_gain,
    tree_process_turnover, ProcessSample, TreeSample,
};
pub use which::{
    augment_path, format_cmd_invocation, launchable, path_key, quote_cmd_arg, std_command_for,
    which, which_in, CmdInvocation, Launchable,
};

#[derive(Debug, thiserror::Error)]
pub enum OsError {
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
