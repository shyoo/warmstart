//! Zero-token stall watchdogs, runless-task recovery, and quota reset/poller updates.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{json, Value};
use warmstart_cost::{stamp_quota_freshness, RunQuotaSnapshot};
use warmstart_os::stall::{
    sample_process_tree, TreeSample, MIN_SAMPLE_GAP_MS, STALL_CONFIRM_AFTER_MS,
};
use warmstart_protocol::{QuotaSnapshot, QuotaSource, QuotaWindow};
use warmstart_runner::{SessionEvidence, SessionState, StallDetector, StallVerdict};

use super::RuntimeTracker;
use crate::rpc::{tasks::task_to_json, workers::dated_quota_to_flat_json, RpcState};

pub const DEFAULT_RUNLESS_AFTER_MS: i64 = 120_000;
/// Quiet time without session activity before low CPU is treated as a suspected stall.
pub const STALL_SILENCE_AFTER_MS: i64 = 12 * 60 * 1_000;

#[derive(Debug, Clone, Default)]
pub struct WatchdogReport {
    pub suspected_stalls: Vec<String>,
    pub stalled_sessions: Vec<String>,
    pub parked_runless_tasks: Vec<String>,
    pub parked_orphaned_run_tasks: Vec<String>,
    pub resumed_quota_tasks: Vec<String>,
    pub skipped_landing_tasks: Vec<String>,
}

pub struct WatchdogState {
    pub stall_detector: StallDetector,
    runless_since: HashMap<String, i64>,
    orphaned_run_since: HashMap<String, i64>,
    pub runless_after_ms: i64,
    last_samples: HashMap<String, (i64, Option<i64>)>,
    warned_stalls: HashSet<String>,
}

impl Default for WatchdogState {
    fn default() -> Self {
        Self::with_runless_after_ms(DEFAULT_RUNLESS_AFTER_MS)
    }
}

impl WatchdogState {
    pub fn with_runless_after_ms(ms: i64) -> Self {
        Self {
            stall_detector: StallDetector::default(),
            runless_since: HashMap::new(),
            orphaned_run_since: HashMap::new(),
            runless_after_ms: ms,
            last_samples: HashMap::new(),
            warned_stalls: HashSet::new(),
        }
    }
}

pub fn run_watchdogs_once(
    state: &RpcState,
    tracker: &RuntimeTracker,
    wd: &mut WatchdogState,
    now: i64,
) -> WatchdogReport {
    run_watchdogs_with_sampler(state, tracker, wd, now, sample_process_tree)
}

