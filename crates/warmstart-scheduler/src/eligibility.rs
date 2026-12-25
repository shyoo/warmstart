//! Single authoritative account-eligibility gate list shared by BOTH work and judgment routing.
//!
//! Ported from `src/daemon/eligibility.ts`. Never branch on an adapter name or maintain a second
//! copy of these checks at a call site: work and judgment callers both read [`account_refusal`]
//! (or [`check_eligibility`]), adding only task- or question-specific checks at their boundary.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// What an account may be asked to do, matching `WorkerRole` in `src/shared/protocol.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerRole {
    Worker,
    Controller,
    Both,
    None,
}

impl WorkerRole {
    /// May this account be handed work tasks?
    pub fn can_work(self) -> bool {
        matches!(self, Self::Worker | Self::Both)
    }

    /// May this account be asked for judgment — a consult or controller turn?
    pub fn can_judge(self) -> bool {
        matches!(self, Self::Controller | Self::Both)
    }
}

/// Which caller is asking whether an account is eligible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EligibilityPurpose {
    Work,
    Judgment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerHealthState {
    Ok,
    Suspect,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerHealth {
    pub state: WorkerHealthState,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerIdentityCheck {
    /// `Some(false)` refuses; `None` (unknown, e.g. OS keyring) is deliberately allowed through.
    pub logged_in: Option<bool>,
    pub subscription_expired: Option<bool>,
    /// `Some(false)` adds doubt in `scoring::unproven`; `None` is never penalized.
    pub setup_complete: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnattendedAuthority {
    #[default]
    FullUser,
    SandboxedOnly,
}

/// Adapter-declared capability and policy facts (never an adapter id to branch on).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdapterEligibility {
    pub label: String,
    pub installed: bool,
    pub headless_sandboxed: bool,
    pub selectable_effort: bool,
    #[serde(default)]
    pub capabilities: BTreeSet<String>,
}

impl AdapterEligibility {
    pub fn has_capability(&self, name: &str) -> bool {
        self.capabilities.contains(name)
    }
}

/// Everything the shared account-eligibility gate needs to evaluate one worker account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountEligibilityInput {
    pub id: String,
    pub label: String,
    pub role: WorkerRole,
    pub enabled: bool,
    pub human_occupied: bool,
    pub retired_at: Option<i64>,
    pub identity: Option<WorkerIdentityCheck>,
    pub health: Option<WorkerHealth>,
    pub adapter: AdapterEligibility,
    #[serde(default)]
    pub unattended_authority: UnattendedAuthority,
}

/// Why an account cannot be handed a turn right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountRefusal {
    /// Full human-facing sentence including worker/adapter label.
    pub why: String,
    /// `true` only when waiting cannot help and a person must intervene.
    pub standing: bool,
}

/// Single authoritative gate list for whether an account is fit to be handed a turn at all.
///
/// Order matches `src/daemon/eligibility.ts` verbatim:
/// 1. retired (`standing: true`)
/// 2. disabled (`standing: false`)
/// 3. human-occupied (`standing: false`)
/// 4. CLI not installed (`standing: true`)
/// 5. explicitly signed out (`logged_in == Some(false)`, `standing: true`; `None` allowed)
/// 6. subscription expired (`subscription_expired == Some(true)`, `standing: true`)
/// 7. health state `suspect` (`standing: false`, names automatic exits + Probe)
pub fn account_refusal(worker: &AccountEligibilityInput) -> Option<AccountRefusal> {
    if worker.retired_at.is_some() {
        return Some(AccountRefusal {
            why: format!("{} is retired", worker.label),
            standing: true,
        });
    }

    if !worker.enabled {
        return Some(AccountRefusal {
            why: format!("{} disabled", worker.label),
            standing: false,
        });
    }

    if worker.human_occupied {
        return Some(AccountRefusal {
            why: format!("{} human-occupied", worker.label),
            standing: false,
        });
    }

    if !worker.adapter.installed {
        return Some(AccountRefusal {
            why: format!("{} is not installed", worker.adapter.label),
            standing: true,
        });
    }

    if let Some(ref id) = worker.identity {
        if id.logged_in == Some(false) {
            return Some(AccountRefusal {
                why: format!("{} is not signed in", worker.label),
                standing: true,
            });
        }
        if id.subscription_expired == Some(true) {
            return Some(AccountRefusal {
                why: format!("{} subscription expired", worker.label),
                standing: true,
            });
        }
    }

    if let Some(ref health) = worker.health {
        if health.state == WorkerHealthState::Suspect {
            return Some(AccountRefusal {
                why: format!(
                    "{} is held out: {} — a successful quota probe or one metered turn clears this, or press Probe",
                    worker.label, health.reason
                ),
                standing: false,
            });
        }
    }

    None
}

/// Convenience helper returning just the refusal sentence.
pub fn account_unavailability(worker: &AccountEligibilityInput) -> Option<String> {
    account_refusal(worker).map(|r| r.why)
}

