//! Human question persistence and lifecycle.
//!
//! Ported from `src/daemon/questions.ts`.

use serde::{Deserialize, Serialize};
use warmstart_db::Db;

use crate::{new_id, Result, WorkflowError};

/// Minimum wait duration for a held human question (5 seconds).
pub const MIN_WAIT_MS: i64 = 5_000;
/// Maximum wait duration for a held human question (30 minutes).
pub const MAX_WAIT_MS: i64 = 1_800_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionRecord {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    pub project_id: Option<String>,
    pub origin: String,
    pub kind: String,
    pub question: String,
    pub header: Option<String>,
    pub options_json: Option<String>,
    pub asked_at: i64,
    pub deadline_at: Option<i64>,
    pub answered_at: Option<i64>,
    pub answer_json: Option<String>,
    pub answered_by: Option<String>,
    pub parked_at: Option<i64>,
    pub action_json: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewQuestionInput {
    pub id: Option<String>,
    pub session_id: String,
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    pub project_id: Option<String>,
    pub origin: String,
    pub kind: String,
    pub question: String,
    pub header: Option<String>,
    pub options_json: Option<String>,
    pub wait_ms: Option<i64>,
    pub action_json: Option<String>,
}

/// Clamp a caller-supplied question wait duration into `[MIN_WAIT_MS, MAX_WAIT_MS]`.
pub fn clamp_wait_ms(wait_ms: i64) -> i64 {
    wait_ms.clamp(MIN_WAIT_MS, MAX_WAIT_MS)
}

/// Persist a new human question in the `questions` table with explicit `deadline_at` and `parked_at`.
pub fn create_question_with_timing(
    db: &Db,
    input: NewQuestionInput,
    deadline_at: Option<i64>,
    parked_at: Option<i64>,
    now_ms: i64,
) -> Result<QuestionRecord> {
    if input.question.trim().is_empty() {
        return Err(WorkflowError::InvalidInput(
            "question text must not be empty".into(),
        ));
    }
    let id = input.id.unwrap_or_else(|| new_id("q"));

    db.write(|tx| {
        tx.execute(
            "insert into questions
                (id, session_id, run_id, task_id, project_id, origin, kind, question,
                 header, options_json, asked_at, deadline_at, parked_at, action_json)
             values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            (
                &id,
                &input.session_id,
                &input.run_id,
                &input.task_id,
                &input.project_id,
                &input.origin,
                &input.kind,
                &input.question,
                &input.header,
                &input.options_json,
                now_ms,
                deadline_at,
                parked_at,
                &input.action_json,
            ),
        )?;
        Ok(())
    })?;

    Ok(QuestionRecord {
        id,
        session_id: input.session_id,
        run_id: input.run_id,
        task_id: input.task_id,
        project_id: input.project_id,
        origin: input.origin,
        kind: input.kind,
        question: input.question,
        header: input.header,
        options_json: input.options_json,
        asked_at: now_ms,
        deadline_at,
        answered_at: None,
        answer_json: None,
        answered_by: None,
        parked_at,
        action_json: input.action_json,
    })
}

/// Persist a new human question in the `questions` table.
pub fn create_question(db: &Db, input: NewQuestionInput, now_ms: i64) -> Result<QuestionRecord> {
    let deadline_at = input.wait_ms.map(|w| now_ms + clamp_wait_ms(w));
    create_question_with_timing(db, input, deadline_at, None, now_ms)
}

/// Fetch a single question by ID.
pub fn get_question(db: &Db, id: &str) -> Result<Option<QuestionRecord>> {
    let record = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select id, session_id, run_id, task_id, project_id, origin, kind, question,
                    header, options_json, asked_at, deadline_at, answered_at, answer_json,
                    answered_by, parked_at, action_json
               from questions where id = ?",
        )?;
        let mut rows = stmt.query((id,))?;
        if let Some(row) = rows.next()? {
            Ok(Some(QuestionRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                run_id: row.get(2)?,
                task_id: row.get(3)?,
                project_id: row.get(4)?,
                origin: row.get(5)?,
                kind: row.get(6)?,
                question: row.get(7)?,
                header: row.get(8)?,
                options_json: row.get(9)?,
                asked_at: row.get(10)?,
                deadline_at: row.get(11)?,
                answered_at: row.get(12)?,
                answer_json: row.get(13)?,
                answered_by: row.get(14)?,
                parked_at: row.get(15)?,
                action_json: row.get(16)?,
            }))
        } else {
            Ok(None)
        }
    })?;
    Ok(record)
}