pub fn run_watchdogs_with_sampler<F>(
    state: &RpcState,
    tracker: &RuntimeTracker,
    wd: &mut WatchdogState,
    now: i64,
    mut sample_tree: F,
) -> WatchdogReport
where
    F: FnMut(u32) -> Option<TreeSample>,
{
    let mut report = WatchdogReport::default();
    let sessions = state.sessions.list_live();
    let active_ids: HashSet<_> = sessions
        .iter()
        .filter(|session| session.state != SessionState::Closing)
        .map(|session| &session.session_id)
        .collect();
    wd.last_samples.retain(|id, _| {
        let active = active_ids.contains(id);
        if !active {
            wd.stall_detector.forget(id);
            wd.warned_stalls.remove(id);
        }
        active
    });
    wd.warned_stalls.retain(|id| active_ids.contains(id));
    let mut skipped_landings = HashSet::new();
    for session in sessions {
        let id = &session.session_id;
        if session.state == SessionState::Closing {
            continue;
        }
        if let Some(task_id) = session
            .task_id
            .as_deref()
            .filter(|id| tracker.is_task_landing(id))
        {
            skipped_landings.insert(task_id.to_owned());
            wd.stall_detector.forget(id);
            wd.last_samples.remove(id);
            wd.warned_stalls.remove(id);
            continue;
        }
        let Some(pid) = session.pid else { continue };
        let activity = session.last_activity_at.max(session.prompted_at);
        let mem_quiet_since = activity.unwrap_or(session.started_at);
        if now.saturating_sub(mem_quiet_since) < STALL_SILENCE_AFTER_MS {
            wd.stall_detector.forget(id);
            wd.last_samples.remove(id);
            wd.warned_stalls.remove(id);
            continue;
        }
        if let Some(&(sampled_at, previous_activity)) = wd.last_samples.get(id) {
            if activity != previous_activity {
                wd.stall_detector.forget(id);
                wd.warned_stalls.remove(id);
            } else if now.saturating_sub(sampled_at) < MIN_SAMPLE_GAP_MS {
                // A tick sooner than this cannot measure progress since a suspicion was raised.
                continue;
            }
        }
        let stored_session = state.db.get_session(id).ok().flatten();
        let quiet_since = stored_session
            .as_ref()
            .and_then(|s| s.last_request_started_at)
            .map_or(mem_quiet_since, |db_ts| mem_quiet_since.max(db_ts));
        let silence_ms = now.saturating_sub(quiet_since);
        if silence_ms < STALL_SILENCE_AFTER_MS {
            wd.stall_detector.forget(id);
            wd.last_samples.remove(id);
            wd.warned_stalls.remove(id);
            continue;
        }
        let Some(sample) = sample_tree(pid) else {
            continue;
        };
        wd.last_samples
            .insert(id.clone(), (now.max(sample.at_ms), activity));
        let compacting = state.sessions.compaction.pending(id).is_some()
            && stored_session.as_ref().is_some_and(|stored| {
                state.sessions.compaction.is_compaction_in_flight(
                    id,
                    SessionEvidence {
                        tokens_since_compact: stored.tokens_since_compact.max(0) as u64,
                        last_request_started_at_ms: stored.last_request_started_at,
                    },
                    now,
                )
            });
        let verdict = wd
            .stall_detector
            .record_sample(id, sample, compacting, None, None, None);
        let (cpu_gain_ms, gap_ms) = match verdict {
            StallVerdict::ConfirmedStall {
                cpu_gain_ms,
                gap_ms,
            } => (cpu_gain_ms, gap_ms),
            StallVerdict::SuspectedStall {
                cpu_gain_ms,
                gap_ms,
            } => {
                if let Some(task_id) = session
                    .task_id
                    .as_deref()
                    .filter(|id| tracker.is_task_landing(id))
                {
                    skipped_landings.insert(task_id.to_owned());
                    wd.stall_detector.forget(id);
                    wd.last_samples.remove(id);
                    wd.warned_stalls.remove(id);
                    continue;
                }
                if wd.warned_stalls.insert(id.clone()) {
                    if let Some(task_id) = session.task_id.as_deref() {
                        let silence_label = format_duration_brief(silence_ms);
                        let confirm_label = format_duration_brief(STALL_CONFIRM_AFTER_MS);
                        let note = format!(
                            "Possible stall: no session activity for {silence_label}, and the process tree used only {cpu_gain_ms} ms of CPU over {gap_ms} ms. Leaving it running in case it is waiting on a slow command or external job; Warmstart will close the session if it stays flat for another {confirm_label}."
                        );
                        append_system_note(state, task_id, now, &note);
                    }
                    report.suspected_stalls.push(session.session_id.clone());
                }
                continue;
            }
            StallVerdict::Working { .. } | StallVerdict::ExcusedCompaction => {
                wd.warned_stalls.remove(id);
                continue;
            }
            StallVerdict::InsufficientHistory | StallVerdict::Unmeasurable => continue,
        };

        // Sampling can take time. Check for a landing or new activity before closing.
        if let Some(task_id) = session
            .task_id
            .as_deref()
            .filter(|id| tracker.is_task_landing(id))
        {
            skipped_landings.insert(task_id.to_owned());
            wd.stall_detector.forget(id);
            wd.last_samples.remove(id);
            wd.warned_stalls.remove(id);
            continue;
        }
        if !state
            .sessions
            .get(id)
            .is_some_and(|current| current == session)
            || !state.sessions.close_session(id)
        {
            continue;
        }
        wd.stall_detector.forget(id);
        wd.last_samples.remove(id);
        wd.warned_stalls.remove(id);
        if let Some(task_id) = session.task_id.as_deref() {
            tracker.release_all_trunks_for_task(task_id);
            let note = format!(
                "Warmstart closed the stalled session after its process tree used only {cpu_gain_ms} ms of CPU over {gap_ms} ms. Reply to start a fresh session."
            );
            close_open_runs_for_session(state, &session.session_id, now, &note);
            transition_task(state, task_id, now, TaskTransition::Stalled, &note);
        }
        report.stalled_sessions.push(session.session_id);
    }
    report.skipped_landing_tasks = skipped_landings.into_iter().collect();
    report.skipped_landing_tasks.sort_unstable();

    park_runless_tasks(state, wd, now, &mut report);
    park_orphaned_run_tasks(state, tracker, wd, now, &mut report);
    resume_quota_tasks(state, now, &mut report);
    report
}

