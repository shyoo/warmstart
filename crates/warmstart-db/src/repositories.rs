use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{de::DeserializeOwned, Serialize};
use warmstart_protocol::{QuotaSnapshot, QuotaWindow};

use crate::{Db, DbError};

macro_rules! placeholder {
    ($_:ident) => {
        ", ?"
    };
}

// Each entity exposes its complete stored row, with optional fields mapped to SQL NULL.
// JSON columns stay as stored text so updates can round-trip legacy blobs and unknown keys.
macro_rules! entity {
    (
        $record:ident, $new:ident, $table:ident, $get:ident, $insert:ident, $update:ident,
        required { $first:ident: $first_type:ty, $($required:ident: $required_type:ty,)* }
        stored { $($stored:ident: $stored_type:ty,)* }
    ) => {
        #[derive(Debug, Clone, PartialEq)]
        pub struct $record {
            pub id: String,
            pub $first: $first_type,
            $(pub $required: $required_type,)*
            $(pub $stored: $stored_type,)*
        }

        /// Insert fields. SQLite supplies defaults for the remaining columns.
        #[derive(Debug, Clone, PartialEq)]
        pub struct $new {
            pub id: String,
            pub $first: $first_type,
            $(pub $required: $required_type,)*
        }

        impl $record {
            pub fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
                Ok(Self {
                    id: row.get("id")?,
                    $first: row.get(stringify!($first))?,
                    $($required: row.get(stringify!($required))?,)*
                    $($stored: row.get(stringify!($stored))?,)*
                })
            }
        }

        impl Db {
            pub fn $get(&self, id: &str) -> Result<Option<$record>, DbError> {
                self.read(|connection| {
                    let mut query = connection.prepare_cached(
                        concat!("select * from ", stringify!($table), " where id = ?")
                    )?;
                    Ok(query.query_row([id], $record::from_row).optional()?)
                })
            }

            pub fn $insert(&self, row: &$new) -> Result<$record, DbError> {
                self.write(|tx| {
                    let mut insert = tx.prepare_cached(concat!(
                        "insert into ", stringify!($table), " (id, ", stringify!($first),
                        $(", ", stringify!($required),)* ") values (?, ?",
                        $(placeholder!($required),)* ") returning *"
                    ))?;
                    Ok(insert.query_row(params![
                        &row.id,
                        &row.$first,
                        $(&row.$required,)*
                    ], $record::from_row)?)
                })
            }

            /// Replace the stored fields of an existing row in place. Returns false if it is absent.
            pub fn $update(&self, row: &$record) -> Result<bool, DbError> {
                self.write(|tx| {
                    let mut update = tx.prepare_cached(concat!(
                        "update ", stringify!($table), " set ", stringify!($first), " = ?",
                        $(", ", stringify!($required), " = ?",)*
                        $(", ", stringify!($stored), " = ?",)*
                        " where id = ?"
                    ))?;
                    Ok(update.execute(params![
                        &row.$first,
                        $(&row.$required,)*
                        $(&row.$stored,)*
                        &row.id,
                    ])? != 0)
                })
            }
        }
    }
}

entity! {
    Project, NewProject, projects, get_project, insert_project, update_project,
    required {
        name: String,
        root: String,
        vcs: String,
        created_at: i64,
    }
    stored {
        config_json: String,
        config_path: Option<String>,
        archived_at: Option<i64>,
        sort_order: i64,
        deleted_at: Option<i64>,
    }
}

entity! {
    Task, NewTask, tasks, get_task, insert_task, update_task,
    required {
        seq: i64,
        title: String,
        status: String,
        created_by_json: String,
        mandate_json: String,
        budget_json: String,
        created_at: i64,
        updated_at: i64,
        project_id: Option<String>,
        parent_task_id: Option<String>,
        not_before: Option<i64>,
        deadline: Option<i64>,
    }
    stored {
        priority: String,
        lineage_depth: i64,
        assignee: Option<String>,
        assignee_hint: Option<String>,
        requires_json: String,
        constraints_json: String,
        verification: String,
        preemptible: bool,
        est_tokens: Option<i64>,
        cancel_json: Option<String>,
        handoff_note: Option<String>,
        branch: Option<String>,
        deleted_at: Option<i64>,
        objective_json: Option<String>,
        kind: String,
        hold_reason: Option<String>,
        finish_policy: String,
        finish_asked_at: Option<i64>,
        session_sharing: String,
        conflict_asked_at: Option<i64>,
        completion_mode: String,
        hold_until: Option<i64>,
        quota_override_until: Option<i64>,
        title_summary: Option<String>,
        auto_compact: String,
        resolve_retry_asked_at: Option<i64>,
        landed_base_sha: Option<String>,
        landed_head_sha: Option<String>,
        quality_review_id: Option<String>,
        quality_reviewer: Option<String>,
        quality_review_score: Option<f64>,
        quality_review_at: Option<i64>,
        quality_review_count: i64,
        landing_target: Option<String>,
        child_defaults_json: Option<String>,
        quota_preempt_json: Option<String>,
        stats_excluded: bool,
        non_gradable: bool,
        branch_unit: Option<i64>,
        debate_json: Option<String>,
        workspace_mode: String,
        land_after_turn: Option<String>,
        epoch_policy_json: Option<String>,
        recurring_task_id: Option<String>,
    }
}

