//! Atomic task splitting, delegation authority/token enforcement, tier/model policy checks,
//! and single-fire delegation settlement reporting.
//!
//! Ported from `src/daemon/split.ts` and `src/daemon/delegation.ts`.

use std::collections::HashSet;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use warmstart_core::modelclass::default_model_class;
use warmstart_core::modeltags::{as_tier_tag, clean_tags, tag_key};
use warmstart_db::{Db, Task};
use warmstart_protocol::{ModelClass, TaskStatus};

use crate::lifecycle::{is_settled, DependencyRequirement};
use crate::{new_id, parse_status, status_to_str, Result, WorkflowError};

/// Maximum fan-out cap for any split or delegation plan.
pub const MAX_SPLIT_PIECES: usize = 8;
/// Minimum pieces required for a non-delegation task split.
pub const MIN_SPLIT_PIECES: usize = 2;
/// Minimum pieces required for a delegation plan.
pub const MIN_DELEGATION_PIECES: usize = 1;
/// Default max lineage depth when a mandate does not specify one.
pub const DEFAULT_MAX_DEPTH: i64 = 3;

fn deserialize_allowed_tiers<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let val: Option<Value> = Option::deserialize(deserializer)?;
    let Some(Value::Array(arr)) = val else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            out.push(s.to_string());
        }
    }
    if out.is_empty() {
        Ok(None)
    } else {
        Ok(Some(out))
    }
}

fn deserialize_allowed_models<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let val: Option<Value> = Option::deserialize(deserializer)?;
    let Some(Value::Array(arr)) = val else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            out.push(s.to_string());
        } else if let Some(s) = item
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push(s.to_string());
        }
    }
    if out.is_empty() {
        Ok(None)
    } else {
        Ok(Some(out))
    }
}

fn model_class_tier_key(cls: ModelClass) -> &'static str {
    match cls {
        ModelClass::High => "high",
        ModelClass::Med => "med",
        ModelClass::Low => "low",
    }
}