/// Shared eligibility entry point for both work and judgment routing.
/// Checks the role predicate for `purpose`, then delegates to the single [`account_refusal`] list.
pub fn check_eligibility(
    worker: &AccountEligibilityInput,
    purpose: EligibilityPurpose,
) -> Option<AccountRefusal> {
    match purpose {
        EligibilityPurpose::Work if !worker.role.can_work() => {
            let why = if worker.role == WorkerRole::None {
                format!("{} is held out of both work and judgment", worker.label)
            } else {
                format!("{} is controller only", worker.label)
            };
            return Some(AccountRefusal {
                why,
                standing: true,
            });
        }
        EligibilityPurpose::Judgment if !worker.role.can_judge() => {
            let why = if worker.role == WorkerRole::None {
                format!("{} is held out of both work and judgment", worker.label)
            } else {
                format!("{} is worker only", worker.label)
            };
            return Some(AccountRefusal {
                why,
                standing: true,
            });
        }
        _ => {}
    }

    account_refusal(worker)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy_worker(role: WorkerRole) -> AccountEligibilityInput {
        AccountEligibilityInput {
            id: "w1".into(),
            label: "AcctOne".into(),
            role,
            enabled: true,
            human_occupied: false,
            retired_at: None,
            identity: Some(WorkerIdentityCheck {
                logged_in: Some(true),
                subscription_expired: Some(false),
                setup_complete: Some(true),
            }),
            health: Some(WorkerHealth {
                state: WorkerHealthState::Ok,
                reason: String::new(),
            }),
            adapter: AdapterEligibility {
                label: "Sample CLI".into(),
                installed: true,
                headless_sandboxed: true,
                selectable_effort: true,
                capabilities: BTreeSet::new(),
            },
            unattended_authority: UnattendedAuthority::FullUser,
        }
    }

    #[test]
    fn enforces_role_gates_for_both_work_and_judgment() {
        let work_only = healthy_worker(WorkerRole::Worker);
        assert!(check_eligibility(&work_only, EligibilityPurpose::Work).is_none());
        let j_ref = check_eligibility(&work_only, EligibilityPurpose::Judgment).unwrap();
        assert!(j_ref.standing);
        assert!(j_ref.why.contains("worker only"));

        let ctrl_only = healthy_worker(WorkerRole::Controller);
        assert!(check_eligibility(&ctrl_only, EligibilityPurpose::Judgment).is_none());
        let w_ref = check_eligibility(&ctrl_only, EligibilityPurpose::Work).unwrap();
        assert!(w_ref.standing);
        assert!(w_ref.why.contains("controller only"));

        let none_role = healthy_worker(WorkerRole::None);
        for purpose in [EligibilityPurpose::Work, EligibilityPurpose::Judgment] {
            let r = check_eligibility(&none_role, purpose).unwrap();
            assert!(r.standing);
            assert!(r.why.contains("both work and judgment"));
        }

        let both = healthy_worker(WorkerRole::Both);
        assert!(check_eligibility(&both, EligibilityPurpose::Work).is_none());
        assert!(check_eligibility(&both, EligibilityPurpose::Judgment).is_none());
    }

    #[test]
    fn every_account_gate_applies_identically_to_work_and_judgment() {
        // 1. retired
        let mut w = healthy_worker(WorkerRole::Both);
        w.retired_at = Some(123);
        for purpose in [EligibilityPurpose::Work, EligibilityPurpose::Judgment] {
            let r = check_eligibility(&w, purpose).unwrap();
            assert!(r.standing);
            assert_eq!(r.why, "AcctOne is retired");
        }

        // 2. disabled
        let mut w = healthy_worker(WorkerRole::Both);
        w.enabled = false;
        for purpose in [EligibilityPurpose::Work, EligibilityPurpose::Judgment] {
            let r = check_eligibility(&w, purpose).unwrap();
            assert!(!r.standing);
            assert_eq!(r.why, "AcctOne disabled");
        }

        // 3. human-occupied
        let mut w = healthy_worker(WorkerRole::Both);
        w.human_occupied = true;
        for purpose in [EligibilityPurpose::Work, EligibilityPurpose::Judgment] {
            let r = check_eligibility(&w, purpose).unwrap();
            assert!(!r.standing);
            assert_eq!(r.why, "AcctOne human-occupied");
        }

        // 4. not installed
        let mut w = healthy_worker(WorkerRole::Both);
        w.adapter.installed = false;
        for purpose in [EligibilityPurpose::Work, EligibilityPurpose::Judgment] {
            let r = check_eligibility(&w, purpose).unwrap();
            assert!(r.standing);
            assert_eq!(r.why, "Sample CLI is not installed");
        }

        // 5. signed out (logged_in == Some(false)), while None (unknown) passes
        let mut w = healthy_worker(WorkerRole::Both);
        w.identity = Some(WorkerIdentityCheck {
            logged_in: None,
            subscription_expired: None,
            setup_complete: None,
        });
        assert!(account_refusal(&w).is_none());
        w.identity.as_mut().unwrap().logged_in = Some(false);
        for purpose in [EligibilityPurpose::Work, EligibilityPurpose::Judgment] {
            let r = check_eligibility(&w, purpose).unwrap();
            assert!(r.standing);
            assert_eq!(r.why, "AcctOne is not signed in");
        }

        // 6. subscription expired
        let mut w = healthy_worker(WorkerRole::Both);
        w.identity.as_mut().unwrap().subscription_expired = Some(true);
        for purpose in [EligibilityPurpose::Work, EligibilityPurpose::Judgment] {
            let r = check_eligibility(&w, purpose).unwrap();
            assert!(r.standing);
            assert_eq!(r.why, "AcctOne subscription expired");
        }

        // 7. suspect health — non-standing, names exits & Probe
        let mut w = healthy_worker(WorkerRole::Both);
        w.health = Some(WorkerHealth {
            state: WorkerHealthState::Suspect,
            reason: "turn returned empty".into(),
        });
        for purpose in [EligibilityPurpose::Work, EligibilityPurpose::Judgment] {
            let r = check_eligibility(&w, purpose).unwrap();
            assert!(!r.standing);
            assert!(r.why.contains("AcctOne is held out: turn returned empty"));
            assert!(r.why.contains("Probe"));
        }
    }
}
