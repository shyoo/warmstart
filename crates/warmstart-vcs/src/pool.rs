use std::{
    ffi::OsStr,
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
    slot_subdir: Option<String>,
}

impl<'a> WorktreePool<'a> {
    pub fn new(backend: &'a dyn VcsBackend, root: &Path, directory: &Path) -> Result<Self> {
        Ok(Self {
            backend,
            root: fs::canonicalize(root)?,
            directory: std::path::absolute(directory)?,
            slot_subdir: None,
        })
    }

    /// Configure an optional container child subdirectory (e.g. `Some("ws")` for LoomFS Mode B)
    /// so pool slots live at `<pool_dir>/ws<N>/<subdir>` instead of `<pool_dir>/ws<N>`.
    pub fn with_slot_subdir(mut self, slot_subdir: Option<&str>) -> Self {
        self.slot_subdir = slot_subdir
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        self
    }

    /// Parse the 1-based numeric index from a pool slot path named `ws<N>`.
    pub fn slot_index(path: &Path) -> Option<usize> {
        Self::slot_index_in(path, None)
    }

    /// Parse the 1-based numeric index from a pool slot path, honoring an optional container
    /// child subdirectory (e.g. `<pool_dir>/ws<N>/ws` when `slot_subdir` is `Some("ws")`).
    pub fn slot_index_in(path: &Path, slot_subdir: Option<&str>) -> Option<usize> {
        let slot_dir = match slot_subdir.map(str::trim).filter(|s| !s.is_empty()) {
            Some(sub) => {
                if path.file_name()? != OsStr::new(sub) {
                    return None;
                }
                path.parent()?
            }
            None => path,
        };
        let name = slot_dir.file_name()?.to_str()?;
        let digits = name.strip_prefix("ws")?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse::<usize>().ok().filter(|&n| n >= 1)
    }

    /// Parse the 1-based numeric index using this pool's configured `slot_subdir`.
    pub fn slot_index_for(&self, path: &Path) -> Option<usize> {
        Self::slot_index_in(path, self.slot_subdir.as_deref())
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
                        let matches_name = match self.slot_subdir.as_deref() {
                            Some(sub) => {
                                entry.path.file_name().is_some_and(|n| n == OsStr::new(sub))
                                    && entry
                                        .path
                                        .parent()
                                        .and_then(|p| p.file_name())
                                        .is_some_and(|n| n == slot_name.as_str())
                            }
                            None => entry
                                .path
                                .file_name()
                                .is_some_and(|n| n == slot_name.as_str()),
                        };
                        let same_slot = same_path(&entry.path, &slot) || matches_name;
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
        let container = self.directory.join(format!("ws{index}"));
        match self.slot_subdir.as_deref() {
            Some(sub) => container.join(sub),
            None => container,
        }
    }

