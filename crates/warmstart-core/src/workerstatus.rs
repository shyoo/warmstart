//! One word for the state of a worker, with when it began and what it rests on (t961).
//!
//! Ported from `src/shared/workerstatus.ts`.

use crate::tasks::is_worker_subscription_expired;
use serde::{Deserialize, Serialize};
use warmstart_protocol::QuotaWindow;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerStatusKind {
    Off,
    Expired,
    Signin,
    Held,
    Setup,
    Unavailable,
    Working,
    Ready,
    Unmetered,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerStatusTone {
    Muted,
    Bad,
    Warn,
    Live,
    Ok,
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerStatus {
    pub kind: WorkerStatusKind,
    pub label: String,
    pub tone: WorkerStatusTone,
    pub since: Option<i64>,
    pub title: String,
}

pub fn status_glyph(kind: WorkerStatusKind) -> &'static str {
    match kind {
        WorkerStatusKind::Off => "○",
        WorkerStatusKind::Expired => "✕",
        WorkerStatusKind::Signin => "⚿",
        WorkerStatusKind::Held => "!",
        WorkerStatusKind::Setup => "◔",
        WorkerStatusKind::Unavailable => "▲",
        WorkerStatusKind::Working => "●",
        WorkerStatusKind::Ready => "●",
        WorkerStatusKind::Unmetered => "◌",
        WorkerStatusKind::Unknown => "?",
    }
}

pub const OUTAGE_BELIEVED_MS: i64 = 30 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuotaProbeKind {
    Cli,
    Api,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoginKind {
    Cli,
    External,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerStatusFacts {
    #[serde(default)]
    pub quota_probe: Option<QuotaProbeKind>,
    #[serde(default)]
    pub login_kind: Option<LoginKind>,
    #[serde(default)]
    pub account_check: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionState {
    Starting,
    Live,
    Idle,
    Closed,
    Abandoned,
    Failed,
}

pub fn session_ended(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Closed | SessionState::Abandoned | SessionState::Failed
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionPurpose {
    Work,
    Login,
    Consult,
    Chat,
    Probe,
    Review,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLike {
    pub purpose: SessionPurpose,
    pub state: SessionState,
    pub started_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerHealth {
    pub state: String,
    pub reason: String,
    pub strikes: i64,
    pub since: i64,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub needs_reauth: Option<bool>,
    #[serde(default)]
    pub subscription_expired: Option<bool>,
    #[serde(default)]
    pub checked_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerOutage {
    pub at: i64,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerIdentity {
    #[serde(default)]
    pub logged_in: Option<bool>,
    #[serde(default)]
    pub organization: Option<String>,
    #[serde(default)]
    pub setup_complete: Option<bool>,
    #[serde(default)]
    pub subscription_type: Option<String>,
    #[serde(default)]
    pub subscription_expired: Option<bool>,
    #[serde(default)]
    pub checked_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerStatusInput {
    pub enabled: bool,
    #[serde(default)]
    pub identity: Option<WorkerIdentity>,
    #[serde(default)]
    pub health: Option<WorkerHealth>,
    #[serde(default)]
    pub outage: Option<WorkerOutage>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaReading {
    #[serde(default)]
    pub windows: Vec<QuotaWindow>,
    pub sampled_at: i64,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub vendor_silent: Option<bool>,
}

fn one_line(text: &str, max: usize) -> String {
    let mut flat = String::with_capacity(text.len());
    let mut in_space = false;
    for ch in text.trim().chars() {
        if ch.is_whitespace() {
            if !in_space && !flat.is_empty() {
                flat.push(' ');
                in_space = true;
            }
        } else {
            flat.push(ch);
            in_space = false;
        }
    }
    if flat.ends_with(' ') {
        flat.pop();
    }
    let count = flat.chars().count();
    if count > max {
        let prefix: String = flat.chars().take(max.saturating_sub(1)).collect();
        format!("{prefix}…")
    } else {
        flat
    }
}

pub fn worker_status(
    worker: &WorkerStatusInput,
    quota: Option<&QuotaReading>,
    sessions: &[SessionLike],
    now_ms: i64,
    facts: WorkerStatusFacts,
) -> WorkerStatus {
    let health = worker
        .health
        .as_ref()
        .filter(|h| h.state == "suspect");
    let identity = worker.identity.as_ref();

    if !worker.enabled {
        return WorkerStatus {
            kind: WorkerStatusKind::Off,
            label: "off".to_string(),
            tone: WorkerStatusTone::Muted,
            since: None,
            title: "Turned off here: held out of dispatch and never asked for judgment. Its quota is still read.".to_string(),
        };
    }

    let sub_expired = is_worker_subscription_expired(
        identity.and_then(|i| i.subscription_expired),
        worker.health.as_ref().and_then(|h| h.subscription_expired),
        identity.and_then(|i| i.subscription_type.as_deref()),
        worker.health.as_ref().map(|h| h.reason.as_str()),
    );
    if sub_expired {
        let since = health
            .map(|h| h.since)
            .or_else(|| identity.and_then(|i| i.checked_at));
        let confirmed = health
            .and_then(|h| h.checked_at.filter(|&ca| ca != h.since));
        let reason_part = health
            .filter(|h| !h.reason.is_empty())
            .map(|h| format!(": {}", one_line(&h.reason, 240)))
            .unwrap_or_default();
        let time_sentence = if confirmed.is_some() {
            "Time shown is when the vendor last refused. "
        } else {
            "Time shown is when it was first refused. "
        };
        let action_sentence = if facts.account_check == Some(true) {
            "Renew the subscription; the vendor is re-asked every six hours, or press Probe to ask now."
        } else {
            "Renew the subscription, then press Probe."
        };
        return WorkerStatus {
            kind: WorkerStatusKind::Expired,
            label: "expired".to_string(),
            tone: WorkerStatusTone::Bad,
            since: confirmed.or(since),
            title: format!(
                "The vendor will not bill this account{reason_part}. {time_sentence}{action_sentence}"
            ),
        };
    }

    if let Some(h) = health {
        if h.needs_reauth == Some(true) {
            return WorkerStatus {
                kind: WorkerStatusKind::Signin,
                label: "sign in".to_string(),
                tone: WorkerStatusTone::Bad,
                since: Some(h.since),
                title: format!(
                    "The vendor rejected this account's credential: {}. Sign in again.",
                    one_line(&h.reason, 240)
                ),
            };
        }
    }

    if identity.and_then(|i| i.logged_in) == Some(false) {
        if facts.login_kind == Some(LoginKind::External) {
            let org_part = identity
                .and_then(|i| i.organization.as_deref())
                .filter(|s| !s.is_empty())
                .map(|o| format!(": {}", one_line(o, 240)))
                .unwrap_or_default();
            return WorkerStatus {
                kind: WorkerStatusKind::Unavailable,
                label: "unavailable".to_string(),
                tone: WorkerStatusTone::Warn,
                since: identity.and_then(|i| i.checked_at),
                title: format!("The endpoint did not answer when last checked{org_part}."),
            };
        }
        return WorkerStatus {
            kind: WorkerStatusKind::Signin,
            label: "sign in".to_string(),
            tone: WorkerStatusTone::Bad,
            since: identity.and_then(|i| i.checked_at),
            title: "Nobody is signed in to this account. Sign in from Settings > Workers.".to_string(),
        };
    }

    if let Some(h) = health {
        return WorkerStatus {
            kind: WorkerStatusKind::Held,
            label: "held".to_string(),
            tone: WorkerStatusTone::Bad,
            since: Some(h.since),
            title: format!(
                "Held out of dispatch: a run here produced no turn — {}. A turn or a reading lifts it.",
                one_line(&h.reason, 240)
            ),
        };
    }

    if identity.and_then(|i| i.setup_complete) == Some(false) {
        return WorkerStatus {
            kind: WorkerStatusKind::Setup,
            label: "setup".to_string(),
            tone: WorkerStatusTone::Warn,
            since: identity.and_then(|i| i.checked_at),
            title: "Signed in, but the CLI's first-run screens are unfinished. Use Finish setup.".to_string(),
        };
    }

    if let Some(outage) = worker.outage.as_ref() {
        if now_ms - outage.at <= OUTAGE_BELIEVED_MS {
            return WorkerStatus {
                kind: WorkerStatusKind::Unavailable,
                label: "unavailable".to_string(),
                tone: WorkerStatusTone::Warn,
                since: Some(outage.at),
                title: format!(
                    "The provider's servers failed the last turn here: {}. Temporary; work retries on its own.",
                    one_line(&outage.reason, 240)
                ),
            };
        }
    }

    let live: Vec<&SessionLike> = sessions
        .iter()
        .filter(|s| {
            s.purpose == SessionPurpose::Work
                && !session_ended(s.state)
                && s.state != SessionState::Idle
        })
        .collect();
    if !live.is_empty() {
        let min_started = live.iter().map(|s| s.started_at).min();
        let prefix = if live.len() == 1 {
            "A task is".to_string()
        } else {
            format!("{} tasks are", live.len())
        };
        return WorkerStatus {
            kind: WorkerStatusKind::Working,
            label: "working".to_string(),
            tone: WorkerStatusTone::Live,
            since: min_started,
            title: format!("{prefix} running here now. Time shown is when the first started."),
        };
    }

    if let Some(q) = quota {
        if !q.windows.is_empty() && q.error.as_deref().is_none_or(str::is_empty) {
            return WorkerStatus {
                kind: WorkerStatusKind::Ready,
                label: "ready".to_string(),
                tone: WorkerStatusTone::Ok,
                since: Some(q.sampled_at),
                title: "The provider published this account’s usage windows. Time shown is when they were read.".to_string(),
            };
        }

        if q.windows.is_empty() && q.vendor_silent == Some(true) {
            return WorkerStatus {
                kind: WorkerStatusKind::Unmetered,
                label: "unmetered".to_string(),
                tone: WorkerStatusTone::Info,
                since: Some(q.sampled_at),
                title: "Signed in and nothing is wrong, but the provider publishes no usage for this window until a turn has run in it. The first task here (or a warm-up) brings the reading back.".to_string(),
            };
        }
    }

    if facts.quota_probe == Some(QuotaProbeKind::None)
        && identity.and_then(|i| i.logged_in) == Some(true)
    {
        return WorkerStatus {
            kind: WorkerStatusKind::Ready,
            label: "ready".to_string(),
            tone: WorkerStatusTone::Ok,
            since: identity.and_then(|i| i.checked_at),
            title: "Answered when last checked. This provider publishes no quota, so that is all there is to read.".to_string(),
        };
    }

    if let Some(q) = quota {
        if let Some(err) = q.error.as_deref().filter(|s| !s.is_empty()) {
            return WorkerStatus {
                kind: WorkerStatusKind::Unknown,
                label: "unknown".to_string(),
                tone: WorkerStatusTone::Muted,
                since: Some(q.sampled_at),
                title: format!("The newest check failed: {}", one_line(err, 240)),
            };
        }
    }

    WorkerStatus {
        kind: WorkerStatusKind::Unknown,
        label: "unknown".to_string(),
        tone: WorkerStatusTone::Muted,
        since: quota.map(|q| q.sampled_at),
        title: if quota.is_some() {
            "Nothing usable was read.".to_string()
        } else {
            "Never probed.".to_string()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_791_400_000_000;
    const BILLING_402: &str =
        "API error 402 [request_id=ad5e8ebb-ef49-4a51-a5e3-7cf47cd41075]: Billing verification failed. Please check your payment method. (billing_error)";

    fn base_worker() -> WorkerStatusInput {
        WorkerStatusInput {
            enabled: true,
            identity: Some(WorkerIdentity {
                logged_in: Some(true),
                setup_complete: Some(true),
                checked_at: Some(NOW - 60_000),
                ..Default::default()
            }),
            health: None,
            outage: None,
        }
    }

    fn base_reading() -> QuotaReading {
        QuotaReading {
            windows: vec![QuotaWindow {
                id: "5h".into(),
                label: "Muse 5h".into(),
                percent: 12.0,
                resets_at: None,
                group: None,
                duration_ms: None,
            }],
            sampled_at: NOW - 5 * 60_000,
            error: None,
            vendor_silent: None,
        }
    }

    #[test]
    fn expired_outweighs_valid_login_and_old_reading() {
        let since = NOW - 3 * 3_600_000;
        let mut w = base_worker();
        w.health = Some(WorkerHealth {
            state: "suspect".into(),
            reason: BILLING_402.into(),
            strikes: 1,
            since,
            run_id: None,
            needs_reauth: None,
            subscription_expired: Some(true),
            checked_at: None,
        });
        let status = worker_status(&w, Some(&base_reading()), &[], NOW, Default::default());
        assert_eq!(status.kind, WorkerStatusKind::Expired);
        assert_eq!(status.tone, WorkerStatusTone::Bad);
        assert_eq!(status.since, Some(since));
        assert!(status.title.contains("billing_error"));
        assert!(!status.title.contains("six hours"));

        let checked = worker_status(
            &w,
            None,
            &[],
            NOW,
            WorkerStatusFacts {
                account_check: Some(true),
                ..Default::default()
            },
        );
        assert!(checked.title.contains("six hours"));
    }

    #[test]
    fn precedence_of_off_reauth_outage_working_ready_unmetered_unknown() {
        let mut off = base_worker();
        off.enabled = false;
        assert_eq!(
            worker_status(
                &off,
                Some(&base_reading()),
                &[SessionLike {
                    purpose: SessionPurpose::Work,
                    state: SessionState::Live,
                    started_at: NOW,
                }],
                NOW,
                Default::default()
            )
            .kind,
            WorkerStatusKind::Off
        );

        let mut silent = base_reading();
        silent.windows.clear();
        silent.vendor_silent = Some(true);
        silent.error = Some("Currently unavailable".into());
        assert_eq!(
            worker_status(&base_worker(), Some(&silent), &[], NOW, Default::default()).kind,
            WorkerStatusKind::Unmetered
        );

        let never = worker_status(&base_worker(), None, &[], NOW, Default::default());
        assert_eq!(never.kind, WorkerStatusKind::Unknown);
        assert_eq!(never.since, None);
        assert_eq!(never.title, "Never probed.");
    }
}
