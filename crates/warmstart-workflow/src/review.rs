//! Cross-adapter peer quality review selector, rubric v1.0 scoring, and persistence.
//!
//! Ported from `src/shared/review.ts`, `src/daemon/review.ts`, `src/daemon/reviewer.ts`,
//! and `src/daemon/qualitysql.ts`.
//!
//! **Invariants (`AGENTS.md`):**
//! - Excluded by **adapter** (`adapter_id`), never by account/worker.
//! - No eligible peer means no review (never self-graded).
//! - No path may write a score that could not name its non-author reviewer.
//! - Composite score is computed strictly from stored rubric dimension weights, never read from
//!   model prose; `None` when nothing was scored (never `0.0`).

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use warmstart_db::Db;

use crate::{new_id, Result, WorkflowError};

/// Active rubric version stored on every review row.
pub const RUBRIC_VERSION: &str = "1.0";

/// Exact seven rubric v1.0 dimensions and weights from `src/shared/review.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDimension {
    RequirementFidelity,
    Correctness,
    Tests,
    CodebaseFit,
    ScopeDiscipline,
    Maintainability,
    SelfSufficiency,
}

impl ReviewDimension {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RequirementFidelity => "requirement_fidelity",
            Self::Correctness => "correctness",
            Self::Tests => "tests",
            Self::CodebaseFit => "codebase_fit",
            Self::ScopeDiscipline => "scope_discipline",
            Self::Maintainability => "maintainability",
            Self::SelfSufficiency => "self_sufficiency",
        }
    }

    pub fn weight_v1_0(self) -> f64 {
        match self {
            Self::RequirementFidelity => 0.20,
            Self::Correctness => 0.20,
            Self::Tests => 0.15,
            Self::CodebaseFit => 0.15,
            Self::ScopeDiscipline => 0.10,
            Self::Maintainability => 0.10,
            Self::SelfSufficiency => 0.10,
        }
    }
}

