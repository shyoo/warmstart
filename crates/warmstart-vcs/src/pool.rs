use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use warmstart_os::fspath::same_path;

use crate::{Rescue, Result, VcsBackend, VcsError, WorkspaceEntry};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceMode {
    Worktree,
    Trunk,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceModeSource {
    Task,
    Project,
    Default,
}

/// Resolve task override, project preference, then worktree. `None` represents inheritance.
/// Projects without VCS use the project directory as their one pool member.
pub fn resolve_workspace_mode(
    uses_branches: bool,
    task: Option<WorkspaceMode>,
    project: Option<WorkspaceMode>,
) -> (WorkspaceMode, WorkspaceModeSource) {
    if uses_branches {
        if let Some(mode) = task {
            return (mode, WorkspaceModeSource::Task);
        }
        if let Some(mode) = project {
            return (mode, WorkspaceModeSource::Project);
        }
    }
    (WorkspaceMode::Worktree, WorkspaceModeSource::Default)
}

const MAX_SKIPPED_SLOTS: usize = 32;

/// The filesystem side of a pool. Hold an exclusive slot lease for prepare and park, and
/// serialize reconciliation per project. The scheduler owns those leases and trunk admission.
pub struct WorktreePool<'a> {
    backend: &'a dyn VcsBackend,
    root: PathBuf,
    directory: PathBuf,
}

impl<'a> WorktreePool<'a> {
    pub fn new(backend: &'a dyn VcsBackend, root: &Path, directory: &Path) -> Result<Self> {
        Ok(Self {
            backend,
            root: fs::canonicalize(root)?,
            directory: std::path::absolute(directory)?,
        })
    }

    /// Parse the 1-based numeric index from a pool slot path named `ws<N>`.
    pub fn slot_index(path: &Path) -> Option<usize> {
        let name = path.file_name()?.to_str()?;
        let digits = name.strip_prefix("ws")?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse::<usize>().ok().filter(|&n| n >= 1)
    }

