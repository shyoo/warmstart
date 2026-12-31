//! Stall detection built on `warmstart_os::stall`.
//!
//! Mirrors `src/daemon/stall.ts`:
//! - Never subtracts raw tree totals; uses `tree_cpu_gain` and `tree_process_turnover`.
//! - Never kills any process or mutates task state; only reports verdicts.
//! - Excuses silence during an in-flight compaction inside its grace window.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use warmstart_os::stall::{
    looks_stuck, sample_process_tree, stall_confirmed, tree_cpu_gain, tree_process_turnover,
    TreeSample, MIN_SAMPLE_GAP_MS, STALL_CONFIRM_AFTER_MS,
};

/// Verdict produced by evaluating a process-tree sample.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StallVerdict {
    Working { cpu_gain_ms: u64, turnover: bool },
    InsufficientHistory,
    ExcusedCompaction,
    SuspectedStall { cpu_gain_ms: u64, gap_ms: i64 },
    ConfirmedStall { cpu_gain_ms: u64, gap_ms: i64 },
    Unmeasurable,
}

#[derive(Debug, Default)]
struct SessionStallState {
    baseline: Option<TreeSample>,
    reported: Option<TreeSample>,
}

/// Thread-safe per-session stall detector wrapping `warmstart_os::stall`.
#[derive(Debug, Default)]
pub struct StallDetector {
    sessions: Mutex<BTreeMap<String, SessionStallState>>,
}