pub const RUBRIC_DIMENSIONS: [ReviewDimension; 7] = [
    ReviewDimension::RequirementFidelity,
    ReviewDimension::Correctness,
    ReviewDimension::Tests,
    ReviewDimension::CodebaseFit,
    ReviewDimension::ScopeDiscipline,
    ReviewDimension::Maintainability,
    ReviewDimension::SelfSufficiency,
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DimensionScore {
    /// `0.0..=10.0`, or `None` when the dimension does not apply (never `0.0` for unknown).
    pub score: Option<f64>,
    #[serde(default)]
    pub rationale: String,
}

pub type ReviewScores = HashMap<ReviewDimension, DimensionScore>;

/// Compute the weighted mean over non-null dimensions, rounded to 1 decimal place.
/// Returns `None` when no dimension was scored or the rubric version is unknown.
pub fn composite(scores: &ReviewScores, rubric_version: &str) -> Option<f64> {
    if rubric_version != RUBRIC_VERSION {
        return None;
    }
    let mut weighted = 0.0f64;
    let mut total = 0.0f64;
    for dim in RUBRIC_DIMENSIONS {
        let Some(entry) = scores.get(&dim) else {
            continue;
        };
        let Some(score) = entry.score else {
            continue;
        };
        let weight = dim.weight_v1_0();
        weighted += weight * score;
        total += weight;
    }
    if total == 0.0 {
        return None;
    }
    Some(((weighted / total) * 10.0).round() / 10.0)
}

/// One adapter's contribution to a task's non-failed work runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthorContribution {
    pub adapter_id: String,
    pub model: Option<String>,
    pub runs: usize,
    pub last_at: i64,
    pub tokens: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskAuthorship {
    pub authors: Vec<AuthorContribution>,
    pub author_adapters: HashSet<String>,
    pub subject_adapter: String,
    pub subject_model: Option<String>,
    pub mixed: bool,
}

/// Capability facts needed to decide if an adapter may act as a peer reviewer.
/// Never branch on adapter name — pass capability facts here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdapterReviewCapability {
    pub adapter_id: String,
    pub has_read_only_mode: bool,
    pub supports_stream_transport: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateRejection {
    pub worker_id: String,
    pub adapter_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectedReviewer {
    pub worker_id: String,
    pub adapter_id: String,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PendingReviewInput {
    pub id: Option<String>,
    pub task_id: String,
    pub run_id: String,
    pub reviewer_worker_id: String,
    pub reviewer_adapter: String,
    pub reviewer_model: Option<String>,
    pub base_sha: Option<String>,
    pub head_sha: Option<String>,
    pub blinded: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityReviewRecord {
    pub id: String,
    pub task_id: String,
    pub run_id: String,
    pub reviewer_worker_id: String,
    pub reviewer_adapter: String,
    pub reviewer_model: Option<String>,
    pub subject_adapter: String,
    pub subject_model: Option<String>,
    pub mixed_authorship: bool,
    pub authorship_json: String,
    pub base_sha: Option<String>,
    pub head_sha: Option<String>,
    pub scores_json: Option<String>,
    pub composite: Option<f64>,
    pub summary: Option<String>,
    pub notable_json: String,
    pub status: String,
    pub failure_reason: Option<String>,
    pub rubric_version: String,
    pub blinded: bool,
    pub blinding_leak: bool,
    pub created_at: i64,
    pub completed_at: Option<i64>,
}

/// Exact SQL from `src/daemon/qualitysql.ts` (`TASK_QUALITY_RECOMPUTE_SQL`), scoped to one task.
const TASK_QUALITY_RECOMPUTE_SQL: &str = "
  update tasks
     set quality_review_score = (
           select round(avg(score), 1) from (
             select q.composite as score from quality_reviews q
              where q.task_id = tasks.id and q.status = 'complete' and q.composite is not null
             union all
             select m.score from manual_reviews m where m.task_id = tasks.id
           )
         ),
         quality_review_count = (
           (select count(q.composite) from quality_reviews q
             where q.task_id = tasks.id and q.status = 'complete' and q.composite is not null)
           + (select count(*) from manual_reviews m where m.task_id = tasks.id)
         ),
         quality_review_at = (
           select max(at) from (
             select q.completed_at as at from quality_reviews q
              where q.task_id = tasks.id and q.status = 'complete' and q.composite is not null
             union all
             select m.created_at from manual_reviews m where m.task_id = tasks.id
           )
         ),
         quality_review_id = (
           select q.id from quality_reviews q
            where q.task_id = tasks.id and q.status = 'complete' and q.composite is not null
            order by q.completed_at desc limit 1
         ),
         quality_reviewer = (
           select q.reviewer_adapter from quality_reviews q
            where q.task_id = tasks.id and q.status = 'complete' and q.composite is not null
            order by q.completed_at desc limit 1
         )
   where id = ?";

/// Compute authorship from non-failed `kind = 'work'` runs for `task_id`.
pub fn authorship_of(db: &Db, task_id: &str) -> Result<Option<TaskAuthorship>> {
    let rows = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select coalesce(r.adapter_id, w.adapter_id) as adapter_id,
                    r.model,
                    r.started_at,
                    (r.input_tokens + r.output_tokens) as tokens
               from runs r
               left join workers w on w.id = r.worker_id
              where r.task_id = ?
                and r.kind = 'work'
                and (r.outcome is null or r.outcome != 'failed')
              order by r.started_at asc",
        )?;
        let mut rs = stmt.query((task_id,))?;
        let mut out = Vec::new();
        while let Some(row) = rs.next()? {
            let adapter_id: Option<String> = row.get(0)?;
            let model: Option<String> = row.get(1)?;
            let started_at: i64 = row.get(2)?;
            let tokens: i64 = row.get(3)?;
            if let Some(aid) = adapter_id.filter(|s| !s.trim().is_empty()) {
                out.push((aid, model, started_at, tokens));
            }
        }
        Ok(out)
    })?;

    if rows.is_empty() {
        return Ok(None);
    }

    let mut by_adapter: HashMap<String, AuthorContribution> = HashMap::new();
    for (adapter_id, model, started_at, tokens) in rows {
        let entry = by_adapter
            .entry(adapter_id.clone())
            .or_insert_with(|| AuthorContribution {
                adapter_id,
                model: None,
                runs: 0,
                last_at: started_at,
                tokens: 0,
            });
        entry.runs += 1;
        entry.tokens += tokens.max(0);
        if started_at >= entry.last_at {
            entry.last_at = started_at;
            if model.is_some() {
                entry.model = model;
            }
        }
    }

    let mut authors: Vec<AuthorContribution> = by_adapter.into_values().collect();
    authors.sort_by(|a, b| {
        b.tokens
            .cmp(&a.tokens)
            .then_with(|| b.runs.cmp(&a.runs))
            .then_with(|| b.last_at.cmp(&a.last_at))
            .then_with(|| a.adapter_id.cmp(&b.adapter_id))
    });

    let author_adapters: HashSet<String> =
        authors.iter().map(|a| a.adapter_id.clone()).collect();
    let subject = &authors[0];
    let mixed = author_adapters.len() > 1;

    Ok(Some(TaskAuthorship {
        subject_adapter: subject.adapter_id.clone(),
        subject_model: subject.model.clone(),
        author_adapters,
        authors,
        mixed,
    }))
}

/// Adapters that already hold a completed, scored review on `task_id`.
pub fn graded_adapters_of(db: &Db, task_id: &str) -> Result<HashSet<String>> {
    let adapters = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select distinct reviewer_adapter
               from quality_reviews
              where task_id = ?
                and status = 'complete'
                and composite is not null",
        )?;
        let mut rows = stmt.query((task_id,))?;
        let mut set = HashSet::new();
        while let Some(row) = rows.next()? {
            set.insert(row.get::<_, String>(0)?);
        }
        Ok(set)
    })?;
    Ok(adapters)
}

