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

/// Persist a new human question in the `questions` table.
pub fn create_question(db: &Db, input: NewQuestionInput, now_ms: i64) -> Result<QuestionRecord> {
    if input.question.trim().is_empty() {
        return Err(WorkflowError::InvalidInput(
            "question text must not be empty".into(),
        ));
    }
    let id = input.id.unwrap_or_else(|| new_id("q"));
    let deadline_at = input.wait_ms.map(|w| now_ms + clamp_wait_ms(w));

    db.write(|tx| {
        tx.execute(
            "insert into questions
                (id, session_id, run_id, task_id, project_id, origin, kind, question,
                 header, options_json, asked_at, deadline_at, action_json)
             values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
        parked_at: None,
        action_json: input.action_json,
    })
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
                "select id, session_id, run_id, task_id, project_id, origin, kind, question,
                        header, options_json, asked_at, deadline_at, answered_at, answer_json,
                        answered_by, parked_at, action_json
                   from questions
                  where answered_at is null
                  order by asked_at asc, id asc",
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

/// Record an answer for an open question. Returns `false` if already answered or missing.
pub fn answer_question(
    db: &Db,
    id: &str,
    answer_json: &str,
    answered_by: &str,
    now_ms: i64,
) -> Result<bool> {
    let changed = db.write(|tx| {
        Ok(tx.execute(
            "update questions
                set answer_json = ?, answered_by = ?, answered_at = ?
              where id = ? and answered_at is null",
            (answer_json, answered_by, now_ms, id),
        )?)
    })?;
    Ok(changed > 0)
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