    /// Ensure `size` usable `wsN` slots exist. Existing slots are reused, including slots with work.
    /// Empty unregistered slot directories are recovered; non-empty unregistered or corrupted
    /// directories are left untouched and skipped in favor of higher slot indices.
    /// Slots beyond the requested capacity stay on disk and can be parked once their leases end.
    pub fn ensure(&mut self, size: usize, base: &str) -> Result<Vec<PathBuf>> {
        if size == 0 {
            return Ok(Vec::new());
        }
        let base = self.backend.resolve_revision(&self.root, base)?;
        let mut entries = self.backend.list_workspaces(&self.root)?;
        fs::create_dir_all(&self.directory)?;
        let mut usable = Vec::with_capacity(size);
        let mut first_blocked: Option<String> = None;
        let max_index = size.saturating_add(MAX_SKIPPED_SLOTS);
        for index in 1..=max_index {
            if usable.len() >= size {
                break;
            }
            let slot = self.slot(index);
            match fs::symlink_metadata(&slot) {
                Ok(meta) => {
                    if fs::canonicalize(&slot).is_ok_and(|real| same_path(&real, &self.root)) {
                        return Err(VcsError::Message(
                            "the project checkout cannot be used as a pool slot".into(),
                        ));
                    }
                    if self.require_member(&slot, &entries).is_ok() {
                        usable.push(slot);
                        continue;
                    }
                    let is_empty_dir = !meta.file_type().is_symlink()
                        && meta.is_dir()
                        && match fs::read_dir(&slot) {
                            Ok(mut rd) => rd.next().is_none(),
                            Err(_) => false,
                        };
                    if is_empty_dir && fs::remove_dir(&slot).is_ok() {
                        let _ = self.backend.prune_stale_workspace(&self.root, &slot);
                        self.backend.add_workspace(&self.root, &slot, &base)?;
                        entries = self.backend.list_workspaces(&self.root)?;
                        usable.push(slot);
                        continue;
                    }
                    if first_blocked.is_none() {
                        first_blocked = Some(format!(
                            "{} is not a registered pool workspace",
                            slot.display()
                        ));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    let slot_name = format!("ws{index}");
                    let has_stale_entry = entries.iter().any(|entry| {
                        let same_slot = same_path(&entry.path, &slot)
                            || entry
                                .path
                                .file_name()
                                .is_some_and(|n| n == slot_name.as_str());
                        same_slot && !entry.path.exists()
                    });
                    if has_stale_entry {
                        let _ = self.backend.prune_stale_workspace(&self.root, &slot);
                    }
                    self.backend.add_workspace(&self.root, &slot, &base)?;
                    usable.push(slot);
                }
                Err(err) => return Err(err.into()),
            }
        }
        if usable.len() < size {
            return Err(VcsError::Message(first_blocked.unwrap_or_else(|| {
                format!(
                    "could not allocate {size} usable workspace slot(s) in {}",
                    self.directory.display()
                )
            })));
        }
        Ok(usable)
    }

    /// Preserve the previous occupant, then switch to the task branch or create it from `base`.
    /// A different holder must be released and parked by its owner before retrying.
    pub fn prepare(&mut self, index: usize, branch: &str, base: &str) -> Result<Option<Rescue>> {
        let entries = self.backend.list_workspaces(&self.root)?;
        let slot = self.slot(index);
        let slot_real = self.require_member(&slot, &entries)?;
        for holder in entries
            .iter()
            .filter(|entry| entry.branch.as_deref() == Some(branch))
        {
            if !same_path(fs::canonicalize(&holder.path)?, &slot_real) {
                return Err(VcsError::Message(format!(
                    "{branch} is already held by {}",
                    holder.path.display()
                )));
            }
        }
        let base = self.backend.resolve_revision(&self.root, base)?;
        let exists = self.backend.branch_exists(&self.root, branch)?;
        let rescue = self.backend.rescue_dirty(&slot, branch)?;
        self.backend
            .switch_branch(&slot, branch, (!exists).then_some(base.as_str()))?;
        if exists {
            self.backend.catch_up_empty_branch(&slot, branch, &base)?;
        }
        Ok(rescue)
    }

    /// Preserve edits and release the task branch. Any error leaves the slot out of circulation
    /// until the caller retries successfully or the operator resolves the blocking state.
    pub fn park(&mut self, index: usize, base: &str) -> Result<Option<Rescue>> {
        let slot = self.slot(index);
        self.require_member(&slot, &self.backend.list_workspaces(&self.root)?)?;
        let sha = self.backend.resolve_revision(&self.root, base)?;
        let rescue = self.backend.rescue_dirty(&slot, base)?;
        self.backend.detach_workspace(&slot, &sha)?;
        Ok(rescue)
    }

    fn slot(&self, index: usize) -> PathBuf {
        self.directory.join(format!("ws{index}"))
    }

    fn require_member(&self, path: &Path, entries: &[WorkspaceEntry]) -> Result<PathBuf> {
        let real = fs::canonicalize(path)?;
        if same_path(&real, &self.root) {
            return Err(VcsError::Message(
                "the project checkout cannot be used as a pool slot".into(),
            ));
        }
        let directory = fs::canonicalize(&self.directory)?;
        if path
            .file_name()
            .is_some_and(|name| same_path(directory.join(name), &real))
            && entries.iter().any(|entry| {
                // A stale entry cannot establish membership.
                fs::canonicalize(&entry.path).is_ok_and(|registered| same_path(registered, &real))
            })
            && self.backend.is_valid_workspace(&real)
        {
            return Ok(real);
        }
        Err(VcsError::Message(format!(
            "{} is not a registered pool workspace",
            path.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_mode_prefers_task_then_project() {
        use WorkspaceMode::{Trunk, Worktree};
        use WorkspaceModeSource::{Default, Project, Task};
        assert_eq!(
            resolve_workspace_mode(true, Some(Trunk), Some(Worktree)),
            (Trunk, Task)
        );
        assert_eq!(
            resolve_workspace_mode(true, Some(Worktree), Some(Trunk)),
            (Worktree, Task)
        );
        assert_eq!(
            resolve_workspace_mode(true, None, Some(Trunk)),
            (Trunk, Project)
        );
        assert_eq!(
            resolve_workspace_mode(true, None, Some(Worktree)),
            (Worktree, Project)
        );
        assert_eq!(
            resolve_workspace_mode(true, None, None),
            (Worktree, Default)
        );
        assert_eq!(
            resolve_workspace_mode(false, Some(Trunk), Some(Trunk)),
            (Worktree, Default)
        );
    }
}