entity! {
    RecurringTask, NewRecurringTask, recurring_tasks, get_recurring_task, insert_recurring_task, update_recurring_task,
    required {
        seq: i64,
        title: String,
        prompt: String,
        schedule_json: String,
        created_at: i64,
        updated_at: i64,
        project_id: Option<String>,
        next_run_at: Option<i64>,
    }
    stored {
        kind: String,
        priority: String,
        finish_policy: String,
        workspace_mode: String,
        constraints_json: String,
        mandate_json: String,
        budget_json: String,
        timezone: String,
        enabled: bool,
        overlap_policy: String,
        missed_policy: String,
        last_run_at: Option<i64>,
        last_task_id: Option<String>,
        last_status: Option<String>,
        last_note: Option<String>,
        run_count: i64,
        max_runs: Option<i64>,
        created_by_json: String,
        deleted_at: Option<i64>,
    }
}

entity! {
    Run, NewRun, runs, get_run, insert_run, update_run,
    required {
        worker_id: String,
        started_at: i64,
        task_id: Option<String>,
        project_id: Option<String>,
        session_id: Option<String>,
        adapter_id: Option<String>,
        model: Option<String>,
    }
    stored {
        ended_at: Option<i64>,
        outcome: Option<String>,
        quota_unverified: bool,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
        cache_write_tokens: i64,
        cost_model_id: Option<String>,
        note: Option<String>,
        objective_json: Option<String>,
        quota_before_json: Option<String>,
        quota_after_json: Option<String>,
        started_warm: Option<bool>,
        trunk_sha_before: Option<String>,
        prompt: Option<String>,
        plan_id: Option<String>,
        plan_raw: Option<String>,
        plan_source: Option<String>,
        kind: String,
        list_usd: Option<f64>,
        on_overage: Option<bool>,
        overage_status: Option<String>,
        activity_json: Option<String>,
        trunk_dirty_before_json: Option<String>,
        pricing_override_json: Option<String>,
        epoch_id: Option<String>,
    }
}

entity! {
    Worker, NewWorker, workers, get_worker, insert_worker, update_worker,
    required {
        adapter_id: String,
        label: String,
        isolation_root: String,
        created_at: i64,
    }
    stored {
        enabled: bool,
        human_occupied: bool,
        max_concurrent: i64,
        identity_json: Option<String>,
        policy_json: String,
        retired_at: Option<i64>,
        role: String,
        health_json: Option<String>,
        default_model: Option<String>,
        default_effort: Option<String>,
        default_models_json: Option<String>,
        default_efforts_json: Option<String>,
        sort_order: i64,
        grading_model: Option<String>,
        grading_enabled: bool,
        routable_models_json: Option<String>,
        credits_json: Option<String>,
        credits_intent_json: Option<String>,
        grading_effort: Option<String>,
        summarising_model: Option<String>,
        unattended_authority: Option<String>,
        model_classes_json: Option<String>,
        model_efforts_json: Option<String>,
        model_routes_json: Option<String>,
        judgment_model: Option<String>,
        judgment_effort: Option<String>,
        summarising_effort: Option<String>,
        outage_json: Option<String>,
        pricing_override_json: Option<String>,
        orchestrator_presets_json: Option<String>,
        quota_pacing_json: Option<String>,
    }
}

entity! {
    Session, NewSession, sessions, get_session, insert_session, update_session,
    required {
        worker_id: String,
        adapter_id: String,
        transport: String,
        cwd: String,
        state: String,
        started_at: i64,
        project_id: Option<String>,
        model: Option<String>,
        effort: Option<String>,
    }
    stored {
        pid: Option<i64>,
        transcript_path: Option<String>,
        context_tokens: Option<i64>,
        last_request_started_at: Option<i64>,
        cache_expires_at: Option<i64>,
        tokens_since_compact: i64,
        closed_at: Option<i64>,
        purpose: String,
        clock_move: Option<String>,
        clock_move_at: Option<i64>,
        clock_move_attempts: i64,
        clock_move_context: Option<i64>,
        vendor_session_id: Option<String>,
        current_branch: Option<String>,
    }
}