/// List unanswered questions, optionally scoped to a single task.
pub fn open_questions(db: &Db, task_id: Option<&str>) -> Result<Vec<QuestionRecord>> {
    let records = db.read(|conn| {
        let mut out = Vec::new();
        if let Some(tid) = task_id {
            let mut stmt = conn.prepare(
                "select id, session_id, run_id, task_id, project_id, origin, kind, question,
                        header, options_json, asked_at, deadline_at, answered_at, answer_json,
                        answered_by, parked_at, action_json
                   from questions
                  where task_id = ? and answered_at is null
                  order by asked_at asc, id asc",
            )?;
            let mut rows = stmt.query((tid,))?;
            while let Some(row) = rows.next()? {
                out.push(QuestionRecord {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    run_id: row.get(2)?,
                    task_id: row.get(3)?,
                    project_id: row.get(4)?,
                    origin: row.get(5)?,
                    kind: row.get(6)?,
                    question: row.get(7)?,
                    header: row.get(8)?,
                    options_json: row.get(9)?,
                    asked_at: row.get(10)?,
                    deadline_at: row.get(11)?,
                    answered_at: row.get(12)?,
                    answer_json: row.get(13)?,
                    answered_by: row.get(14)?,
                    parked_at: row.get(15)?,
                    action_json: row.get(16)?,
                });
            }
        } else {
            let mut stmt = conn.prepare(
                "select q.id, q.session_id, q.run_id, q.task_id, q.project_id, q.origin, q.kind,
                        q.question, q.header, q.options_json, q.asked_at, q.deadline_at,
                        q.answered_at, q.answer_json, q.answered_by, q.parked_at, q.action_json
                   from questions q
                   left join tasks t on q.task_id = t.id
                  where q.answered_at is null
                    and (q.task_id is null or (t.deleted_at is null and t.status not in ('completed', 'cancelled')))
                  order by q.asked_at asc, q.id asc",
            )?;
            let mut rows = stmt.query(())?;
            while let Some(row) = rows.next()? {
                out.push(QuestionRecord {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    run_id: row.get(2)?,
                    task_id: row.get(3)?,
                    project_id: row.get(4)?,
                    origin: row.get(5)?,
                    kind: row.get(6)?,
                    question: row.get(7)?,
                    header: row.get(8)?,
                    options_json: row.get(9)?,
                    asked_at: row.get(10)?,
                    deadline_at: row.get(11)?,
                    answered_at: row.get(12)?,
                    answer_json: row.get(13)?,
                    answered_by: row.get(14)?,
                    parked_at: row.get(15)?,
                    action_json: row.get(16)?,
                });
            }
        }
        Ok(out)
    })?;
    Ok(records)
}

/// List unanswered questions belonging to a specific session.
pub fn open_questions_for_session(db: &Db, session_id: &str) -> Result<Vec<QuestionRecord>> {
    let records = db.read(|conn| {
        let mut out = Vec::new();
        let mut stmt = conn.prepare(
            "select id, session_id, run_id, task_id, project_id, origin, kind, question,
                    header, options_json, asked_at, deadline_at, answered_at, answer_json,
                    answered_by, parked_at, action_json
               from questions
              where session_id = ? and answered_at is null
              order by asked_at asc, id asc",
        )?;
        let mut rows = stmt.query((session_id,))?;
        while let Some(row) = rows.next()? {
            out.push(QuestionRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                run_id: row.get(2)?,
                task_id: row.get(3)?,
                project_id: row.get(4)?,
                origin: row.get(5)?,
                kind: row.get(6)?,
                question: row.get(7)?,
                header: row.get(8)?,
                options_json: row.get(9)?,
                asked_at: row.get(10)?,
                deadline_at: row.get(11)?,
                answered_at: row.get(12)?,
                answer_json: row.get(13)?,
                answered_by: row.get(14)?,
                parked_at: row.get(15)?,
                action_json: row.get(16)?,
            });
        }
        Ok(out)
    })?;
    Ok(records)
}

/// Mark an unanswered question as parked for asynchronous human reply.
pub fn park_question(db: &Db, id: &str, now_ms: i64) -> Result<bool> {
    let changed = db.write(|tx| {
        Ok(tx.execute(
            "update questions set parked_at = coalesce(parked_at, ?)
              where id = ? and answered_at is null",
            (now_ms, id),
        )?)
    })?;
    Ok(changed > 0)
}

/// Record an answer for an open question, optionally marking `parked_at` when no live waiter took it.
pub fn answer_question_with_park(
    db: &Db,
    id: &str,
    answer_json: &str,
    answered_by: &str,
    mark_parked: bool,
    now_ms: i64,
) -> Result<bool> {
    let changed = db.write(|tx| {
        if mark_parked {
            Ok(tx.execute(
                "update questions
                    set answer_json = ?, answered_by = ?, answered_at = ?,
                        parked_at = coalesce(parked_at, ?)
                  where id = ? and answered_at is null",
                (answer_json, answered_by, now_ms, now_ms, id),
            )?)
        } else {
            Ok(tx.execute(
                "update questions
                    set answer_json = ?, answered_by = ?, answered_at = ?
                  where id = ? and answered_at is null",
                (answer_json, answered_by, now_ms, id),
            )?)
        }
    })?;
    Ok(changed > 0)
}