impl StallDetector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Evaluate a caller-supplied `TreeSample` against prior baseline/reported samples.
    pub fn record_sample(
        &self,
        session_id: &str,
        sample: TreeSample,
        compaction_in_flight: bool,
        min_gap_ms: Option<i64>,
        confirm_after_ms: Option<i64>,
        min_cpu_ms: Option<u64>,
    ) -> StallVerdict {
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let state = map.entry(session_id.to_string()).or_default();

        if compaction_in_flight {
            state.baseline = Some(sample);
            state.reported = None;
            return StallVerdict::ExcusedCompaction;
        }

        // First observation establishes a baseline and never accuses.
        let Some(prev) = state.baseline.clone() else {
            state.baseline = Some(sample);
            return StallVerdict::InsufficientHistory;
        };

        let gap_ms = sample.at_ms.saturating_sub(prev.at_ms);
        let required_gap = min_gap_ms.unwrap_or(MIN_SAMPLE_GAP_MS);
        if gap_ms < required_gap {
            return StallVerdict::InsufficientHistory;
        }

        let gain = tree_cpu_gain(&prev, &sample);
        let turnover = tree_process_turnover(&prev, &sample);

        // If a stall was already reported, compare against the *reported* sample (never newest).
        if let Some(reported) = state.reported.clone() {
            let confirm_gap = sample.at_ms.saturating_sub(reported.at_ms);
            if confirm_gap < required_gap {
                return StallVerdict::SuspectedStall {
                    cpu_gain_ms: tree_cpu_gain(&reported, &sample),
                    gap_ms: confirm_gap,
                };
            }
            let reported_turnover = tree_process_turnover(&reported, &sample);
            if reported_turnover
                || !looks_stuck(Some(&reported), &sample, Some(required_gap), min_cpu_ms)
            {
                state.reported = None;
                state.baseline = Some(sample);
                return StallVerdict::Working {
                    cpu_gain_ms: gain,
                    turnover: reported_turnover,
                };
            }
            if stall_confirmed(&reported, &sample, confirm_after_ms, min_cpu_ms) {
                return StallVerdict::ConfirmedStall {
                    cpu_gain_ms: tree_cpu_gain(&reported, &sample),
                    gap_ms: confirm_gap,
                };
            }
            return StallVerdict::SuspectedStall {
                cpu_gain_ms: tree_cpu_gain(&reported, &sample),
                gap_ms: confirm_gap,
            };
        }

        if looks_stuck(Some(&prev), &sample, Some(required_gap), min_cpu_ms) {
            state.reported = Some(sample);
            return StallVerdict::SuspectedStall {
                cpu_gain_ms: gain,
                gap_ms,
            };
        }

        state.baseline = Some(sample);
        StallVerdict::Working {
            cpu_gain_ms: gain,
            turnover,
        }
    }

    /// Take a live process-tree snapshot via `warmstart_os::stall::sample_process_tree`.
    ///
    /// Returns `StallVerdict::Unmeasurable` if the OS process table cannot be read (never treats
    /// unreadable telemetry as evidence of a stall).
    pub fn sample_live(
        &self,
        session_id: &str,
        root_pid: u32,
        compaction_in_flight: bool,
    ) -> StallVerdict {
        let Some(sample) = sample_process_tree(root_pid) else {
            return StallVerdict::Unmeasurable;
        };
        self.record_sample(
            session_id,
            sample,
            compaction_in_flight,
            Some(MIN_SAMPLE_GAP_MS),
            Some(STALL_CONFIRM_AFTER_MS),
            None,
        )
    }

    pub fn forget(&self, session_id: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use warmstart_os::stall::ProcessSample;

    fn snap(at_ms: i64, procs: Vec<(u32, u32, u64)>) -> TreeSample {
        TreeSample::from_processes(
            at_ms,
            1,
            procs
                .into_iter()
                .map(|(pid, ppid, cpu_ms)| ProcessSample {
                    pid,
                    ppid,
                    name: format!("p{pid}"),
                    command: None,
                    cpu_ms,
                })
                .collect(),
        )
    }

    #[test]
    fn distinguishes_working_turnover_compaction_and_confirmed_stall() {
        let det = StallDetector::new();

        // First sample -> baseline only.
        assert_eq!(
            det.record_sample("s1", snap(0, vec![(1, 0, 10_000), (2, 1, 2_000)]), false, None, None, None),
            StallVerdict::InsufficientHistory
        );

        // Compaction in flight excuses silence.
        assert_eq!(
            det.record_sample("s1", snap(60_000, vec![(1, 0, 10_050), (2, 1, 2_050)]), true, None, None, None),
            StallVerdict::ExcusedCompaction
        );

        // Child replacement (turnover) is Working even when raw total dropped.
        assert!(matches!(
            det.record_sample("s1", snap(120_000, vec![(1, 0, 10_200), (3, 1, 500)]), false, None, None, None),
            StallVerdict::Working { turnover: true, .. }
        ));

        // Flat CPU for 60s -> SuspectedStall.
        assert!(matches!(
            det.record_sample("s1", snap(180_000, vec![(1, 0, 10_300), (3, 1, 600)]), false, None, None, None),
            StallVerdict::SuspectedStall { .. }
        ));

        // Still flat 12m after reported sample -> ConfirmedStall.
        assert!(matches!(
            det.record_sample(
                "s1",
                snap(180_000 + STALL_CONFIRM_AFTER_MS, vec![(1, 0, 11_000), (3, 1, 1_300)]),
                false,
                None,
                None,
                None
            ),
            StallVerdict::ConfirmedStall { .. }
        ));
    }

    #[test]
    fn early_sample_after_reported_does_not_reset_stall_confirmation() {
        let det = StallDetector::new();

        assert_eq!(
            det.record_sample("s1", snap(0, vec![(1, 0, 10_000)]), false, None, None, None),
            StallVerdict::InsufficientHistory
        );
        assert!(matches!(
            det.record_sample("s1", snap(60_000, vec![(1, 0, 10_100)]), false, None, None, None),
            StallVerdict::SuspectedStall { .. }
        ));
        // Sampling jitter finishes 10ms early relative to `reported.at_ms` — must NOT reset.
        assert!(matches!(
            det.record_sample("s1", snap(119_990, vec![(1, 0, 10_200)]), false, None, None, None),
            StallVerdict::SuspectedStall { .. }
        ));
        assert!(matches!(
            det.record_sample(
                "s1",
                snap(60_000 + STALL_CONFIRM_AFTER_MS, vec![(1, 0, 10_500)]),
                false,
                None,
                None,
                None,
            ),
            StallVerdict::ConfirmedStall { .. }
        ));
    }

    #[test]
    fn live_sample_on_self_pid_never_panics() {
        let det = StallDetector::new();
        let v = det.sample_live("self", std::process::id(), false);
        let expected = if cfg!(any(windows, target_os = "linux")) {
            StallVerdict::InsufficientHistory
        } else {
            StallVerdict::Unmeasurable
        };
        assert_eq!(v, expected);
    }
}
