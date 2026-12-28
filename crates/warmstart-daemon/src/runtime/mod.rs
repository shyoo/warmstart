//! Wave 8 live execution runtime modules (`prompt_dispatch`, `turn_handler`, `watchdogs`,
//! and `auto_land`) plus shared in-memory [`RuntimeTracker`] coordination state.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

pub mod auto_land;
pub mod helpers;
pub mod prompt_dispatch;
pub mod quota_poller;
pub mod transcript_tailer;
pub mod turn_handler;
pub mod watchdogs;

#[derive(Default)]
struct TrackerInner {
    /// Active trunk leases: `project_id -> task_id`.
    trunk_leases: HashMap<String, String>,
    /// Tasks with an active or queued landing (exempt from false stall confirmations, t1663).
    landing_tasks: HashSet<String>,
    /// Tasks whose active turn is being paused to deliver a reply and resume the conversation.
    restarting_for_reply: HashSet<String>,
}

/// Thread-safe coordinator for per-project trunk leases and active-landing flags.
#[derive(Clone, Default)]
pub struct RuntimeTracker {
    inner: Arc<Mutex<TrackerInner>>,
}

impl RuntimeTracker {
    pub fn new() -> Self {
        Self::default()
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
}