/// Select an eligible cross-adapter peer reviewer for `task_id`.
///
/// Hard exclusion is by **`adapter_id`**, never by worker/account: another account on the
/// same adapter is always excluded. When no eligible peer remains, returns
/// [`WorkflowError::NoEligibleReviewer`] with the exact rejection list — never self-grades.
pub fn select_peer_reviewer(
    db: &Db,
    task_id: &str,
    capabilities: &HashMap<String, AdapterReviewCapability>,
    blocked_workers: &HashMap<String, String>,
) -> Result<SelectedReviewer> {
    let authorship = authorship_of(db, task_id)?
        .ok_or_else(|| WorkflowError::InvalidInput("task has no authored work runs".into()))?;
    let graded = graded_adapters_of(db, task_id)?;

    let workers = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select id, adapter_id, enabled, grading_enabled, retired_at,
                    coalesce(grading_model, default_model),
                    coalesce(grading_effort, default_effort)
               from workers
              order by sort_order asc, id asc",
        )?;
        let mut rows = stmt.query(())?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, bool>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ));
        }
        Ok(out)
    })?;

    let mut rejections = Vec::new();
    for (id, adapter_id, enabled, grading_enabled, retired_at, model, effort) in workers {
        if retired_at.is_some() {
            rejections.push(CandidateRejection {
                worker_id: id,
                adapter_id,
                reason: "retired".into(),
            });
            continue;
        }
        if !enabled {
            rejections.push(CandidateRejection {
                worker_id: id,
                adapter_id,
                reason: "disabled".into(),
            });
            continue;
        }
        if !grading_enabled {
            rejections.push(CandidateRejection {
                worker_id: id,
                adapter_id,
                reason: "grading_disabled".into(),
            });
            continue;
        }
        // HARD INVARIANT: exclude by adapter, NEVER by account.
        if authorship.author_adapters.contains(&adapter_id) {
            rejections.push(CandidateRejection {
                worker_id: id,
                adapter_id,
                reason: "author_adapter".into(),
            });
            continue;
        }
        if graded.contains(&adapter_id) {
            rejections.push(CandidateRejection {
                worker_id: id,
                adapter_id,
                reason: "already_graded".into(),
            });
            continue;
        }
        match capabilities.get(&adapter_id) {
            None => {
                rejections.push(CandidateRejection {
                    worker_id: id,
                    adapter_id,
                    reason: "no_read_only_mode".into(),
                });
                continue;
            }
            Some(cap) if !cap.has_read_only_mode => {
                rejections.push(CandidateRejection {
                    worker_id: id,
                    adapter_id,
                    reason: "no_read_only_mode".into(),
                });
                continue;
            }
            Some(cap) if !cap.supports_stream_transport => {
                rejections.push(CandidateRejection {
                    worker_id: id,
                    adapter_id,
                    reason: "no_stream_transport".into(),
                });
                continue;
            }
            Some(_) => {}
        }
        if let Some(block_reason) = blocked_workers.get(&id) {
            rejections.push(CandidateRejection {
                worker_id: id,
                adapter_id,
                reason: block_reason.clone(),
            });
            continue;
        }

        return Ok(SelectedReviewer {
            worker_id: id,
            adapter_id,
            model,
            effort,
        });
    }

    Err(WorkflowError::NoEligibleReviewer(rejections))
}