fn park_runless_tasks(
    state: &RpcState,
    wd: &mut WatchdogState,
    now: i64,
    report: &mut WatchdogReport,
) {
    let live_tasks: HashSet<_> = state
        .sessions
        .list_live()
        .into_iter()
        .filter_map(|session| session.task_id)
        .collect();
    let Some(tasks) = watchdog_candidates(
        state,
        "select id from tasks where status = 'running' and deleted_at is null
         and not exists (select 1 from runs where task_id = tasks.id and ended_at is null)",
        None,
    ) else {
        // Continuous absence has to be observed again after a failed scan.
        wd.runless_since.clear();
        return;
    };
    let runless: HashSet<_> = tasks
        .iter()
        .filter(|id| !live_tasks.contains(*id))
        .collect();
    wd.runless_since.retain(|id, _| runless.contains(id));
    for task_id in tasks.iter().filter(|id| runless.contains(id)) {
        let first_seen = *wd.runless_since.entry(task_id.clone()).or_insert(now);
        if now.saturating_sub(first_seen) >= wd.runless_after_ms
            && transition_task(
                state, task_id, now, TaskTransition::Runless,
                "This task was marked running without a live session or an open run. Warmstart parked it for human attention.",
            )
        {
            wd.runless_since.remove(task_id);
            report.parked_runless_tasks.push(task_id.clone());
        }
    }
}