entity! {
    TaskEpoch, NewTaskEpoch, task_epochs, get_task_epoch, insert_task_epoch, update_task_epoch,
    required {
        task_id: String,
        epoch_num: i64,
        status: String,
        trigger: String,
        started_at: i64,
    }
    stored {
        session_id: Option<String>,
        trigger_context_tokens: Option<i64>,
        threshold_tokens: Option<i64>,
        handoff_brief: Option<String>,
        handoff_source: Option<String>,
        rollout_requested_at: Option<i64>,
        ended_at: Option<i64>,
    }
}

const UPSERT_QUOTA_SAMPLE: &str = "
    insert into quota_samples
        (worker_id, window_id, label, percent, resets_at, source, error, sampled_at,
         window_group, vendor_silent)
    values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
    on conflict(worker_id, window_id, sampled_at) do update set
        label = excluded.label, percent = excluded.percent, resets_at = excluded.resets_at,
        source = excluded.source, error = excluded.error, window_group = excluded.window_group,
        vendor_silent = excluded.vendor_silent";

impl Db {
    /// Write the whole sample atomically. The baseline persists quota windows by account,
    /// window ID and sample time. It has no column for a window's duration.
    pub fn put_quota_snapshot(&self, snapshot: &QuotaSnapshot) -> Result<(), DbError> {
        use warmstart_protocol::QuotaSource;
        let source = match snapshot.source {
            QuotaSource::Cli => "cli",
            QuotaSource::ConfigCache => "config-cache",
            QuotaSource::Stream => "stream",
            QuotaSource::Unknown => "unknown",
        };
        self.write(|tx| {
            // A retry may replace a failed reading with windows or change the set of windows.
            // Keep rows with matching IDs so their identity and order are stable.
            let mut upsert = tx.prepare_cached(UPSERT_QUOTA_SAMPLE)?;
            let window_ids = if snapshot.windows.is_empty() {
                upsert.execute((
                    &snapshot.worker_id,
                    "",
                    "",
                    0.0,
                    None::<i64>,
                    source,
                    &snapshot.error,
                    snapshot.sampled_at,
                    None::<&str>,
                    snapshot.vendor_silent.filter(|silent| *silent),
                ))?;
                vec![""]
            } else {
                for window in &snapshot.windows {
                    upsert.execute((
                        &snapshot.worker_id,
                        &window.id,
                        &window.label,
                        window.percent,
                        window.resets_at,
                        source,
                        &snapshot.error,
                        snapshot.sampled_at,
                        &window.group,
                        None::<bool>,
                    ))?;
                }
                snapshot
                    .windows
                    .iter()
                    .map(|window| window.id.as_str())
                    .collect()
            };
            tx.execute(
                "delete from quota_samples
                 where worker_id = ? and sampled_at = ? and window_id not in
                    (select value from json_each(?))",
                (
                    &snapshot.worker_id,
                    snapshot.sampled_at,
                    serde_json::to_string(&window_ids)?,
                ),
            )?;
            Ok(())
        })
    }

    pub fn quota_snapshot(
        &self,
        worker_id: &str,
        sampled_at: i64,
    ) -> Result<Option<QuotaSnapshot>, DbError> {
        self.read(|connection| read_quota_snapshot(connection, worker_id, Some(sampled_at)))
    }

    pub fn latest_quota_snapshot(&self, worker_id: &str) -> Result<Option<QuotaSnapshot>, DbError> {
        self.read(|connection| read_quota_snapshot(connection, worker_id, None))
    }

    pub fn put_setting<T: Serialize + ?Sized>(
        &self,
        key: &str,
        value: &T,
        updated_at: i64,
    ) -> Result<(), DbError> {
        let value = serde_json::to_string(value)?;
        self.write(|tx| {
            tx.execute(
                "insert into settings (key, value, updated_at) values (?, ?, ?)
                 on conflict(key) do update set value = excluded.value, updated_at = excluded.updated_at",
                (key, &value, updated_at),
            )?;
            Ok(())
        })
    }