fn validate_reviewer_not_author(
    db: &Db,
    task_id: &str,
    reviewer_worker_id: &str,
    reviewer_adapter: &str,
) -> Result<TaskAuthorship> {
    if reviewer_worker_id.trim().is_empty() {
        return Err(WorkflowError::InvalidInput(
            "reviewer_worker_id must not be empty".into(),
        ));
    }
    if reviewer_adapter.trim().is_empty() {
        return Err(WorkflowError::InvalidInput(
            "reviewer_adapter must not be empty".into(),
        ));
    }
    let authorship = authorship_of(db, task_id)?
        .ok_or_else(|| WorkflowError::InvalidInput("task has no authored work runs".into()))?;
    if authorship.author_adapters.contains(reviewer_adapter) {
        return Err(WorkflowError::Forbidden(format!(
            "a quality review never grades its own author adapter ('{reviewer_adapter}')"
        )));
    }
    Ok(authorship)
}

/// Create a pending peer quality review row, enforcing non-empty reviewer identity and
/// cross-adapter author exclusion at write time.
pub fn create_pending_review(
    db: &Db,
    input: PendingReviewInput,
    now_ms: i64,
) -> Result<QualityReviewRecord> {
    let authorship = validate_reviewer_not_author(
        db,
        &input.task_id,
        &input.reviewer_worker_id,
        &input.reviewer_adapter,
    )?;

    let id = input.id.unwrap_or_else(|| new_id("qrev"));
    let authorship_json = serde_json::to_string(&authorship.authors)?;

    db.write(|tx| {
        tx.execute(
            "insert into quality_reviews
                (id, task_id, run_id, reviewer_worker_id, reviewer_adapter, reviewer_model,
                 subject_adapter, subject_model, mixed_authorship, authorship_json,
                 base_sha, head_sha, status, rubric_version, blinded, created_at)
             values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?, ?)",
            (
                &id,
                &input.task_id,
                &input.run_id,
                &input.reviewer_worker_id,
                &input.reviewer_adapter,
                &input.reviewer_model,
                &authorship.subject_adapter,
                &authorship.subject_model,
                if authorship.mixed { 1i64 } else { 0i64 },
                &authorship_json,
                &input.base_sha,
                &input.head_sha,
                RUBRIC_VERSION,
                if input.blinded { 1i64 } else { 0i64 },
                now_ms,
            ),
        )?;
        Ok(())
    })?;

    get_review(db, &id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("quality review {id} missing after insert")))
}

/// Fetch a single quality review row by ID.
pub fn get_review(db: &Db, review_id: &str) -> Result<Option<QualityReviewRecord>> {
    let record = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select id, task_id, run_id, reviewer_worker_id, reviewer_adapter, reviewer_model,
                    subject_adapter, subject_model, mixed_authorship, authorship_json,
                    base_sha, head_sha, scores_json, composite, summary, notable_json,
                    status, failure_reason, rubric_version, blinded, blinding_leak,
                    created_at, completed_at
               from quality_reviews
              where id = ?",
        )?;
        let mut rows = stmt.query((review_id,))?;
        if let Some(row) = rows.next()? {
            Ok(Some(QualityReviewRecord {
                id: row.get(0)?,
                task_id: row.get(1)?,
                run_id: row.get(2)?,
                reviewer_worker_id: row.get(3)?,
                reviewer_adapter: row.get(4)?,
                reviewer_model: row.get(5)?,
                subject_adapter: row.get(6)?,
                subject_model: row.get(7)?,
                mixed_authorship: row.get::<_, i64>(8)? != 0,
                authorship_json: row.get(9)?,
                base_sha: row.get(10)?,
                head_sha: row.get(11)?,
                scores_json: row.get(12)?,
                composite: row.get(13)?,
                summary: row.get(14)?,
                notable_json: row.get(15)?,
                status: row.get(16)?,
                failure_reason: row.get(17)?,
                rubric_version: row.get(18)?,
                blinded: row.get::<_, i64>(19)? != 0,
                blinding_leak: row.get::<_, i64>(20)? != 0,
                created_at: row.get(21)?,
                completed_at: row.get(22)?,
            }))
        } else {
            Ok(None)
        }
    })?;
    Ok(record)
}

