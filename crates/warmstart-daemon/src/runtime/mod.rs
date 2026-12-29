//! Wave 8 live execution runtime modules (`prompt_dispatch`, `turn_handler`, `watchdogs`,
//! and `auto_land`) plus shared in-memory [`RuntimeTracker`] coordination state.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use warmstart_os::{canonical_path, same_path};

fn normalize_lease_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .map(canonical_path)
        .unwrap_or_else(|_| canonical_path(path))
}

pub mod auto_land;
pub mod controller;
pub mod debate;
pub mod delegation;
pub mod epoch;
pub mod helpers;
pub mod prompt_dispatch;
pub mod quota_poller;
pub mod review_runner;
pub mod subtask_brief;
pub mod transcript_tailer;
pub mod turn_handler;
pub mod watchdogs;

/// Active graceful Epoch Brief wrap-up waiting for a reply (or timeout fallback).
#[derive(Debug, Clone)]
pub struct PendingEpochWrapup {
    pub task_id: String,
    pub closing_epoch_id: String,
    pub closing_epoch_num: i64,
    pub trigger: String,
    pub trigger_context_tokens: Option<i64>,
    pub threshold_tokens: Option<u64>,
    pub instructions: String,
    pub workspace_path: PathBuf,
    pub requested_at: i64,
    pub requeue_after_rollout: bool,
    pub is_dedicated_wrapup_session: bool,
    pub original_session_id: String,
}

#[derive(Default)]
struct TrackerInner {
    /// Active trunk leases: `project_id -> task_id`.
    trunk_leases: HashMap<String, String>,
    /// Active per-project landing locks: `project_id -> task_id`.
    project_landings: HashMap<String, String>,
    /// Tasks with an active or queued landing (exempt from false stall confirmations, t1663).
    landing_tasks: HashSet<String>,
    /// Tasks whose active turn is being paused to deliver a reply and resume the conversation.
    restarting_for_reply: HashSet<String>,
    /// Active pool-worktree leases: `(workspace_path, holder)` matched via `same_path`.
    workspace_leases: Vec<(PathBuf, String)>,
    /// Pending graceful Epoch Brief wrap-ups keyed by the `session_id` executing the wrap-up.
    pending_epoch_wrapups: HashMap<String, PendingEpochWrapup>,
    /// Active controller chat stream listeners keyed by `session_id`.
    active_chat_listeners: HashSet<String>,
    /// Per-project locks serializing `WorktreePool::ensure` calls so concurrent dispatches or
    /// `project.setPolicy` never race inside `jj workspace add` / `git worktree add`.
    pool_locks: HashMap<String, Arc<Mutex<()>>>,
}

/// RAII guard releasing a [`RuntimeTracker`] workspace lease on drop.
pub struct WorkspaceLeaseGuard {
    tracker: RuntimeTracker,
    path: PathBuf,
    holder: String,
    active: bool,
}

impl WorkspaceLeaseGuard {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn release(&mut self) {
        if self.active {
            self.active = false;
            self.tracker.release_workspace(&self.path, &self.holder);
        }
    }
}

impl Drop for WorkspaceLeaseGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Thread-safe coordinator for per-project trunk leases and active-landing flags.
#[derive(Clone, Default)]
pub struct RuntimeTracker {
    inner: Arc<Mutex<TrackerInner>>,
    scheduler_tick_lock: Arc<Mutex<()>>,
}

