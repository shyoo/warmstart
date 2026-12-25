//! Ask-with-evidence compaction anti-loop guard.
//!
//! Mirrors `moveOutcome` / `COMPACT_SETTLE_MS` / `MAX_MOVE_ATTEMPTS` in `src/daemon/cacheclock.ts`
//! and `COMPACTION_GRACE_MS` in `src/daemon/compaction.ts`:
//! - Record every ask together with the evidence that proves it landed.
//! - Re-read that evidence before deciding to act again.
//! - Hold silently inside the settle window; cap retries at `MAX_MOVE_ATTEMPTS` (`2`).

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Wait window before a compaction ask is considered ignored (measured max 161s + margin).
pub const COMPACT_SETTLE_MS: i64 = 4 * 60 * 1_000;

/// Wait window before a keepalive ask is considered ignored.
pub const KEEPALIVE_SETTLE_MS: i64 = 90 * 1_000;

/// Maximum time an unlanded compaction ask may excuse silence in stall detection.
pub const COMPACTION_GRACE_MS: i64 = 5 * 60 * 1_000;

/// Maximum consecutive attempts before giving up on a move that never lands.
pub const MAX_MOVE_ATTEMPTS: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockMoveKind {
    Compact,
    ReviveCompact,
    Keepalive,
}

impl ClockMoveKind {
    pub fn is_compaction(self) -> bool {
        matches!(self, Self::Compact | Self::ReviveCompact)
    }

    pub fn settle_ms(self) -> i64 {
        if self.is_compaction() {
            COMPACT_SETTLE_MS
        } else {
            KEEPALIVE_SETTLE_MS
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveOutcome {
    None,
    InFlight,
    Landed,
    Ignored,
}

/// Recorded outstanding ask along with the baseline state that proves whether it landed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingAsk {
    pub kind: ClockMoveKind,
    pub asked_at_ms: i64,
    pub attempts: u32,
    pub baseline_tokens_since_compact: u64,
}

/// Fresh session counters re-read before deciding to send another ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionEvidence {
    pub tokens_since_compact: u64,
    pub last_request_started_at_ms: Option<i64>,
}

/// Verdict returned by [`CompactionGuard::check_and_record_ask`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskDecision {
    Proceed { attempt: u32 },
    HoldInFlight { waited_ms: i64, settle_ms: i64 },
    GiveUp { attempts: u32, reason: String },
}

/// Thread-safe anti-loop guard keyed by `session_id`.
#[derive(Debug, Default)]
pub struct CompactionGuard {
    pending: Mutex<BTreeMap<String, PendingAsk>>,
}

impl CompactionGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Evaluate the current state of any pending ask for `session_id` against fresh `evidence`.
    pub fn evaluate_outcome(
        &self,
        session_id: &str,
        evidence: SessionEvidence,
        now_ms: i64,
    ) -> MoveOutcome {
        let guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ask) = guard.get(session_id) else {
            return MoveOutcome::None;
        };
        outcome_for_ask(ask, evidence, now_ms)
    }

    /// Re-read `evidence` for `session_id`, refuse loops, and record the ask when permitted.
    pub fn check_and_record_ask(
        &self,
        session_id: &str,
        kind: ClockMoveKind,
        evidence: SessionEvidence,
        now_ms: i64,
    ) -> AskDecision {
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(session_id).cloned() {
            match outcome_for_ask(&existing, evidence, now_ms) {
                MoveOutcome::Landed => {
                    guard.remove(session_id);
                }
                MoveOutcome::InFlight => {
                    let waited_ms = (now_ms - existing.asked_at_ms).max(0);
                    return AskDecision::HoldInFlight {
                        waited_ms,
                        settle_ms: existing.kind.settle_ms(),
                    };
                }
                MoveOutcome::Ignored => {
                    if existing.attempts >= MAX_MOVE_ATTEMPTS {
                        return AskDecision::GiveUp {
                            attempts: existing.attempts,
                            reason: format!(
                                "{:?} was asked {} times and never landed; refusing to loop",
                                existing.kind, existing.attempts
                            ),
                        };
                    }
                    let next_attempt = existing.attempts + 1;
                    guard.insert(
                        session_id.to_string(),
                        PendingAsk {
                            kind,
                            asked_at_ms: now_ms,
                            attempts: next_attempt,
                            baseline_tokens_since_compact: evidence.tokens_since_compact,
                        },
                    );
                    return AskDecision::Proceed {
                        attempt: next_attempt,
                    };
                }
                MoveOutcome::None => {}
            }
        }

        guard.insert(
            session_id.to_string(),
            PendingAsk {
                kind,
                asked_at_ms: now_ms,
                attempts: 1,
                baseline_tokens_since_compact: evidence.tokens_since_compact,
            },
        );
        AskDecision::Proceed { attempt: 1 }
    }

    /// Explicitly mark a compaction boundary as landed and clear any pending ask.
    pub fn note_compaction_landed(&self, session_id: &str) {
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(session_id);
    }

    /// True if an unlanded compaction ask is within `COMPACTION_GRACE_MS` (excuses stall silence).
    pub fn is_compaction_in_flight(
        &self,
        session_id: &str,
        evidence: SessionEvidence,
        now_ms: i64,
    ) -> bool {
        let guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ask) = guard.get(session_id) else {
            return false;
        };
        if !ask.kind.is_compaction() {
            return false;
        }
        if evidence.tokens_since_compact < ask.baseline_tokens_since_compact {
            return false;
        }
        now_ms.saturating_sub(ask.asked_at_ms) <= COMPACTION_GRACE_MS
    }

    pub fn pending(&self, session_id: &str) -> Option<PendingAsk> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
    }

    pub fn clear(&self, session_id: &str) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }
}