/// Complete a pending peer review with rubric dimension scores, computing the composite
/// strictly from stored weights and recomputing the task's headline quality summary.
pub fn complete_review(
    db: &Db,
    review_id: &str,
    scores: &ReviewScores,
    summary: &str,
    notable: &[String],
    blinding_leak: bool,
    now_ms: i64,
) -> Result<QualityReviewRecord> {
    let existing = get_review(db, review_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("quality review {review_id}")))?;
    // Re-verify write-time invariant before persisting a score.
    validate_reviewer_not_author(
        db,
        &existing.task_id,
        &existing.reviewer_worker_id,
        &existing.reviewer_adapter,
    )?;

    for (dim, entry) in scores {
        if let Some(s) = entry.score {
            if !(0.0..=10.0).contains(&s) || !s.is_finite() {
                return Err(WorkflowError::InvalidInput(format!(
                    "score for {:?} must be finite in 0..=10, got {s}",
                    dim.as_str()
                )));
            }
        }
    }

    let score = composite(scores, &existing.rubric_version).ok_or_else(|| {
        WorkflowError::InvalidInput(
            "cannot complete review with no scored dimensions; use refuse_review instead".into(),
        )
    })?;
    let scores_json = serde_json::to_string(scores)?;
    let notable_json = serde_json::to_string(notable)?;

    db.write(|tx| {
        tx.execute(
            "update quality_reviews
                set scores_json = ?,
                    composite = ?,
                    summary = ?,
                    notable_json = ?,
                    status = 'complete',
                    failure_reason = null,
                    blinding_leak = ?,
                    completed_at = ?
              where id = ?",
            (
                &scores_json,
                score,
                summary,
                &notable_json,
                if blinding_leak { 1i64 } else { 0i64 },
                now_ms,
                review_id,
            ),
        )?;
        tx.execute(TASK_QUALITY_RECOMPUTE_SQL, (&existing.task_id,))?;
        Ok(())
    })?;

    get_review(db, review_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("quality review {review_id}")))
}

fn mark_review_terminal(
    db: &Db,
    review_id: &str,
    status: &str,
    reason: &str,
    now_ms: i64,
) -> Result<()> {
    let existing = get_review(db, review_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("quality review {review_id}")))?;
    db.write(|tx| {
        tx.execute(
            "update quality_reviews
                set status = ?, failure_reason = ?, composite = null, completed_at = ?
              where id = ?",
            (status, reason, now_ms, review_id),
        )?;
        tx.execute(TASK_QUALITY_RECOMPUTE_SQL, (&existing.task_id,))?;
        Ok(())
    })?;
    Ok(())
}

/// Mark a review refused (never records a numeric composite).
pub fn refuse_review(db: &Db, review_id: &str, reason: &str, now_ms: i64) -> Result<()> {
    mark_review_terminal(db, review_id, "refused", reason, now_ms)
}

/// Cancel an in-flight review (never a verdict on the task).
pub fn cancel_review(db: &Db, review_id: &str, reason: &str, now_ms: i64) -> Result<()> {
    mark_review_terminal(db, review_id, "cancelled", reason, now_ms)
}

/// Withdraw all pending/complete peer reviews for `task_id` and recompute task quality.
pub fn revoke_reviews(db: &Db, task_id: &str, reason: &str, now_ms: i64) -> Result<usize> {
    let revoked = db.write(|tx| {
        let count = tx.execute(
            "update quality_reviews
                set status = 'revoked', failure_reason = ?, completed_at = coalesce(completed_at, ?)
              where task_id = ? and status in ('pending', 'complete')",
            (reason, now_ms, task_id),
        )?;
        tx.execute(TASK_QUALITY_RECOMPUTE_SQL, (task_id,))?;
        Ok(count)
    })?;
    Ok(revoked)
}

/// Recompute `tasks.quality_review_*` columns from `quality_reviews` and `manual_reviews`.
pub fn recompute_task_quality(db: &Db, task_id: &str) -> Result<()> {
    db.write(|tx| {
        tx.execute(TASK_QUALITY_RECOMPUTE_SQL, (task_id,))?;
        Ok(())
    })?;
    Ok(())
}