impl RuntimeTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the per-project mutex that serializes `WorktreePool::ensure`.
    pub fn project_pool_lock(&self, project_id: &str) -> Arc<Mutex<()>> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner
            .pool_locks
            .entry(project_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Return the process-wide mutex that serializes scheduler ticks.
    pub fn scheduler_tick_lock(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.scheduler_tick_lock)
    }

    /// Acquire the trunk lease for `project_id` on behalf of `task_id`.
    ///
    /// Re-entrant for the current holder. Returns `Err(holder_task_id)` when contended so callers
    /// can hold rather than fail the waiting task.
    pub fn try_acquire_trunk(&self, project_id: &str, task_id: &str) -> Result<(), String> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(holder) = inner.trunk_leases.get(project_id) {
            if holder == task_id {
                return Ok(());
            }
            return Err(holder.clone());
        }
        inner
            .trunk_leases
            .insert(project_id.to_string(), task_id.to_string());
        Ok(())
    }

    /// Release the trunk lease for `project_id` only if currently held by `task_id`.
    pub fn release_trunk(&self, project_id: &str, task_id: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner
            .trunk_leases
            .get(project_id)
            .is_some_and(|holder| holder == task_id)
        {
            inner.trunk_leases.remove(project_id);
        }
    }

    /// Release every trunk lease currently held by `task_id`.
    pub fn release_all_trunks_for_task(&self, task_id: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.trunk_leases.retain(|_, holder| holder != task_id);
    }

    /// Return the task id currently holding the trunk lease for `project_id`, if any.
    pub fn trunk_holder(&self, project_id: &str) -> Option<String> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.trunk_leases.get(project_id).cloned()
    }

    /// Mark `task_id` as currently landing (exempt from stall watchdog).
    pub fn mark_landing(&self, task_id: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.landing_tasks.insert(task_id.to_string());
    }

    /// Atomically mark `task_id` as landing if it is not already marked.
    /// Returns `true` when the caller acquired the landing slot.
    pub fn try_mark_landing(&self, task_id: &str) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.landing_tasks.insert(task_id.to_string())
    }

    /// Clear the landing mark for `task_id`.
    pub fn clear_landing(&self, task_id: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.landing_tasks.remove(task_id);
    }

    /// Return `true` when `task_id` is currently marked as landing.
    pub fn is_task_landing(&self, task_id: &str) -> bool {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.landing_tasks.contains(task_id)
    }

    /// Return the task id currently holding the per-project landing lock for `project_id`, if any.
    pub fn project_landing_holder(&self, project_id: &str) -> Option<String> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.project_landings.get(project_id).cloned()
    }

    /// Atomically acquire the per-project landing lock (and optionally the trunk lease) and mark
    /// `task_id` as actively landing.
    ///
    /// Returns `Ok(true)` when newly claimed, `Ok(false)` when `task_id` already holds this
    /// project landing lock (re-entrant), or `Err(holder_task_id)` when another task owns either
    /// the project landing lock or (when `acquire_trunk` is true) the project trunk lease.
    pub fn try_begin_project_landing(
        &self,
        project_id: &str,
        task_id: &str,
        acquire_trunk: bool,
    ) -> Result<bool, String> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let already_held = inner
            .project_landings
            .get(project_id)
            .is_some_and(|holder| holder == task_id);
        if let Some(holder) = inner.project_landings.get(project_id) {
            if holder != task_id {
                return Err(holder.clone());
            }
        }
        if acquire_trunk {
            if let Some(holder) = inner.trunk_leases.get(project_id) {
                if holder != task_id {
                    return Err(holder.clone());
                }
            }
        }
        inner
            .project_landings
            .insert(project_id.to_string(), task_id.to_string());
        if acquire_trunk {
            inner
                .trunk_leases
                .insert(project_id.to_string(), task_id.to_string());
        }
        let inserted_flag = inner.landing_tasks.insert(task_id.to_string());
        Ok(!already_held || inserted_flag)
    }

    /// Release the per-project landing lock (and optionally trunk lease) and clear the active
    /// landing flag for `task_id`.
    pub fn end_project_landing(&self, project_id: &str, task_id: &str, release_trunk: bool) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.landing_tasks.remove(task_id);
        if inner
            .project_landings
            .get(project_id)
            .is_some_and(|holder| holder == task_id)
        {
            inner.project_landings.remove(project_id);
        }
        if release_trunk
            && inner
                .trunk_leases
                .get(project_id)
                .is_some_and(|holder| holder == task_id)
        {
            inner.trunk_leases.remove(project_id);
        }
    }

    /// Atomically mark `task_id` as restarting to deliver a mid-turn reply.
    /// Returns `true` if this call claimed the flag, `false` if already set.
    pub fn mark_restarting_for_reply(&self, task_id: &str) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.restarting_for_reply.insert(task_id.to_string())
    }

    /// Return `true` when `task_id` is currently restarting to deliver a mid-turn reply.
    pub fn is_restarting_for_reply(&self, task_id: &str) -> bool {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.restarting_for_reply.contains(task_id)
    }

    /// Remove and return whether `task_id` was marked as restarting for a reply.
    pub fn take_restarting_for_reply(&self, task_id: &str) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.restarting_for_reply.remove(task_id)
    }

    /// Acquire an exclusive lease on `path` for `holder` using canonical `same_path` matching.
    ///
    /// Resolves existing paths via `std::fs::canonicalize` first so Windows 8.3 short aliases
    /// (e.g. `SUNGHW~1`) match long paths returned by `git worktree list`.
    /// Re-entrant for the current holder. Returns `Err(holder)` when leased by another holder.
    pub fn try_acquire_workspace(&self, path: &Path, holder: &str) -> Result<(), String> {
        let key = normalize_lease_path(path);
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((_, existing_holder)) = inner
            .workspace_leases
            .iter()
            .find(|(p, _)| same_path(p, &key))
        {
            if existing_holder == holder {
                return Ok(());
            }
            return Err(existing_holder.clone());
        }
        inner.workspace_leases.push((key, holder.to_string()));
        Ok(())
    }

    /// Release the lease on `path` only if currently held by `holder`.
    pub fn release_workspace(&self, path: &Path, holder: &str) {
        let key = normalize_lease_path(path);
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner
            .workspace_leases
            .retain(|(p, h)| !(same_path(p, &key) && h == holder));
    }

    /// Return the holder currently leasing `path`, if any.
    pub fn workspace_holder(&self, path: &Path) -> Option<String> {
        let key = normalize_lease_path(path);
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner
            .workspace_leases
            .iter()
            .find(|(p, _)| same_path(p, &key))
            .map(|(_, h)| h.clone())
    }

    /// Return `true` when `path` is currently leased by any holder.
    pub fn is_workspace_leased(&self, path: &Path) -> bool {
        self.workspace_holder(path).is_some()
    }

    /// Acquire a workspace lease and return an RAII guard that releases it on drop.
    pub fn try_acquire_workspace_guard(
        &self,
        path: PathBuf,
        holder: impl Into<String>,
    ) -> Result<WorkspaceLeaseGuard, String> {
        let holder = holder.into();
        self.try_acquire_workspace(&path, &holder)?;
        Ok(WorkspaceLeaseGuard {
            tracker: self.clone(),
            path,
            holder,
            active: true,
        })
    }

    /// Return `true` when `session_id` has a pending graceful Epoch Brief wrap-up.
    pub fn has_pending_epoch_wrapup(&self, session_id: &str) -> bool {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.pending_epoch_wrapups.contains_key(session_id)
    }

    /// Record a pending graceful Epoch Brief wrap-up on `session_id`.
    /// Returns `false` if a wrap-up is already pending for this task or session.
    pub fn begin_epoch_wrapup(&self, session_id: String, wrapup: PendingEpochWrapup) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.pending_epoch_wrapups.contains_key(&session_id)
            || inner
                .pending_epoch_wrapups
                .values()
                .any(|w| w.task_id == wrapup.task_id)
        {
            return false;
        }
        inner.pending_epoch_wrapups.insert(session_id, wrapup);
        true
    }

    /// Return a cloned pending Epoch wrap-up for `session_id`, if any.
    pub fn get_epoch_wrapup(&self, session_id: &str) -> Option<PendingEpochWrapup> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.pending_epoch_wrapups.get(session_id).cloned()
    }

    /// Remove and return the pending Epoch wrap-up for `session_id`, if any.
    pub fn take_epoch_wrapup(&self, session_id: &str) -> Option<PendingEpochWrapup> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.pending_epoch_wrapups.remove(session_id)
    }

    /// Return `true` when `task_id` currently has a graceful Epoch wrap-up in flight.
    pub fn has_pending_epoch_wrapup_for_task(&self, task_id: &str) -> bool {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner
            .pending_epoch_wrapups
            .values()
            .any(|w| w.task_id == task_id)
    }

    /// Register a stream listener for a controller chat session. Returns `false` if one already exists.
    pub fn register_chat_listener(&self, session_id: &str) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.active_chat_listeners.insert(session_id.to_string())
    }

    /// Remove the registered stream listener for a controller chat session.
    pub fn unregister_chat_listener(&self, session_id: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.active_chat_listeners.remove(session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::RuntimeTracker;

    #[test]
    fn trunk_lease_supports_reentrancy_contention_and_release() {
        let tracker = RuntimeTracker::new();
        assert_eq!(tracker.trunk_holder("proj-1"), None);

        assert!(tracker.try_acquire_trunk("proj-1", "task-a").is_ok());
        assert!(tracker.try_acquire_trunk("proj-1", "task-a").is_ok());
        assert_eq!(tracker.trunk_holder("proj-1").as_deref(), Some("task-a"));
        assert_eq!(
            tracker.try_acquire_trunk("proj-1", "task-b"),
            Err("task-a".to_string())
        );

        // Non-holder release is a no-op.
        tracker.release_trunk("proj-1", "task-b");
        assert_eq!(tracker.trunk_holder("proj-1").as_deref(), Some("task-a"));

        assert!(tracker.try_acquire_trunk("proj-2", "task-a").is_ok());
        tracker.release_all_trunks_for_task("task-a");
        assert_eq!(tracker.trunk_holder("proj-1"), None);
        assert_eq!(tracker.trunk_holder("proj-2"), None);
        assert!(tracker.try_acquire_trunk("proj-1", "task-b").is_ok());
    }

    #[test]
    fn landing_flags_track_active_landings() {
        let tracker = RuntimeTracker::new();
        assert!(!tracker.is_task_landing("task-1"));
        tracker.mark_landing("task-1");
        assert!(tracker.is_task_landing("task-1"));
        assert!(!tracker.is_task_landing("task-2"));
        tracker.clear_landing("task-1");
        assert!(!tracker.is_task_landing("task-1"));
    }
    #[test]
    fn workspace_lease_supports_reentrancy_contention_and_release() {
        use std::path::PathBuf;

        let tracker = RuntimeTracker::new();
        let ws1 = PathBuf::from(r"C:\Dev\warmstart_workspaces\ws1");
        let ws1_alt = if cfg!(windows) {
            PathBuf::from(r"c:/dev/warmstart_workspaces/ws1/")
        } else {
            ws1.clone()
        };
        let ws2 = PathBuf::from(r"C:\Dev\warmstart_workspaces\ws2");

        assert!(!tracker.is_workspace_leased(&ws1));
        assert_eq!(tracker.workspace_holder(&ws1), None);

        {
            let guard = tracker
                .try_acquire_workspace_guard(ws1.clone(), "land:t1")
                .expect("acquire ws1");
            assert!(tracker.is_workspace_leased(&ws1));
            assert!(tracker.is_workspace_leased(&ws1_alt));
            assert_eq!(tracker.workspace_holder(&ws1_alt).as_deref(), Some("land:t1"));

            // Re-entrant for same holder (even with alternate path representation).
            assert!(tracker.try_acquire_workspace(&ws1_alt, "land:t1").is_ok());

            // Contended for a different holder.
            assert_eq!(
                tracker.try_acquire_workspace(&ws1_alt, "dispatch:t2"),
                Err("land:t1".to_string())
            );

            // Non-holder release is a no-op.
            tracker.release_workspace(&ws1_alt, "dispatch:t2");
            assert_eq!(tracker.workspace_holder(&ws1).as_deref(), Some("land:t1"));

            // Different path is unaffected.
            assert!(tracker.try_acquire_workspace(&ws2, "dispatch:t2").is_ok());
            assert_eq!(guard.path(), ws1.as_path());
        }

        // Guard drop releases ws1 while leaving ws2 intact.
        assert!(!tracker.is_workspace_leased(&ws1));
        assert!(!tracker.is_workspace_leased(&ws1_alt));
        assert_eq!(tracker.workspace_holder(&ws2).as_deref(), Some("dispatch:t2"));

        assert!(tracker.try_acquire_workspace(&ws1, "dispatch:t2").is_ok());
        tracker.release_workspace(&ws1, "dispatch:t2");
        tracker.release_workspace(&ws2, "dispatch:t2");
        assert!(!tracker.is_workspace_leased(&ws1));
        assert!(!tracker.is_workspace_leased(&ws2));
    }

    #[test]
    fn project_landing_serializes_and_respects_trunk_lease() {
        let tracker = RuntimeTracker::new();
        assert_eq!(tracker.try_begin_project_landing("p1", "t1", true), Ok(true));
        assert!(tracker.is_task_landing("t1"));
        assert_eq!(tracker.project_landing_holder("p1").as_deref(), Some("t1"));
        assert_eq!(tracker.trunk_holder("p1").as_deref(), Some("t1"));

        // Re-entrant for the same holder reports Ok(false) so duplicate spawners stand down.
        assert_eq!(tracker.try_begin_project_landing("p1", "t1", true), Ok(false));

        // Contended for a second task even without trunk lease requirement.
        assert_eq!(
            tracker.try_begin_project_landing("p1", "t2", false),
            Err("t1".to_string())
        );
        assert!(!tracker.is_task_landing("t2"));

        // Non-holder release is a no-op.
        tracker.end_project_landing("p1", "t2", true);
        assert_eq!(tracker.project_landing_holder("p1").as_deref(), Some("t1"));
        assert!(tracker.is_task_landing("t1"));

        // Different project can land independently.
        assert_eq!(tracker.try_begin_project_landing("p2", "t3", false), Ok(true));
        assert_eq!(tracker.trunk_holder("p2"), None);
        tracker.end_project_landing("p2", "t3", false);

        // Release frees both landing lock and trunk lease.
        tracker.end_project_landing("p1", "t1", true);
        assert_eq!(tracker.project_landing_holder("p1"), None);
        assert_eq!(tracker.trunk_holder("p1"), None);
        assert!(!tracker.is_task_landing("t1"));

        // An active trunk task blocks a trunk-requiring landing.
        assert!(tracker.try_acquire_trunk("p1", "trunk-task").is_ok());
        assert_eq!(
            tracker.try_begin_project_landing("p1", "t2", true),
            Err("trunk-task".to_string())
        );
        assert!(!tracker.is_task_landing("t2"));
        assert_eq!(tracker.project_landing_holder("p1"), None);
    }
}