fn park_orphaned_run_tasks(
    state: &RpcState,
    tracker: &RuntimeTracker,
    wd: &mut WatchdogState,
    now: i64,
    report: &mut WatchdogReport,
) {
    let live_sessions = state.sessions.list_live();
    let live_tasks: HashSet<String> = live_sessions
        .iter()
        .filter_map(|session| session.task_id.clone())
        .collect();
    let live_session_ids: HashSet<String> = live_sessions
        .iter()
        .map(|session| session.session_id.clone())
        .collect();

    let rows: Vec<(String, String, Option<String>)> = match state.db.read(|conn| {
        let mut stmt = conn.prepare_cached(
            "select r.task_id, r.id, r.session_id
               from runs r
               join tasks t on t.id = r.task_id
              where t.status = 'running' and t.deleted_at is null and r.ended_at is null",
        )?;
        let mut q = stmt.query(())?;
        let mut out = Vec::new();
        while let Some(r) = q.next()? {
            out.push((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ));
        }
        Ok(out)
    }) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "watchdog orphaned-run scan failed");
            wd.orphaned_run_since.clear();
            return;
        }
    };

    let mut by_task: BTreeMap<String, Vec<(String, Option<String>)>> = BTreeMap::new();
    for (task_id, run_id, session_id) in rows {
        by_task
            .entry(task_id)
            .or_default()
            .push((run_id, session_id));
    }

    let candidates: BTreeMap<String, Vec<(String, Option<String>)>> = by_task
        .into_iter()
        .filter(|(task_id, runs)| {
            !tracker.is_task_landing(task_id)
                && !live_tasks.contains(task_id)
                && runs.iter().all(|(_, sid)| {
                    sid.as_deref()
                        .is_none_or(|id| !live_session_ids.contains(id))
                })
        })
        .collect();

    wd.orphaned_run_since
        .retain(|id, _| candidates.contains_key(id));

    let note = "This task was marked running with an open run, but no live session was attached to it. Warmstart closed the orphaned run and parked it for human attention.";
    for task_id in candidates.keys() {
        let first_seen = *wd.orphaned_run_since.entry(task_id.clone()).or_insert(now);
        if now.saturating_sub(first_seen) < wd.runless_after_ms {
            continue;
        }

        // Re-check live session and landing state right before closing to avoid a TOCTOU race.
        if tracker.is_task_landing(task_id) {
            wd.orphaned_run_since.remove(task_id);
            continue;
        }
        let fresh_live = state.sessions.list_live();
        if fresh_live
            .iter()
            .any(|s| s.task_id.as_deref() == Some(task_id.as_str()))
        {
            wd.orphaned_run_since.remove(task_id);
            continue;
        }
        let fresh_live_sids: HashSet<String> = fresh_live
            .into_iter()
            .map(|s| s.session_id)
            .collect();

        let orphaned_sids: Result<Option<Vec<String>>, _> = state.db.write(|tx| {
            let status: Option<String> = tx
                .query_row(
                    "select status from tasks where id = ? and deleted_at is null",
                    (task_id,),
                    |r| r.get(0),
                )
                .ok();
            if status.as_deref() != Some("running") {
                return Ok(None);
            }

            let mut open_runs = Vec::new();
            let mut open_sids = Vec::new();
            {
                let mut stmt = tx.prepare(
                    "select id, session_id from runs where task_id = ? and ended_at is null",
                )?;
                let mut q = stmt.query((task_id,))?;
                while let Some(r) = q.next()? {
                    let run_id: String = r.get(0)?;
                    let sid: Option<String> = r.get(1)?;
                    if sid
                        .as_deref()
                        .is_some_and(|id| fresh_live_sids.contains(id))
                    {
                        return Ok(None);
                    }
                    open_runs.push(run_id);
                    if let Some(s) = sid {
                        open_sids.push(s);
                    }
                }
            }
            if open_runs.is_empty() {
                return Ok(None);
            }

            for run_id in &open_runs {
                tx.execute(
                    "update runs
                        set ended_at = coalesce(ended_at, ?1),
                            outcome = coalesce(outcome, 'terminated'),
                            note = coalesce(note, ?2)
                      where id = ?3 and ended_at is null",
                    (now, note, run_id),
                )?;
            }
            for sid in &open_sids {
                tx.execute(
                    "update sessions
                        set state = 'abandoned', closed_at = coalesce(closed_at, ?1)
                      where id = ?2 and state not in ('closed', 'abandoned', 'failed')",
                    (now, sid),
                )?;
            }

            let mut claim_holders: Vec<&str> = Vec::with_capacity(1 + open_runs.len() + open_sids.len());
            claim_holders.push(task_id.as_str());
            for rid in &open_runs {
                claim_holders.push(rid.as_str());
            }
            for sid in &open_sids {
                claim_holders.push(sid.as_str());
            }
            for holder in claim_holders {
                tx.execute(
                    "update resource_claims set released_at = ?1
                      where holder = ?2 and released_at is null",
                    (now, holder),
                )?;
            }

            let changed = tx.execute(
                "update tasks
                    set status = 'awaiting_human', assignee = 'human', updated_at = ?1,
                        not_before = null, hold_reason = ?2, hold_until = null
                  where id = ?3 and status = 'running' and deleted_at is null",
                (now, note, task_id),
            )?;
            if changed == 0 {
                return Ok(None);
            }
            tx.execute(
                "insert into task_messages (task_id, role, text, ts) values (?, 'system', ?, ?)",
                (task_id, note, now),
            )?;
            Ok(Some(open_sids))
        });

        match orphaned_sids {
            Ok(Some(sids)) => {
                if !tracker.is_task_landing(task_id) {
                    tracker.release_all_trunks_for_task(task_id);
                }
                for sid in sids {
                    crate::runtime::helpers::remove_mcp_config(&state.data_dir, &sid);
                }
                match state.db.get_task(task_id) {
                    Ok(Some(task)) => state.broadcast(&json!({
                        "type": "task.changed", "task": task_to_json(state, &task)
                    })),
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(%error, task_id, "could not read changed task")
                    }
                }
                wd.orphaned_run_since.remove(task_id);
                report.parked_orphaned_run_tasks.push(task_id.clone());
            }
            Ok(None) => {
                wd.orphaned_run_since.remove(task_id);
            }
            Err(error) => {
                tracing::warn!(%error, task_id, "watchdog orphaned-run transition failed");
            }
        }
    }
}

fn resume_quota_tasks(state: &RpcState, now: i64, report: &mut WatchdogReport) {
    let Some(tasks) = watchdog_candidates(
        state,
        "select id from tasks where status = 'paused_quota' and deleted_at is null
         and not_before is not null and not_before <= ? order by seq",
        Some(now),
    ) else {
        return;
    };
    for task_id in tasks {
        if transition_task(
            state, &task_id, now, TaskTransition::QuotaReset,
            "Back in the queue: the recorded quota reset time has passed. Warmstart will check quota again before dispatch.",
        ) {
            report.resumed_quota_tasks.push(task_id);
        }
    }
    if !report.resumed_quota_tasks.is_empty() {
        state.nudge_scheduler();
    }
}

fn watchdog_candidates(state: &RpcState, sql: &str, deadline: Option<i64>) -> Option<Vec<String>> {
    match state.db.read(|conn| {
        let mut query = conn.prepare_cached(sql)?;
        let mut rows = match deadline {
            Some(now) => query.query([now])?,
            None => query.query([])?,
        };
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            ids.push(row.get(0)?);
        }
        Ok(ids)
    }) {
        Ok(ids) => Some(ids),
        Err(error) => {
            tracing::warn!(%error, "watchdog task scan failed");
            None
        }
    }
}

