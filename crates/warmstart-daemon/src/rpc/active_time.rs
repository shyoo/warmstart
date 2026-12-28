//! Agent time derived from work runs and their recorded human waits.

use std::collections::HashMap;

use super::RpcState;

pub const RESTART_REAP_NOTE: &str = "orchestratord restarted";

type Wait = (i64, Option<i64>);
pub(super) type RunWaits = HashMap<String, Vec<Wait>>;

#[derive(Clone, Copy, Default)]
pub(super) struct TaskTiming {
    pub first_run_at: Option<i64>,
    pub last_run_ended_at: Option<i64>,
    pub active_ms: i64,
    pub active_since: Option<i64>,
}

impl TaskTiming {
    pub fn total_at(self, now: i64) -> i64 {
        self.active_ms + self.active_since.map_or(0, |since| (now - since).max(0))
    }
}

pub(super) type TaskTimings = HashMap<String, TaskTiming>;

struct RunSpan {
    id: String,
    started_at: i64,
    ended_at: Option<i64>,
    last_sign_at: Option<Option<i64>>,
}

fn merge_waits(waits: &[Wait], from: i64, to: i64) -> Vec<(i64, i64)> {
    let mut clamped: Vec<(i64, i64)> = waits
        .iter()
        .map(|&(wf, wt)| (wf.max(from), wt.unwrap_or(to).min(to)))
        .filter(|&(wf, wt)| wt > wf)
        .collect();
    clamped.sort_by_key(|&(wf, _)| wf);
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (wf, wt) in clamped {
        if let Some(last) = merged.last_mut() {
            if wf <= last.1 {
                last.1 = last.1.max(wt);
                continue;
            }
        }
        merged.push((wf, wt));
    }
    merged
}

pub(super) fn blocked_ms(waits: &[Wait], started_at: i64, end: i64) -> i64 {
    merge_waits(waits, started_at, end)
        .iter()
        .map(|&(a, b)| b - a)
        .sum()
}

pub(super) fn load_run_waits(state: &RpcState, run_ids: &[String]) -> RunWaits {
    let mut waits_by_run: RunWaits = HashMap::new();
    for chunk in run_ids.chunks(400) {
        let ids_json = serde_json::to_string(chunk).unwrap_or_else(|_| "[]".to_string());
        let _ = state.db.read(|conn| {
            let mut stmt = conn.prepare(
                "select run_id, asked_at as from_ts,
                        case
                          when answered_at is not null and parked_at is not null
                            then min(answered_at, parked_at)
                          else coalesce(answered_at, parked_at)
                        end as to_ts
                   from questions
                  where run_id in (select value from json_each(?1))
                  union all
                 select run_id, asked_at as from_ts, answered_at as to_ts
                   from approvals
                  where run_id in (select value from json_each(?1))",
            )?;
            let mut list = stmt.query((&ids_json,))?;
            while let Some(r) = list.next()? {
                let run_id: String = r.get(0)?;
                let from_ts: i64 = r.get(1)?;
                let to_ts: Option<i64> = r.get(2)?;
                waits_by_run
                    .entry(run_id)
                    .or_default()
                    .push((from_ts, to_ts));
            }
            Ok(())
        });
    }

    waits_by_run
}

/// Read in batches so boards and Statistics share one calculation without a query per task.
pub(super) fn timing_for_tasks(state: &RpcState, task_ids: &[&str], now: i64) -> TaskTimings {
    let mut spans_by_task: HashMap<String, Vec<RunSpan>> = HashMap::new();
    let mut all_run_ids: Vec<String> = Vec::new();
    for chunk in task_ids.chunks(400) {
        let ids_json = serde_json::to_string(chunk).unwrap_or_else(|_| "[]".to_string());
        let _ = state.db.read(|conn| {
            let mut stmt = conn.prepare(
                "select r.id, r.task_id, r.started_at, r.ended_at, r.note,
                        case when r.note = ?1 then (
                          select max(t.ts) from turns t
                           where t.session_id = r.session_id
                             and t.ts >= r.started_at
                             and (r.ended_at is null or t.ts <= r.ended_at)
                        ) end as last_sign_at
                   from runs r
                  where r.task_id in (select value from json_each(?2))
                    and r.kind = 'work'
                  order by r.started_at, r.rowid",
            )?;
            let mut list = stmt.query((RESTART_REAP_NOTE, &ids_json))?;
            while let Some(r) = list.next()? {
                let id: String = r.get(0)?;
                let task_id: String = r.get(1)?;
                let started_at: i64 = r.get(2)?;
                let ended_at: Option<i64> = r.get(3)?;
                let note: Option<String> = r.get(4)?;
                let last_sign_raw: Option<i64> = r.get(5)?;
                let last_sign_at = if note.as_deref() == Some(RESTART_REAP_NOTE) {
                    Some(last_sign_raw)
                } else {
                    None
                };
                all_run_ids.push(id.clone());
                spans_by_task.entry(task_id).or_default().push(RunSpan {
                    id,
                    started_at,
                    ended_at,
                    last_sign_at,
                });
            }
            Ok(())
        });
    }

    let waits_by_run = load_run_waits(state, &all_run_ids);
    spans_by_task
        .into_iter()
        .map(|(id, runs)| {
            let timing = timing_for_runs(&runs, &waits_by_run, now);
            (id, timing)
        })
        .collect()
}

fn timing_for_runs(runs: &[RunSpan], waits_by_run: &RunWaits, now: i64) -> TaskTiming {
    let mut timing = TaskTiming {
        first_run_at: runs.first().map(|run| run.started_at),
        last_run_ended_at: runs.last().and_then(|run| run.ended_at),
        ..TaskTiming::default()
    };
    for run in runs {
        // A restart may close a run long after its last recorded activity.
        let ended_at = match (run.ended_at, run.last_sign_at) {
            (None, _) => None,
            (Some(end), None) => Some(end),
            (Some(_), Some(Some(last))) => Some(last),
            (Some(_), Some(None)) => continue,
        };
        let end = ended_at.unwrap_or(now);
        if end < run.started_at {
            continue;
        }
        let raw = waits_by_run.get(&run.id).map(Vec::as_slice).unwrap_or(&[]);
        let served = blocked_ms(raw, run.started_at, end);
        if ended_at.is_some() || raw.iter().any(|&(from, to)| to.is_none() && from <= now) {
            // The ongoing wait is counted through now, so the snapshot stays frozen.
            timing.active_ms += end - run.started_at - served;
        } else if timing.active_since.is_none() {
            timing.active_since = Some(run.started_at + served);
        } else {
            // If the data contains two live runs, account for both at this snapshot and tick once.
            timing.active_ms += end - run.started_at - served;
        }
    }
    timing
}