fn outcome_for_ask(ask: &PendingAsk, evidence: SessionEvidence, now_ms: i64) -> MoveOutcome {
    let landed = if ask.kind.is_compaction() {
        evidence.tokens_since_compact < ask.baseline_tokens_since_compact
    } else {
        evidence
            .last_request_started_at_ms
            .is_some_and(|ts| ts > ask.asked_at_ms)
    };
    if landed {
        return MoveOutcome::Landed;
    }
    if now_ms.saturating_sub(ask.asked_at_ms) < ask.kind.settle_ms() {
        MoveOutcome::InFlight
    } else {
        MoveOutcome::Ignored
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prevents_compact_loop_and_caps_attempts() {
        let guard = CompactionGuard::new();
        let t0 = 1_000_000;
        let ev = SessionEvidence {
            tokens_since_compact: 68_000,
            last_request_started_at_ms: Some(t0 - 10_000),
        };

        // First ask succeeds and records baseline evidence.
        assert_eq!(
            guard.check_and_record_ask("s1", ClockMoveKind::Compact, ev, t0),
            AskDecision::Proceed { attempt: 1 }
        );
        assert!(guard.is_compaction_in_flight("s1", ev, t0 + 10_000));

        // Repeated ticks inside COMPACT_SETTLE_MS are held (no 13x /compact loop!).
        for step in 1..=12 {
            let now = t0 + step * 10_000;
            assert!(matches!(
                guard.check_and_record_ask("s1", ClockMoveKind::Compact, ev, now),
                AskDecision::HoldInFlight { .. }
            ));
        }

        // After settle window expires with no drop in tokens, allow ONE retry.
        let t1 = t0 + COMPACT_SETTLE_MS + 1_000;
        assert_eq!(
            guard.check_and_record_ask("s1", ClockMoveKind::Compact, ev, t1),
            AskDecision::Proceed { attempt: 2 }
        );

        // After second attempt is also ignored, GiveUp permanently until evidence lands or cleared.
        let t2 = t1 + COMPACT_SETTLE_MS + 1_000;
        assert!(matches!(
            guard.check_and_record_ask("s1", ClockMoveKind::Compact, ev, t2),
            AskDecision::GiveUp { attempts: 2, .. }
        ));
        assert!(guard.is_compaction_in_flight("s1", ev, t2));
        assert!(!guard.is_compaction_in_flight("s1", ev, t1 + COMPACTION_GRACE_MS + 1));

        // Once evidence proves compaction landed, counter resets cleanly.
        let landed_ev = SessionEvidence {
            tokens_since_compact: 12_000,
            last_request_started_at_ms: Some(t2 + 1_000),
        };
        assert_eq!(
            guard.evaluate_outcome("s1", landed_ev, t2 + 2_000),
            MoveOutcome::Landed
        );
        assert_eq!(
            guard.check_and_record_ask("s1", ClockMoveKind::Compact, landed_ev, t2 + 2_000),
            AskDecision::Proceed { attempt: 1 }
        );
    }

    #[test]
    fn keepalive_lands_when_request_start_advances() {
        let guard = CompactionGuard::new();
        let t0 = 500_000;
        let ev0 = SessionEvidence {
            tokens_since_compact: 50_000,
            last_request_started_at_ms: Some(t0 - 1_000),
        };
        assert_eq!(
            guard.check_and_record_ask("s1", ClockMoveKind::Keepalive, ev0, t0),
            AskDecision::Proceed { attempt: 1 }
        );
        assert_eq!(
            guard.evaluate_outcome("s1", ev0, t0 + 10_000),
            MoveOutcome::InFlight
        );
        let ev1 = SessionEvidence {
            tokens_since_compact: 50_000,
            last_request_started_at_ms: Some(t0 + 5_000),
        };
        assert_eq!(
            guard.evaluate_outcome("s1", ev1, t0 + 10_000),
            MoveOutcome::Landed
        );
    }
}