fn model_class_tag(cls: ModelClass) -> String {
    match cls {
        ModelClass::High => as_tier_tag("High"),
        ModelClass::Med => as_tier_tag("Med"),
        ModelClass::Low => as_tier_tag("Low"),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mandate {
    #[serde(default)]
    pub allowed: Vec<String>,
    #[serde(default)]
    pub max_children: Option<usize>,
    #[serde(default)]
    pub max_depth: Option<i64>,
    #[serde(default)]
    pub delegation_token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_allowed_tiers")]
    pub allowed_tiers: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_allowed_models")]
    pub allowed_models: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegationChildDefaults {
    #[serde(default)]
    pub max_children: Option<usize>,
    #[serde(default)]
    pub allowed_tiers: Option<Vec<ModelClass>>,
    #[serde(default)]
    pub allowed_models: Option<Vec<String>>,
    #[serde(default)]
    pub worker: Option<String>,
    #[serde(default)]
    pub adapter: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub class: Option<ModelClass>,
    #[serde(default)]
    pub finish_policy: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitPiece {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    pub instruction: String,
    #[serde(default)]
    pub depends_on: Vec<usize>,
    #[serde(default)]
    pub worker: Option<String>,
    #[serde(default)]
    pub adapter: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub class: Option<ModelClass>,
    #[serde(default)]
    pub model_tags: Vec<String>,
    #[serde(default)]
    pub priority: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitPlan {
    pub pieces: Vec<SplitPiece>,
    #[serde(default)]
    pub delegation: bool,
    #[serde(default)]
    pub delegation_token: Option<String>,
    #[serde(default)]
    pub requested: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedPiece {
    pub title: String,
    pub instruction: String,
    pub depends_on: Vec<usize>,
    pub worker: Option<String>,
    pub adapter: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub class: Option<ModelClass>,
    pub priority: String,
    pub constraints_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidatedSplit {
    pub parent_id: String,
    pub delegation: bool,
    pub requested: bool,
    pub pieces: Vec<ResolvedPiece>,
    pub landing_target: Option<String>,
    pub max_children: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedSplit {
    pub parent_id: String,
    pub delegation_id: Option<String>,
    pub child_ids: Vec<String>,
    pub child_seqs: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegationRecord {
    pub id: String,
    pub task_id: String,
    pub child_ids: Vec<String>,
    pub requested: bool,
    pub created_at: i64,
    pub reported_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegationChildSummary {
    pub id: String,
    pub seq: i64,
    pub title: String,
    pub status: TaskStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegationStatus {
    pub delegation_id: String,
    pub total: usize,
    pub completed: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub active: usize,
    pub all_settled: bool,
    pub children: Vec<DelegationChildSummary>,
}

fn parse_mandate(raw: &str) -> Mandate {
    serde_json::from_str::<Mandate>(raw).unwrap_or_default()
}

fn parse_child_defaults(raw: Option<&str>) -> Option<DelegationChildDefaults> {
    raw.and_then(|s| serde_json::from_str::<DelegationChildDefaults>(s).ok())
}

fn normalize_instruction(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn derive_piece_title(instruction: &str, explicit: Option<&str>, index: usize) -> String {
    if let Some(title) = explicit.map(str::trim).filter(|t| !t.is_empty()) {
        return title.to_string();
    }
    let first_line = instruction.lines().next().unwrap_or("").trim();
    if first_line.is_empty() {
        return format!("Piece {}", index + 1);
    }
    let mut chars = first_line.chars();
    let truncated: String = chars.by_ref().take(72).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn effective_allowed_tiers(
    mandate: &Mandate,
    child_defaults: Option<&DelegationChildDefaults>,
) -> Option<Vec<String>> {
    let cd_tiers: Option<Vec<String>> = child_defaults
        .and_then(|c| c.allowed_tiers.as_ref())
        .map(|list| list.iter().map(|t| model_class_tier_key(*t).to_string()).collect());
    match (mandate.allowed_tiers.as_ref(), cd_tiers.as_ref()) {
        (None, None) => None,
        (Some(m), None) => Some(m.iter().map(|t| tag_key(t)).collect()),
        (None, Some(c)) => Some(c.clone()),
        (Some(m), Some(c)) => Some(
            m.iter()
                .map(|t| tag_key(t))
                .filter(|k| c.contains(k))
                .collect(),
        ),
    }
}

fn effective_allowed_models(
    mandate: &Mandate,
    child_defaults: Option<&DelegationChildDefaults>,
) -> Option<Vec<String>> {
    let cd_models = child_defaults.and_then(|c| c.allowed_models.as_ref());
    match (mandate.allowed_models.as_ref(), cd_models) {
        (None, None) => None,
        (Some(m), None) => Some(m.clone()),
        (None, Some(c)) => Some(c.clone()),
        (Some(m), Some(c)) => {
            let c_lower: HashSet<String> = c.iter().map(|s| s.to_ascii_lowercase()).collect();
            Some(
                m.iter()
                    .filter(|s| c_lower.contains(&s.to_ascii_lowercase()))
                    .cloned()
                    .collect(),
            )
        }
    }
}

/// Check whether `parent` is authorized to delegate under its mandate, depth cap, and token.
pub fn delegation_refusal(
    parent: &Task,
    mandate: &Mandate,
    requested_token: Option<&str>,
    max_depth_override: Option<i64>,
) -> Option<String> {
    let has_authority = mandate.allowed.is_empty()
        || mandate
            .allowed
            .iter()
            .any(|a| matches!(a.as_str(), "spawn_tasks" | "delegate" | "split" | "*"));
    if !has_authority {
        return Some("parent mandate does not allow delegation".into());
    }

    let max_depth = max_depth_override
        .or(mandate.max_depth)
        .unwrap_or(DEFAULT_MAX_DEPTH);
    if parent.lineage_depth >= max_depth {
        return Some(format!(
            "lineage depth {} has reached delegation limit {}",
            parent.lineage_depth, max_depth
        ));
    }

    if let Some(expected) = mandate.delegation_token.as_deref() {
        match requested_token {
            Some(actual) if constant_time_eq(expected, actual) => {}
            _ => return Some("missing or invalid delegation token".into()),
        }
    }

    None
}

/// Check whether a piece's requested tier/model is permitted by the intersection of the
/// parent mandate and child defaults. Policy may never widen mandate authority.
pub fn delegation_target_refusal(
    piece: &SplitPiece,
    mandate: &Mandate,
    child_defaults: Option<&DelegationChildDefaults>,
) -> Option<String> {
    let allowed_tiers = effective_allowed_tiers(mandate, child_defaults);
    let allowed_models = effective_allowed_models(mandate, child_defaults);

    if let Some(tiers) = allowed_tiers.as_deref() {
        if let Some(cls) = piece.class {
            let key = model_class_tier_key(cls);
            if !tiers.iter().any(|t| t == key) {
                return Some(format!(
                    "requested model class {cls:?} is not permitted by delegation policy"
                ));
            }
        }
        for tag in &piece.model_tags {
            let key = tag_key(tag);
            if (matches!(key.as_str(), "high" | "med" | "low")
                || tag.to_ascii_lowercase().starts_with("tier:"))
                && !tiers.iter().any(|t| t == &key)
            {
                return Some(format!(
                    "requested tier tag '{tag}' is not permitted by delegation policy"
                ));
            }
        }
    }

    if let Some(model) = piece.model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
        if let Some(models) = allowed_models.as_deref() {
            let allowed = models.iter().any(|m| m.eq_ignore_ascii_case(model));
            if !allowed {
                return Some(format!(
                    "requested model '{model}' is not permitted by delegation policy"
                ));
            }
        }
        if let Some(tiers) = allowed_tiers.as_deref() {
            let inferred = default_model_class(Some(model));
            let key = model_class_tier_key(inferred);
            if !tiers.iter().any(|t| t == key) {
                return Some(format!(
                    "requested model '{model}' (class {inferred:?}) is not permitted by allowed tiers"
                ));
            }
        }
    }

    None
}

/// Validate a split or delegation plan against the parent task, mandate, DAG rules,
/// fan-out cap, and worker/adapter catalog without mutating the database.
pub fn validate_split(db: &Db, parent_id: &str, plan: &SplitPlan) -> Result<ValidatedSplit> {
    let parent = db
        .get_task(parent_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("task {parent_id}")))?;
    if parent.deleted_at.is_some() {
        return Err(WorkflowError::Conflict(format!(
            "cannot split deleted task {parent_id}"
        )));
    }
    let parent_status = parse_status(&parent.status)?;
    if is_settled(parent_status) {
        return Err(WorkflowError::Conflict(format!(
            "cannot split settled task {parent_id} ({})",
            status_to_str(parent_status)
        )));
    }

    let mandate = parse_mandate(&parent.mandate_json);
    let child_defaults = parse_child_defaults(parent.child_defaults_json.as_deref());
    let mut errors = Vec::new();

    if plan.delegation {
        if let Some(reason) =
            delegation_refusal(&parent, &mandate, plan.delegation_token.as_deref(), None)
        {
            errors.push(reason);
        }
    } else if parent.project_id.is_some() && parent.branch.as_deref().unwrap_or("").trim().is_empty()
    {
        errors.push("non-delegation split requires parent task to have a branch".into());
    }

    let min_pieces = if plan.delegation {
        MIN_DELEGATION_PIECES
    } else {
        MIN_SPLIT_PIECES
    };
    let effective_max = mandate
        .max_children
        .unwrap_or(MAX_SPLIT_PIECES)
        .min(
            child_defaults
                .as_ref()
                .and_then(|c| c.max_children)
                .unwrap_or(MAX_SPLIT_PIECES),
        )
        .min(MAX_SPLIT_PIECES);

    if plan.pieces.len() < min_pieces {
        errors.push(format!(
            "plan must include at least {min_pieces} piece(s), got {}",
            plan.pieces.len()
        ));
    }
    if plan.pieces.len() > effective_max {
        errors.push(format!(
            "plan exceeds fan-out cap of {effective_max} piece(s), got {}",
            plan.pieces.len()
        ));
    }

    let mut seen_instructions: HashSet<String> = HashSet::new();
    let mut resolved = Vec::with_capacity(plan.pieces.len());

    // Fetch worker catalog once for reference validation (matches by UUID or case-insensitive label).
    let workers = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select id, label, adapter_id, enabled, retired_at from workers",
        )?;
        let mut rows = stmt.query(())?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, bool>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ));
        }
        Ok(out)
    })?;

    for (i, piece) in plan.pieces.iter().enumerate() {
        let trimmed = piece.instruction.trim();
        if trimmed.is_empty() {
            errors.push(format!("piece {i}: instruction must not be empty"));
        } else {
            let norm = normalize_instruction(trimmed);
            if !seen_instructions.insert(norm) {
                errors.push(format!("piece {i}: duplicate instruction"));
            }
        }

        // Strictly backward-only dependency validation.
        let mut deps = Vec::new();
        let mut seen_dep = HashSet::new();
        for &dep in &piece.depends_on {
            if dep >= plan.pieces.len() {
                errors.push(format!(
                    "piece {i}: depends_on index {dep} is out of range (len {})",
                    plan.pieces.len()
                ));
            } else if dep == i {
                errors.push(format!("piece {i}: cannot depend on itself"));
            } else if dep > i {
                errors.push(format!(
                    "piece {i}: forward dependency on piece {dep} is not allowed (must be < {i})"
                ));
            } else if seen_dep.insert(dep) {
                deps.push(dep);
            }
        }

        // Validate worker reference if provided (by id or case-insensitive label).
        let mut resolved_worker_id: Option<String> = None;
        let worker_ref = piece
            .worker
            .as_deref()
            .or_else(|| child_defaults.as_ref().and_then(|c| c.worker.as_deref()))
            .map(str::trim)
            .filter(|w| !w.is_empty())
            .map(ToOwned::to_owned);
        if let Some(wref) = worker_ref.as_deref() {
            match workers
                .iter()
                .find(|(id, label, _, _, _)| id == wref || label.eq_ignore_ascii_case(wref))
            {
                None => errors.push(format!("piece {i}: unknown worker '{wref}'")),
                Some((id, _, _, enabled, retired_at)) => {
                    if retired_at.is_some() {
                        errors.push(format!("piece {i}: worker '{wref}' is retired"));
                    } else if !*enabled {
                        errors.push(format!("piece {i}: worker '{wref}' is disabled"));
                    } else {
                        resolved_worker_id = Some(id.clone());
                    }
                }
            }
        }

        // Validate adapter reference if provided.
        let adapter_ref = piece
            .adapter
            .as_deref()
            .or_else(|| child_defaults.as_ref().and_then(|c| c.adapter.as_deref()))
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(ToOwned::to_owned);
        if let Some(aref) = adapter_ref.as_deref() {
            if !workers.is_empty()
                && !workers
                    .iter()
                    .any(|(_, _, aid, enabled, retired)| aid == aref && *enabled && retired.is_none())
            {
                errors.push(format!(
                    "piece {i}: no enabled non-retired worker matches adapter '{aref}'"
                ));
            }
        }

        if let Some(m) = piece.model.as_deref() {
            if m.trim().is_empty() {
                errors.push(format!("piece {i}: model must not be blank"));
            }
        }
        if let Some(e) = piece.effort.as_deref() {
            if e.trim().is_empty() {
                errors.push(format!("piece {i}: effort must not be blank"));
            }
        }

        let effective_class = piece
            .class
            .or_else(|| child_defaults.as_ref().and_then(|c| c.class));
        let mut combined_tags = piece.model_tags.clone();
        if let Some(cls) = effective_class {
            combined_tags.push(model_class_tag(cls));
        }
        let cleaned_tags = clean_tags(&combined_tags);

        let effective_piece = SplitPiece {
            title: piece.title.clone(),
            summary: piece.summary.clone(),
            instruction: trimmed.to_string(),
            depends_on: deps.clone(),
            worker: resolved_worker_id.or(worker_ref.clone()),
            adapter: adapter_ref.clone(),
            model: piece
                .model
                .as_deref()
                .or_else(|| child_defaults.as_ref().and_then(|c| c.model.as_deref()))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            effort: piece
                .effort
                .as_deref()
                .or_else(|| child_defaults.as_ref().and_then(|c| c.effort.as_deref()))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            class: effective_class,
            model_tags: cleaned_tags.clone(),
            priority: piece.priority.clone(),
        };

        if plan.delegation
            || mandate.allowed_tiers.is_some()
            || mandate.allowed_models.is_some()
        {
            if let Some(reason) =
                delegation_target_refusal(&effective_piece, &mandate, child_defaults.as_ref())
            {
                errors.push(format!("piece {i}: {reason}"));
            }
        }

        let mut constraints_map = serde_json::Map::new();
        if let Some(ref wid) = effective_piece.worker {
            constraints_map.insert("workerId".to_string(), Value::String(wid.clone()));
        }
        if let Some(ref aid) = effective_piece.adapter {
            constraints_map.insert("adapterId".to_string(), Value::String(aid.clone()));
        }
        if let Some(ref model) = effective_piece.model {
            constraints_map.insert("model".to_string(), Value::String(model.clone()));
        }
        if let Some(ref effort) = effective_piece.effort {
            constraints_map.insert("effort".to_string(), Value::String(effort.clone()));
        }
        if !cleaned_tags.is_empty() {
            constraints_map.insert("modelTags".to_string(), json!(cleaned_tags));
        }
        let constraints_json = serde_json::to_string(&Value::Object(constraints_map))?;

        let explicit_title = piece
            .summary
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(piece.title.as_deref());

        resolved.push(ResolvedPiece {
            title: derive_piece_title(trimmed, explicit_title, i),
            instruction: trimmed.to_string(),
            depends_on: deps,
            worker: effective_piece.worker,
            adapter: effective_piece.adapter,
            model: effective_piece.model,
            effort: effective_piece.effort,
            class: effective_piece.class,
            priority: piece
                .priority
                .clone()
                .unwrap_or_else(|| parent.priority.clone()),
            constraints_json,
        });
    }

    if !errors.is_empty() {
        return Err(WorkflowError::ValidationFailed(errors));
    }

    Ok(ValidatedSplit {
        parent_id: parent.id,
        delegation: plan.delegation,
        requested: plan.requested,
        pieces: resolved,
        landing_target: parent.branch,
        max_children: effective_max,
    })
}

/// Atomically validate and apply a split or delegation plan in a single SQLite transaction.
pub fn apply_split(
    db: &Db,
    parent_id: &str,
    plan: &SplitPlan,
    now_ms: i64,
) -> Result<AppliedSplit> {
    apply_split_inner(db, parent_id, plan, now_ms, None, || Ok(()))
}

/// A settlement watch may also request periodic progress. Zero disables the timer.
#[derive(Clone, Copy)]
pub struct WorkerWatch {
    pub progressive: bool,
    pub interval_minutes: i64,
}

pub fn arm_worker_watch(
    tx: &warmstart_db::Connection,
    task_id: &str,
    watch: WorkerWatch,
    now: i64,
) -> std::result::Result<(), warmstart_db::DbError> {
    let next = if watch.interval_minutes == 0 {
        i64::MAX
    } else {
        now + watch.interval_minutes * 60_000
    };
    tx.execute(
        "insert into delegation_brief_alarms
            (task_id, enabled, interval_minutes, early_on_settle, next_brief_at,
             created_at, updated_at, worker_watch, reported_settled_json)
         values (?1, 1, ?2, ?3, ?4, ?5, ?5, 1,
            (select json_group_array(id) from tasks where parent_task_id = ?1
             and deleted_at is null and status in ('completed', 'cancelled', 'failed')))
         on conflict(task_id) do update set enabled = 1, worker_watch = 1,
            interval_minutes = excluded.interval_minutes, early_on_settle = excluded.early_on_settle,
            next_brief_at = excluded.next_brief_at, updated_at = excluded.updated_at,
            reported_settled_json = excluded.reported_settled_json",
        (task_id, watch.interval_minutes, watch.progressive, next, now),
    )?;
    tx.execute(
        "update tasks set status = 'waiting_workers', hold_reason = null,
            hold_until = null, updated_at = ? where id = ?",
        (now, task_id),
    )?;
    Ok(())
}

pub fn apply_watched_split(
    db: &Db,
    parent_id: &str,
    plan: &SplitPlan,
    watch: WorkerWatch,
    now_ms: i64,
) -> Result<AppliedSplit> {
    apply_split_inner(db, parent_id, plan, now_ms, Some(watch), || Ok(()))
}

fn apply_split_inner<F>(
    db: &Db,
    parent_id: &str,
    plan: &SplitPlan,
    now_ms: i64,
    watch: Option<WorkerWatch>,
    before_commit_hook: F,
) -> Result<AppliedSplit>
where
    F: FnOnce() -> std::result::Result<(), warmstart_db::DbError>,
{
    let validated = validate_split(db, parent_id, plan)?;
    let parent = db
        .get_task(parent_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("task {parent_id}")))?;

    let child_ids: Vec<String> = (0..validated.pieces.len())
        .map(|_| new_id("task"))
        .collect();
    let delegation_id = if validated.delegation {
        Some(new_id("del"))
    } else {
        None
    };

    let finish_policy = if validated.delegation {
        "commit-and-verify"
    } else {
        "inherit"
    };

    let child_seqs = db.write(|tx| {
        let mut stmt = tx.prepare("select coalesce(max(seq), 0) from tasks")?;
        let mut rows = stmt.query(())?;
        let base_seq: i64 = match rows.next()? {
            Some(row) => row.get(0)?,
            None => 0,
        };
        drop(rows);
        drop(stmt);

        let mut seqs = Vec::with_capacity(validated.pieces.len());
        let child_depth = parent.lineage_depth + 1;
        let created_by = serde_json::to_string(&json!({
            "kind": "agent",
            "parentTaskId": parent.id,
        }))
        .unwrap_or_else(|_| r#"{"kind":"agent"}"#.to_string());

        for (i, piece) in validated.pieces.iter().enumerate() {
            let seq = base_seq + i as i64 + 1;
            let initial_status = if piece.depends_on.is_empty() {
                status_to_str(TaskStatus::Ready)
            } else {
                status_to_str(TaskStatus::Blocked)
            };

            tx.execute(
                "insert into tasks
                    (id, seq, title, status, created_by_json, mandate_json, budget_json,
                     created_at, updated_at, project_id, parent_task_id)
                 values (?, ?, ?, ?, ?, ?, '{}', ?, ?, ?, ?)",
                (
                    &child_ids[i],
                    seq,
                    &piece.title,
                    initial_status,
                    &created_by,
                    &parent.mandate_json,
                    now_ms,
                    now_ms,
                    &parent.project_id,
                    &parent.id,
                ),
            )?;
            tx.execute(
                "update tasks
                    set priority = ?, lineage_depth = ?, assignee_hint = ?,
                        requires_json = '[]', constraints_json = ?,
                        finish_policy = ?, landing_target = ?, kind = 'work'
                  where id = ?",
                (
                    &piece.priority,
                    child_depth,
                    &piece.worker,
                    &piece.constraints_json,
                    finish_policy,
                    &validated.landing_target,
                    &child_ids[i],
                ),
            )?;

            tx.execute(
                "insert into task_messages (task_id, role, text, ts, event)
                 values (?, 'human', ?, ?, 'instruction')",
                (&child_ids[i], &piece.instruction, now_ms),
            )?;
            seqs.push(seq);
        }

        // Intra-piece dependencies require `completed`.
        for (i, piece) in validated.pieces.iter().enumerate() {
            for &dep in &piece.depends_on {
                tx.execute(
                    "insert into task_deps (task_id, depends_on, require)
                     values (?, ?, ?)",
                    (
                        &child_ids[i],
                        &child_ids[dep],
                        DependencyRequirement::Completed.as_str(),
                    ),
                )?;
            }
        }

        // A watched split uses notifications so the parent can run between settlements.
        if watch.is_none() {
            for cid in &child_ids {
                tx.execute(
                    "insert into task_deps (task_id, depends_on, require) values (?, ?, ?)",
                    (&parent.id, cid, DependencyRequirement::Settled.as_str()),
                )?;
            }
        }

        if let Some(did) = delegation_id.as_deref() {
            let child_ids_json = serde_json::to_string(&child_ids)
                .unwrap_or_else(|_| "[]".to_string());
            tx.execute(
                "insert into delegations (id, task_id, child_ids_json, requested, created_at)
                 values (?, ?, ?, ?, ?)",
                (
                    did,
                    &parent.id,
                    &child_ids_json,
                    if validated.requested { 1i64 } else { 0i64 },
                    now_ms,
                ),
            )?;
            let listed = seqs
                .iter()
                .map(|s| format!("t{s}"))
                .collect::<Vec<_>>()
                .join(", ");
            let one = seqs.len() == 1;
            let headline = format!("Delegated to {listed}");
            let detail = format!(
                "{listed} {} committed and checked on {} own branch, cut from this one, and nothing is merged automatically. {}",
                if one { "is" } else { "are" },
                if one { "its" } else { "their" },
                if parent.kind == "conversation" {
                    "This conversation waits until every piece has settled — you can still write to it meanwhile — and then the agent is told how each turned out and reviews them."
                } else {
                    "This task waits for every piece to settle, then reviews and merges what came back."
                }
            );
            tx.execute(
                "insert into task_messages (task_id, role, text, ts, event, detail)
                 values (?, 'system', ?, ?, 'delegation.filed', ?)",
                (&parent.id, &headline, now_ms, &detail),
            )?;
        }

        before_commit_hook()?;

        if let Some(watch) = watch {
            arm_worker_watch(tx, &parent.id, watch, now_ms)?;
        } else if parent.kind != "conversation" {
            let hold_reason = if validated.delegation {
                let listed = seqs
                    .iter()
                    .map(|s| format!("t{s}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let plural = if seqs.len() == 1 { "" } else { "s" };
                Some(format!("waiting on {} delegated piece{plural} ({listed})", seqs.len()))
            } else {
                None
            };
            tx.execute(
                "update tasks set status = ?, hold_reason = coalesce(?, hold_reason), updated_at = ? where id = ?",
                (status_to_str(TaskStatus::Blocked), hold_reason, now_ms, &parent.id),
            )?;
        }

        Ok(seqs)
    })?;

    Ok(AppliedSplit {
        parent_id: validated.parent_id,
        delegation_id,
        child_ids,
        child_seqs,
    })
}

/// Ensure the parent task's mandate carries a delegation token, minting and persisting one if absent.
pub fn ensure_delegation_token(db: &Db, task_id: &str) -> Result<String> {
    let mut task = db
        .get_task(task_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("task {task_id}")))?;
    let mut mandate_val: Value =
        serde_json::from_str(&task.mandate_json).unwrap_or_else(|_| json!({}));
    if let Some(existing) = mandate_val
        .get("delegationToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Ok(existing.to_string());
    }
    let token = new_id("dtok");
    if let Some(obj) = mandate_val.as_object_mut() {
        obj.insert("delegationToken".into(), Value::String(token.clone()));
    } else {
        mandate_val = json!({ "delegationToken": token });
    }
    task.mandate_json = serde_json::to_string(&mandate_val)?;
    db.update_task(&task)?;
    Ok(token)
}

/// Verify a caller-supplied delegation token against the task's stored mandate.
pub fn verify_delegation_token(db: &Db, task_id: &str, token: &str) -> Result<bool> {
    let task = db
        .get_task(task_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("task {task_id}")))?;
    let mandate = parse_mandate(&task.mandate_json);
    match mandate.delegation_token.as_deref() {
        Some(expected) => Ok(constant_time_eq(expected, token)),
        None => Ok(false),
    }
}

/// Persist delegation child defaults, refusing any attempt to widen the parent's mandate.
pub fn set_delegation_policy(
    db: &Db,
    task_id: &str,
    policy: &DelegationChildDefaults,
) -> Result<DelegationChildDefaults> {
    let mut task = db
        .get_task(task_id)?
        .ok_or_else(|| WorkflowError::NotFound(format!("task {task_id}")))?;
    let mandate = parse_mandate(&task.mandate_json);

    let max_cap = mandate.max_children.unwrap_or(MAX_SPLIT_PIECES).min(MAX_SPLIT_PIECES);
    if let Some(requested_max) = policy.max_children {
        if requested_max > max_cap {
            return Err(WorkflowError::Forbidden(format!(
                "delegation policy max_children ({requested_max}) cannot widen mandate cap ({max_cap})"
            )));
        }
    }

    if let (Some(m_tiers), Some(p_tiers)) =
        (mandate.allowed_tiers.as_deref(), policy.allowed_tiers.as_deref())
    {
        for tier in p_tiers {
            let key = model_class_tier_key(*tier);
            if !m_tiers.iter().any(|t| tag_key(t) == key) {
                return Err(WorkflowError::Forbidden(format!(
                    "delegation policy tier {tier:?} cannot widen mandate allowed_tiers"
                )));
            }
        }
    }

    if let (Some(m_models), Some(p_models)) =
        (mandate.allowed_models.as_deref(), policy.allowed_models.as_deref())
    {
        for model in p_models {
            if !m_models.iter().any(|m| m.eq_ignore_ascii_case(model)) {
                return Err(WorkflowError::Forbidden(format!(
                    "delegation policy model '{model}' cannot widen mandate allowed_models"
                )));
            }
        }
    }

    task.child_defaults_json = Some(serde_json::to_string(policy)?);
    db.update_task(&task)?;
    Ok(policy.clone())
}

/// List all delegation records created by `task_id`.
pub fn delegations_for(db: &Db, task_id: &str) -> Result<Vec<DelegationRecord>> {
    let raw = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select id, task_id, child_ids_json, requested, created_at, reported_at
               from delegations
              where task_id = ?
              order by created_at asc, id asc",
        )?;
        let mut rows = stmt.query((task_id,))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<i64>>(5)?,
            ));
        }
        Ok(out)
    })?;

    Ok(raw
        .into_iter()
        .map(|(id, tid, cjson, req, created_at, reported_at)| DelegationRecord {
            id,
            task_id: tid,
            child_ids: serde_json::from_str(&cjson).unwrap_or_default(),
            requested: req != 0,
            created_at,
            reported_at,
        })
        .collect())
}

