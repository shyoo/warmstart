//! Git, Jujutsu (`jj`), and worktree pool engine.

mod command;
mod git;
mod jj;
pub mod loomfs;
mod origin;
mod pool;

use std::path::{Path, PathBuf};

pub use git::{branch_commits_equivalent_to, git, recent_branch_commits, GitBackend, StatusEntry};
pub use jj::{ensure_git_info_excludes, prepare_windows_junction_excludes, JjBackend};
pub use loomfs::{
    attach_base_snapshot, ensure_base_snapshot, ensure_base_snapshot_with_excludes,
    ensure_mount_target_absent, ensure_pool_mount, ensure_slot_mount, ensure_trunk_mount,
    parse_and_validate_loomfs_value, pool_workspace_name, recycle_slot, slot_workspace_name,
    trunk_workspace_name, LoomFsClient, LoomFsConfig, LoomFsDoctor, LoomFsMode,
    LoomFsMountOptions, LoomFsTrunkConfig, LoomFsWorkspace,
};
pub use origin::{
    guard_origin, origin_refusal, push_to_target, OriginAction, OriginApproval, PushOutcome,
    RepoTrust,
};
pub use pool::{resolve_workspace_mode, WorkspaceMode, WorkspaceModeSource, WorktreePool};

pub type Result<T> = std::result::Result<T, VcsError>;

#[derive(Debug, thiserror::Error)]
pub enum VcsError {
    #[error("{0}")]
    Message(String),
    #[error("{0} executable is unavailable")]
    MissingBinary(&'static str),
    #[error("{program} {operation} failed ({status}): {stderr}")]
    Command {
        program: &'static str,
        operation: String,
        status: std::process::ExitStatus,
        stderr: String,
    },
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Utf8(#[from] std::string::FromUtf8Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentCommit {
    pub short_sha: String,
    pub subject: String,
}

#[derive(Debug, Clone)]
pub struct WorkspaceEntry {
    pub path: PathBuf,
    pub branch: Option<String>,
}

#[derive(Debug, Default)]
pub struct WorkspaceChanges {
    pub dirty_files: Vec<PathBuf>,
    pub untracked_files: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rescue {
    Commit {
        branch: Option<String>,
        sha: String,
        files: usize,
    },
    Stash {
        sha: String,
        files: usize,
    },
}

pub const RESCUE_TRAILER: &str = "Multi-Agent-Controller-Rescue";

fn rescue_message(files: usize) -> String {
    format!(
        "wip: {files} file(s) an interrupted run left behind\n\n\
         Warmstart preserved this work for the next run. Amend it or build on it before landing.\n\n\
         {RESCUE_TRAILER}: {files}"
    )
}

/// Operations needed by the pool and landing code. The caller holds the relevant workspace
/// lease during mutation and supplies the base selected by the task's finish policy.
pub trait VcsBackend {
    fn resolve_revision(&self, root: &Path, rev: &str) -> Result<String> {
        crate::git::require_revision(root, rev)
    }
    fn is_valid_workspace(&self, _path: &Path) -> bool {
        true
    }
    fn prune_stale_workspace(&self, _root: &Path, _path: &Path) -> Result<()> {
        Ok(())
    }
    fn add_workspace(&self, root: &Path, path: &Path, base: &str) -> Result<()>;
    fn list_workspaces(&self, root: &Path) -> Result<Vec<WorkspaceEntry>>;
    fn current_branch(&self, path: &Path) -> Result<Option<String>>;
    fn changes(&self, path: &Path) -> Result<WorkspaceChanges>;
    fn branch_exists(&self, root: &Path, branch: &str) -> Result<bool>;
    fn create_branch(&self, root: &Path, branch: &str, base: &str) -> Result<()>;
    fn switch_branch(&self, path: &Path, branch: &str, create_from: Option<&str>) -> Result<()>;
    fn catch_up_empty_branch(&self, path: &Path, branch: &str, base: &str) -> Result<()>;
    fn detach_workspace(&self, path: &Path, base: &str) -> Result<()>;
    fn rescue_dirty(&self, path: &Path, destination: &str) -> Result<Option<Rescue>>;
    fn landed_ref(&self, path: &Path, target: &str) -> Result<String>;
    fn commits_only_on(
        &self,
        path: &Path,
        branch: &str,
        target: &str,
        also: &[&str],
    ) -> Result<usize>;
}

pub fn landed_ref(backend: &dyn VcsBackend, path: &Path, target: &str) -> Result<String> {
    backend.landed_ref(path, target)
}

pub fn commits_only_on(
    backend: &dyn VcsBackend,
    path: &Path,
    branch: &str,
    target: &str,
    also: &[&str],
) -> Result<usize> {
    backend.commits_only_on(path, branch, target, also)
}