fn format_duration_brief(ms: i64) -> String {
    let mins = ms.max(0) / 60_000;
    if mins >= 1 {
        format!("{mins}m")
    } else {
        format!("{}s", ms.max(0) / 1_000)
    }
}

fn append_system_note(state: &RpcState, task_id: &str, now: i64, note: &str) {
    match state.db.write(|tx| {
        tx.execute(
            "insert into task_messages (task_id, role, text, ts) values (?, 'system', ?, ?)",
            (task_id, note, now),
        )?;
        Ok(())
    }) {
        Ok(()) => match state.db.get_task(task_id) {
            Ok(Some(task)) => state.broadcast(&json!({
                "type": "task.changed", "task": task_to_json(state, &task)
            })),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, task_id, "could not read warned task"),
        },
        Err(error) => tracing::warn!(%error, task_id, "could not write suspected stall warning"),
    }
}

fn close_open_runs_for_session(state: &RpcState, session_id: &str, now: i64, note: &str) {
    if let Err(error) = state.db.write(|tx| {
        tx.execute(
            "update runs set ended_at = coalesce(ended_at, ?1), outcome = coalesce(outcome, 'blocked'), note = coalesce(note, ?2)
             where session_id = ?3 and ended_at is null",
            (now, note, session_id),
        )?;
        Ok(())
    }) {
        tracing::warn!(%error, session_id, "could not close stalled session run");
    }
}

enum TaskTransition {
    Stalled,
    Runless,
    QuotaReset,
}

fn transition_task(
    state: &RpcState,
    task_id: &str,
    now: i64,
    transition: TaskTransition,
    note: &str,
) -> bool {
    let (status, prev_status, guard, hold_reason) = match transition {
        TaskTransition::Stalled => ("awaiting_human", "running", "", Some(note)),
        TaskTransition::Runless => (
            "awaiting_human",
            "running",
            "and not exists (select 1 from runs where task_id = tasks.id and ended_at is null)",
            Some(note),
        ),
        TaskTransition::QuotaReset => (
            "ready",
            "paused_quota",
            "and not_before is not null and not_before <= ?2",
            None,
        ),
    };
    match state.db.write(|tx| {
        let changed = tx.execute(
            &format!(
                "update tasks set status = ?1, updated_at = ?2, not_before = null,
                    hold_reason = ?5, hold_until = null
                 where id = ?3 and status = ?4 and deleted_at is null {guard}"
            ),
            (status, now, task_id, prev_status, hold_reason),
        )?;
        if changed == 0 {
            return Ok(false);
        }
        tx.execute(
            "insert into task_messages (task_id, role, text, ts) values (?, 'system', ?, ?)",
            (task_id, note, now),
        )?;
        Ok(true)
    }) {
        Ok(true) => {
            match state.db.get_task(task_id) {
                Ok(Some(task)) => state.broadcast(&json!({
                    "type": "task.changed", "task": task_to_json(state, &task)
                })),
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, task_id, "could not read changed task"),
            }
            true
        }
        Ok(false) => false,
        Err(error) => {
            tracing::warn!(%error, task_id, "watchdog task transition failed");
            false
        }
    }
}

/// Store the reading at its original sample time and return the flat event payload's quota.
pub fn record_polled_quota(
    state: &RpcState,
    worker_id: &str,
    snapshot: &RunQuotaSnapshot,
    source: &str,
    now: i64,
) -> Result<Value, String> {
    let source = match source {
        "cli" => QuotaSource::Cli,
        "config-cache" => QuotaSource::ConfigCache,
        "stream" => QuotaSource::Stream,
        _ => QuotaSource::Unknown,
    };
    let quota = QuotaSnapshot {
        worker_id: worker_id.to_owned(),
        sampled_at: snapshot.sampled_at,
        source,
        windows: snapshot
            .windows
            .iter()
            .map(|window| QuotaWindow {
                id: window.id.clone(),
                label: window.label.clone(),
                percent: window.percent,
                group: window.group.clone(),
                resets_at: None,
                duration_ms: None,
            })
            .collect(),
        error: None,
        vendor_silent: None,
    };
    state
        .db
        .put_quota_snapshot(&quota)
        .map_err(|error| error.to_string())?;
    let dated = stamp_quota_freshness(quota, snapshot.stale, now);
    let flat = dated_quota_to_flat_json(&dated);
    state.broadcast(&json!({ "type": "quota.changed", "workerId": worker_id, "quota": flat }));
    Ok(flat)
}