/// Find the delegation record containing `child_id`, if any.
pub fn delegation_of_child(db: &Db, child_id: &str) -> Result<Option<DelegationRecord>> {
    let child = db.get_task(child_id)?;
    let Some(parent_id) = child.and_then(|c| c.parent_task_id) else {
        return Ok(None);
    };
    Ok(delegations_for(db, &parent_id)?
        .into_iter()
        .find(|d| d.child_ids.iter().any(|id| id == child_id)))
}

/// Compute settlement progress for a delegation record.
pub fn delegation_status_for(db: &Db, delegation_id: &str) -> Result<DelegationStatus> {
    let row = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select id, child_ids_json from delegations where id = ?",
        )?;
        let mut rows = stmt.query((delegation_id,))?;
        if let Some(r) = rows.next()? {
            Ok(Some((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        } else {
            Ok(None)
        }
    })?;
    let Some((id, child_ids_json)) = row else {
        return Err(WorkflowError::NotFound(format!("delegation {delegation_id}")));
    };
    let child_ids: Vec<String> = serde_json::from_str(&child_ids_json).unwrap_or_default();

    let mut completed = 0usize;
    let mut failed = 0usize;
    let mut cancelled = 0usize;
    let mut active = 0usize;
    let mut children = Vec::with_capacity(child_ids.len());

    for cid in &child_ids {
        if let Some(task) = db.get_task(cid)? {
            let status = parse_status(&task.status)?;
            match status {
                TaskStatus::Completed => completed += 1,
                TaskStatus::Failed => failed += 1,
                TaskStatus::Cancelled => cancelled += 1,
                _ => active += 1,
            }
            children.push(DelegationChildSummary {
                id: task.id,
                seq: task.seq,
                title: task.title,
                status,
            });
        } else {
            cancelled += 1;
        }
    }

    let total = child_ids.len();
    Ok(DelegationStatus {
        delegation_id: id,
        total,
        completed,
        failed,
        cancelled,
        active,
        all_settled: active == 0,
        children,
    })
}