    fn require_member(&self, path: &Path, entries: &[WorkspaceEntry]) -> Result<PathBuf> {
        let real = fs::canonicalize(path)?;
        if same_path(&real, &self.root) {
            return Err(VcsError::Message(
                "the project checkout cannot be used as a pool slot".into(),
            ));
        }
        let directory = fs::canonicalize(&self.directory)?;
        let in_pool = match self.slot_subdir.as_deref() {
            Some(sub) => {
                path.file_name().is_some_and(|name| name == OsStr::new(sub))
                    && path
                        .parent()
                        .and_then(|parent| parent.file_name())
                        .is_some_and(|name| same_path(directory.join(name).join(sub), &real))
            }
            None => path
                .file_name()
                .is_some_and(|name| same_path(directory.join(name), &real)),
        };
        if in_pool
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

    struct FakeBackend;

    impl VcsBackend for FakeBackend {
        fn resolve_revision(&self, _root: &Path, rev: &str) -> Result<String> {
            Ok(rev.to_string())
        }
        fn add_workspace(&self, _root: &Path, path: &Path, _base: &str) -> Result<()> {
            fs::create_dir_all(path)?;
            Ok(())
        }
        fn list_workspaces(&self, _root: &Path) -> Result<Vec<WorkspaceEntry>> {
            Ok(Vec::new())
        }
        fn current_branch(&self, _path: &Path) -> Result<Option<String>> {
            Ok(None)
        }
        fn changes(&self, _path: &Path) -> Result<crate::WorkspaceChanges> {
            Ok(crate::WorkspaceChanges::default())
        }
        fn branch_exists(&self, _root: &Path, _branch: &str) -> Result<bool> {
            Ok(false)
        }
        fn create_branch(&self, _root: &Path, _branch: &str, _base: &str) -> Result<()> {
            Ok(())
        }
        fn switch_branch(&self, _path: &Path, _branch: &str, _create_from: Option<&str>) -> Result<()> {
            Ok(())
        }
        fn catch_up_empty_branch(&self, _path: &Path, _branch: &str, _base: &str) -> Result<()> {
            Ok(())
        }
        fn detach_workspace(&self, _path: &Path, _base: &str) -> Result<()> {
            Ok(())
        }
        fn rescue_dirty(&self, _path: &Path, _destination: &str) -> Result<Option<Rescue>> {
            Ok(None)
        }
        fn landed_ref(&self, _path: &Path, target: &str) -> Result<String> {
            Ok(target.to_string())
        }
        fn commits_only_on(
            &self,
            _path: &Path,
            _branch: &str,
            _target: &str,
            _also: &[&str],
        ) -> Result<usize> {
            Ok(0)
        }
    }

    #[test]
    fn slot_index_handles_default_and_container_subdir() {
        assert_eq!(WorktreePool::slot_index(Path::new("/pool/ws1")), Some(1));
        assert_eq!(WorktreePool::slot_index(Path::new("/pool/ws12")), Some(12));
        assert_eq!(WorktreePool::slot_index(Path::new("/pool/ws0")), None);
        assert_eq!(WorktreePool::slot_index(Path::new("/pool/ws1/ws")), None);

        assert_eq!(
            WorktreePool::slot_index_in(Path::new("/pool/ws1/ws"), Some("ws")),
            Some(1)
        );
        assert_eq!(
            WorktreePool::slot_index_in(Path::new("/pool/ws12/ws"), Some("ws")),
            Some(12)
        );
        assert_eq!(
            WorktreePool::slot_index_in(Path::new("/pool/ws1/other"), Some("ws")),
            None
        );
        assert_eq!(
            WorktreePool::slot_index_in(Path::new("/pool/ws1"), Some("ws")),
            None
        );
    }

    #[test]
    fn require_member_validates_container_subdir_layout() {
        let base = std::env::temp_dir().join(format!(
            "warmstart-pool-subdir-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("repo");
        let pool_dir = base.join("pool");
        let slot_ws = pool_dir.join("ws1").join("ws");
        let wrong_child = pool_dir.join("ws1").join("other");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&slot_ws).unwrap();
        fs::create_dir_all(&wrong_child).unwrap();

        let backend = FakeBackend;
        let pool = WorktreePool::new(&backend, &root, &pool_dir)
            .unwrap()
            .with_slot_subdir(Some("ws"));
        assert_eq!(pool.slot(1), slot_ws);
        assert_eq!(pool.slot_index_for(&slot_ws), Some(1));

        let entries = vec![WorkspaceEntry {
            path: slot_ws.clone(),
            branch: None,
        }];
        assert!(pool.require_member(&slot_ws, &entries).is_ok());
        assert!(pool.require_member(&wrong_child, &entries).is_err());
        assert!(pool.require_member(&pool_dir.join("ws1"), &entries).is_err());

        // Default pool (no slot_subdir) rejects `<pool_dir>/ws1/ws`.
        let default_pool = WorktreePool::new(&backend, &root, &pool_dir).unwrap();
        assert!(default_pool.require_member(&slot_ws, &entries).is_err());

        let _ = fs::remove_dir_all(&base);
    }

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