/// Record an answer for an open question. Returns `false` if already answered or missing.
pub fn answer_question(
    db: &Db,
    id: &str,
    answer_json: &str,
    answered_by: &str,
    now_ms: i64,
) -> Result<bool> {
    answer_question_with_park(db, id, answer_json, answered_by, false, now_ms)
}

/// Void a single open question with a system reason.
pub fn void_question(db: &Db, id: &str, reason: &str, now_ms: i64) -> Result<bool> {
    let answer_json = serde_json::json!({ "optionIds": [], "text": reason }).to_string();
    let changed = db.write(|tx| {
        Ok(tx.execute(
            "update questions
                set answered_at = ?, answered_by = 'system', answer_json = ?
              where id = ? and answered_at is null",
            (now_ms, &answer_json, id),
        )?)
    })?;
    Ok(changed > 0)
}

/// Recover orphaned unlinked questions from matching runs and void dangling questions on settled
/// tasks or taskless parked questions. Returns `(relinked_count, voided_count)`.
pub fn sweep_settled_task_questions(db: &Db, now_ms: i64) -> Result<(usize, usize)> {
    // Pass 1: relink open questions with task_id IS NULL via their session's most recent run.
    let orphans = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select id, session_id, question
               from questions
              where answered_at is null and task_id is null",
        )?;
        let mut out = Vec::new();
        let mut rows = stmt.query(())?;
        while let Some(row) = rows.next()? {
            out.push((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ));
        }
        Ok(out)
    })?;

    let mut relinked = 0usize;
    for (q_id, session_id, question_text) in orphans {
        let found_run = db.read(|conn| {
            let mut stmt = conn.prepare(
                "select id, task_id, project_id
                   from runs
                  where session_id = ? and task_id is not null
                  order by started_at desc
                  limit 1",
            )?;
            let mut rows = stmt.query((&session_id,))?;
            if let Some(row) = rows.next()? {
                Ok(Some((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                )))
            } else {
                Ok(None)
            }
        })?;
        let Some((run_id, task_id, project_id)) = found_run else {
            continue;
        };
        let short_q: String = question_text.chars().take(300).collect();
        let hold_reason = format!("the agent asked and is waiting on you: {short_q}");
        let did_relink = db.write(|tx| {
            let changed = tx.execute(
                "update questions
                    set run_id = coalesce(run_id, ?),
                        task_id = ?,
                        project_id = coalesce(project_id, ?),
                        parked_at = coalesce(parked_at, ?)
                  where id = ? and answered_at is null and task_id is null",
                (&run_id, &task_id, &project_id, now_ms, &q_id),
            )?;
            if changed > 0 {
                // At startup no live session survives restart; if the task is still marked running,
                // move it to awaiting_human so the UI surfaces the question rather than "Thinking...".
                tx.execute(
                    "update tasks
                        set status = 'awaiting_human',
                            assignee = 'human',
                            hold_reason = coalesce(hold_reason, ?),
                            updated_at = ?
                      where id = ? and status = 'running'",
                    (&hold_reason, now_ms, &task_id),
                )?;
            }
            Ok(changed > 0)
        })?;
        if did_relink {
            relinked += 1;
        }
    }

    // Pass 2: void open questions on settled/deleted tasks or parked taskless questions.
    let dangling = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select q.id, q.task_id
               from questions q
               left join tasks t on q.task_id = t.id
              where q.answered_at is null
                and (t.status in ('completed', 'cancelled')
                     or t.deleted_at is not null
                     or (q.task_id is null and q.parked_at is not null))",
        )?;
        let mut out = Vec::new();
        let mut rows = stmt.query(())?;
        while let Some(row) = rows.next()? {
            out.push((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?));
        }
        Ok(out)
    })?;

    let mut voided = 0usize;
    for (q_id, task_id) in dangling {
        let reason = if task_id.is_some() {
            "task settled"
        } else {
            "no task to carry the answer"
        };
        if void_question(db, &q_id, reason, now_ms)? {
            voided += 1;
        }
    }

    Ok((relinked, voided))
}

/// Void every open question belonging to `task_id` (used when a task is deleted).
pub fn void_for_task(db: &Db, task_id: &str, now_ms: i64) -> Result<usize> {
    let changed = db.write(|tx| {
        Ok(tx.execute(
            "update questions
                set answered_at = ?, answered_by = 'system:deleted', answer_json = 'null'
              where task_id = ? and answered_at is null",
            (now_ms, task_id),
        )?)
    })?;
    Ok(changed)
}