/// Atomically mark a delegation reported iff all children are settled and `reported_at IS NULL`.
/// Returns `Some(status)` strictly for the single winning compare-and-set caller.
pub fn report_delegation_if_settled(
    db: &Db,
    delegation_id: &str,
    now_ms: i64,
) -> Result<Option<DelegationStatus>> {
    let status = delegation_status_for(db, delegation_id)?;
    if !status.all_settled {
        return Ok(None);
    }
    let won = db.write(|tx| {
        Ok(tx.execute(
            "update delegations
                set reported_at = ?
              where id = ? and reported_at is null",
            (now_ms, delegation_id),
        )?)
    })?;
    if won == 1 {
        Ok(Some(status))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::{create_task, TaskCreateInput};
    use std::path::PathBuf;

    fn temp_db(name: &str) -> (Db, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "warmstart_wf_split_{name}_{}_{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let db = Db::open(&path).expect("open temp db");
        (db, path)
    }

    #[test]
    fn apply_split_rolls_back_atomically_on_mid_transaction_error() {
        let (db, path) = temp_db("rollback");
        db.insert_project(&warmstart_db::NewProject {
            id: "proj1".into(),
            name: "proj1".into(),
            root: ".".into(),
            vcs: "git".into(),
            created_at: 999,
        })
        .unwrap();
        let parent = create_task(
            &db,
            TaskCreateInput {
                title: "parent".into(),
                branch: Some("warmstart/t1-parent".into()),
                project_id: Some("proj1".into()),
                ..Default::default()
            },
            1000,
        )
        .unwrap();

        let plan = SplitPlan {
            delegation: true,
            requested: true,
            delegation_token: None,
            pieces: vec![
                SplitPiece {
                    instruction: "first piece".into(),
                    ..Default::default()
                },
                SplitPiece {
                    instruction: "second piece".into(),
                    depends_on: vec![0],
                    ..Default::default()
                },
            ],
        };

        let res = apply_split_inner(&db, &parent.id, &plan, 1001, None, || {
            Err(warmstart_db::DbError::WriterPoisoned)
        });
        assert!(res.is_err());

        let (task_count, dep_count, del_count): (i64, i64, i64) = db
            .read(|conn| {
                let mut s1 = conn.prepare("select count(*) from tasks")?;
                let mut r1 = s1.query(())?;
                let t = r1.next()?.unwrap().get(0)?;
                let mut s2 = conn.prepare("select count(*) from task_deps")?;
                let mut r2 = s2.query(())?;
                let d = r2.next()?.unwrap().get(0)?;
                let mut s3 = conn.prepare("select count(*) from delegations")?;
                let mut r3 = s3.query(())?;
                let del = r3.next()?.unwrap().get(0)?;
                Ok((t, d, del))
            })
            .unwrap();

        assert_eq!(task_count, 1, "only parent task must remain");
        assert_eq!(dep_count, 0, "no dangling edges allowed");
        assert_eq!(del_count, 0, "no delegation row allowed");
        let refreshed = db.get_task(&parent.id).unwrap().unwrap();
        assert_eq!(refreshed.status, "ready", "parent status must stay unchanged");

        drop(db);
        let _ = std::fs::remove_file(path);
    }
}