    pub fn get_setting<T: DeserializeOwned>(&self, key: &str) -> Result<Option<(T, i64)>, DbError> {
        self.read(|connection| {
            let mut query = connection
                .prepare_cached("select value, updated_at from settings where key = ?")?;
            let entry = query
                .query_row([key], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))
                .optional()?;
            entry
                .map(|(json, updated_at)| Ok((serde_json::from_str(&json)?, updated_at)))
                .transpose()
        })
    }

    pub fn delete_setting(&self, key: &str) -> Result<bool, DbError> {
        self.write(|tx| Ok(tx.execute("delete from settings where key = ?", [key])? != 0))
    }

    pub fn list_task_epochs(&self, task_id: &str) -> Result<Vec<TaskEpoch>, DbError> {
        self.read(|connection| {
            let mut query = connection.prepare_cached(
                "select * from task_epochs where task_id = ? order by epoch_num asc",
            )?;
            let mut rows = query.query_map([task_id], TaskEpoch::from_row)?;
            let mut out = Vec::new();
            for row in &mut rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn active_task_epoch(&self, task_id: &str) -> Result<Option<TaskEpoch>, DbError> {
        self.read(|connection| {
            let mut query = connection.prepare_cached(
                "select * from task_epochs
                  where task_id = ? and status in ('active', 'rolling_out')
                  order by epoch_num desc
                  limit 1",
            )?;
            Ok(query.query_row([task_id], TaskEpoch::from_row).optional()?)
        })
    }

    pub fn latest_task_epoch(&self, task_id: &str) -> Result<Option<TaskEpoch>, DbError> {
        self.read(|connection| {
            let mut query = connection.prepare_cached(
                "select * from task_epochs
                  where task_id = ?
                  order by epoch_num desc
                  limit 1",
            )?;
            Ok(query.query_row([task_id], TaskEpoch::from_row).optional()?)
        })
    }

    pub fn next_recurring_seq(&self) -> Result<i64, DbError> {
        self.read(|connection| {
            let next: i64 = connection.query_row(
                "select coalesce(max(seq), 0) + 1 from recurring_tasks",
                [],
                |row| row.get(0),
            )?;
            Ok(next)
        })
    }

    pub fn get_recurring_task_by_seq(&self, seq: i64) -> Result<Option<RecurringTask>, DbError> {
        self.read(|connection| {
            let mut query = connection.prepare_cached(
                "select * from recurring_tasks where seq = ? and deleted_at is null limit 1",
            )?;
            Ok(query.query_row([seq], RecurringTask::from_row).optional()?)
        })
    }

    pub fn list_recurring_tasks(
        &self,
        project_id: Option<&str>,
        include_disabled: bool,
    ) -> Result<Vec<RecurringTask>, DbError> {
        self.read(|connection| {
            let mut sql = String::from("select * from recurring_tasks where deleted_at is null");
            if !include_disabled {
                sql.push_str(" and enabled = 1");
            }
            if project_id.is_some() {
                sql.push_str(" and project_id = ?");
            }
            sql.push_str(" order by seq asc");
            let mut stmt = connection.prepare(&sql)?;
            let mut out = Vec::new();
            if let Some(pid) = project_id {
                let mut rows = stmt.query_map([pid], RecurringTask::from_row)?;
                for row in &mut rows {
                    out.push(row?);
                }
            } else {
                let mut rows = stmt.query_map([], RecurringTask::from_row)?;
                for row in &mut rows {
                    out.push(row?);
                }
            }
            Ok(out)
        })
    }

    pub fn list_due_recurring_tasks(&self, now_ms: i64) -> Result<Vec<RecurringTask>, DbError> {
        self.read(|connection| {
            let mut stmt = connection.prepare_cached(
                "select * from recurring_tasks
                  where deleted_at is null
                    and enabled = 1
                    and next_run_at is not null
                    and next_run_at <= ?
                  order by next_run_at asc, seq asc",
            )?;
            let mut out = Vec::new();
            let mut rows = stmt.query_map([now_ms], RecurringTask::from_row)?;
            for row in &mut rows {
                out.push(row?);
            }
            Ok(out)
        })
    }
}

fn read_quota_snapshot(
    connection: &Connection,
    worker_id: &str,
    sampled_at: Option<i64>,
) -> Result<Option<QuotaSnapshot>, DbError> {
    use warmstart_protocol::QuotaSource;
    let mut query = connection.prepare_cached(
        "select window_id, label, percent, resets_at, window_group, sampled_at, source, error, vendor_silent
         from quota_samples
         where worker_id = ?1 and sampled_at = coalesce(?2, (
             select max(sampled_at) from quota_samples where worker_id = ?1
         ))
         order by id",
    )?;
    let mut rows = query.query((worker_id, sampled_at))?;
    let Some(first) = rows.next()? else {
        return Ok(None);
    };
    let mut snapshot = QuotaSnapshot {
        worker_id: worker_id.to_owned(),
        windows: Vec::new(),
        sampled_at: first.get(5)?,
        source: match first.get::<_, String>(6)?.as_str() {
            "cli" => QuotaSource::Cli,
            "config-cache" => QuotaSource::ConfigCache,
            "stream" => QuotaSource::Stream,
            _ => QuotaSource::Unknown,
        },
        error: first.get(7)?,
        vendor_silent: first.get(8)?,
    };
    let mut row = first;
    loop {
        let id: String = row.get(0)?;
        if !id.is_empty() {
            snapshot.windows.push(QuotaWindow {
                id,
                label: row.get(1)?,
                percent: row.get(2)?,
                resets_at: row.get(3)?,
                group: row.get(4)?,
                duration_ms: None,
            });
        }
        let Some(next) = rows.next()? else { break };
        row = next;
    }
    Ok(Some(snapshot))
}
