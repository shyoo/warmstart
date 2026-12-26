//! Extended `review.*`, `quality.*`, `routing.*`, `remote.*`, `statistics.*`, `diagnostics.*`,
//! and `chat.clear` RPC handlers (Wave 6 — 23 methods).
//!
//! Mirrors `src/daemon/api/quality.ts`, `src/daemon/review.ts`, `src/daemon/reviewer.ts`,
//! `src/daemon/quality.ts`, `src/daemon/reviewread.ts`, `src/daemon/gradebatch.ts`,
//! `src/daemon/routingdecisions.ts`, `src/daemon/api/support.ts`, `src/daemon/statistics.ts`,
//! `src/daemon/pace.ts`, `src/daemon/activetime.ts`, `src/daemon/fitness.ts`,
//! `src/daemon/benchmarks.ts`, `src/daemon/api/remote.ts`, `src/daemon/remote/push.ts`,
//! `src/daemon/api/workers.ts`, and `src/daemon/chat.ts`.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_adapters::capabilities::Transport;
use warmstart_core::modelroutes::read_routes;
use warmstart_core::routing::WeightName;
use warmstart_core::tasks::{pool_verdict, windows_for_pool};
use warmstart_cost::{stamp_quota_freshness, PriceVerdict, RunUsage};
use warmstart_db::{Project, Task, Worker};
use warmstart_scheduler::eligibility::account_unavailability;
use warmstart_scheduler::objective::weights as objective_weights;
use warmstart_vcs::git;
use warmstart_workflow::review::{
    create_pending_review, graded_adapters_of, recompute_task_quality, PendingReviewInput,
};

use super::tasks::task_to_json;
use super::{err_str, opt_bool, opt_i64, opt_str, req_str, RpcState};
use crate::performance::now_ms;
use crate::scheduler_loop::{build_account_eligibility, load_default_objective};

const RUBRIC_VERSION: &str = "1.0";
const RUBRIC_DIMENSIONS: [&str; 7] = [
    "requirement_fidelity",
    "correctness",
    "tests",
    "codebase_fit",
    "scope_discipline",
    "maintainability",
    "self_sufficiency",
];

const RANGE_FRESH_MS: i64 = 60_000;
const STATS_SAMPLE_LIMIT: usize = 200;
const PACE_SAMPLE_LIMIT: usize = 200;
const PACE_SHRINK_K: f64 = 4.0;
const PACE_FACTOR_FLOOR: f64 = 0.1;
const PACE_FACTOR_CEILING: f64 = 10.0;
const MIN_ACTIVE_MS: i64 = 60_000;
const FITNESS_K: f64 = 8.0;
const MAX_MANUAL_EXPLANATION_CHARS: usize = 2_000;
const MAX_PUSH_ENDPOINT_CHARS: usize = 2_048;
const MAX_PUSH_P256DH_CHARS: usize = 512;
const MAX_PUSH_AUTH_CHARS: usize = 256;
const RESTART_REAP_NOTE: &str = "orchestratord restarted";
const DEFAULT_CHAT_THREAD: &str = "default";

const BUILTIN_BENCHMARKS_JSON: &str =
    include_str!("../../../../benchmarks/coding-agents.2026-09.json");

static BATCHES: OnceLock<Mutex<HashMap<PathBuf, GradeBatch>>> = OnceLock::new();
static BUILTIN_BENCHMARK: OnceLock<Option<BenchmarkFile>> = OnceLock::new();

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        // ---- review.* (7)
        "review.eligibility" => rpc_review_eligibility(state, params),
        "review.request" => rpc_review_request(state, params),
        "review.cancel" => rpc_review_cancel(state, params),
        "review.delete" => rpc_review_delete(state, params),
        "review.manual.create" => rpc_review_manual_create(state, params),
        "review.manual.update" => rpc_review_manual_update(state, params),
        "review.manual.delete" => rpc_review_manual_delete(state, params),
        // ---- quality.* (7)
        "quality.report" => rpc_quality_report(state),
        "quality.ungraded" => rpc_quality_ungraded(state, params),
        "quality.queue" => rpc_quality_queue(state, params),
        "quality.coverage" => rpc_quality_coverage(state),
        "quality.batch.start" => rpc_quality_batch_start(state, params),
        "quality.batch" => rpc_quality_batch(state),
        "quality.batch.cancel" => rpc_quality_batch_cancel(state),
        // ---- routing.* (3)
        "routing.decisions" => rpc_routing_decisions(state, params),
        "routing.velocity" => rpc_routing_velocity(state),
        "routing.models" => rpc_routing_models(state),
        // ---- remote.* (3)
        "remote.pushKey" => rpc_remote_push_key(state),
        "remote.subscribe" => rpc_remote_subscribe(state, params),
        "remote.unsubscribe" => rpc_remote_unsubscribe(state, params),
        // ---- misc (3)
        "statistics.report" => rpc_statistics_report(state, params),
        "diagnostics.performance" => rpc_diagnostics_performance(state),
        "chat.clear" => rpc_chat_clear(state, params),
        other => Err(format!("unknown analytics method '{other}'")),
    }
}

// =========================================================================== shared helpers

fn rubric_weights_json() -> Value {
    json!({
        "requirement_fidelity": 0.2,
        "correctness": 0.2,
        "tests": 0.15,
        "codebase_fit": 0.15,
        "scope_discipline": 0.1,
        "maintainability": 0.1,
        "self_sufficiency": 0.1,
    })
}

fn rubric_labels_json() -> Value {
    json!({
        "requirement_fidelity": {
            "label": "Requirement fidelity",
            "asks": "Did it do what was actually asked — all of it, and only it?"
        },
        "correctness": {
            "label": "Correctness & robustness",
            "asks": "Does the change do what it claims, including on the paths nobody exercised?"
        },
        "tests": {
            "label": "Test & verification",
            "asks": "Would the new tests have failed before this change, and do they test behaviour?"
        },
        "codebase_fit": {
            "label": "Codebase fit",
            "asks": "Does it look like the code around it, and reuse what is already there?"
        },
        "scope_discipline": {
            "label": "Scope discipline",
            "asks": "Is the diff the size the job needed?"
        },
        "maintainability": {
            "label": "Maintainability",
            "asks": "Can the next person change this safely without asking the author?"
        },
        "self_sufficiency": {
            "label": "Self-sufficiency",
            "asks": "How much did it cost in retries, questions and hand-holding to get here?"
        }
    })
}

fn default_grading_model(adapter_id: &str) -> Option<&'static str> {
    match adapter_id {
        "claude-code" => Some("claude-haiku-4-5"),
        "antigravity-cli" => Some("gemini-3.8-flash"),
        "openai-compatible" => Some("gpt-5.6-luna"),
        _ => None,
    }
}

fn grading_model(worker: &Worker) -> Option<String> {
    worker
        .grading_model
        .clone()
        .or_else(|| default_grading_model(&worker.adapter_id).map(str::to_string))
}

fn grading_effort(state: &RpcState, worker: &Worker) -> Option<String> {
    let selectable = state
        .adapters
        .get(&worker.adapter_id)
        .ok()
        .is_some_and(|ad| ad.info().capabilities.selectable_effort.value);
    if selectable {
        worker.grading_effort.clone()
    } else {
        None
    }
}

fn adapter_labels(state: &RpcState) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for ad in state.adapters.iter() {
        let info = ad.info();
        map.insert(info.id.clone(), info.label.clone());
    }
    map
}

fn adapter_label(state: &RpcState, adapter_id: &str) -> String {
    state
        .adapters
        .get(adapter_id)
        .ok()
        .map(|ad| ad.info().label.clone())
        .unwrap_or_else(|| adapter_id.to_string())
}

fn active_workers(state: &RpcState) -> Result<Vec<Worker>, String> {
    let ids = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from workers
                  where retired_at is null
                  order by sort_order asc, created_at asc",
            )?;
            let mut rows = Vec::new();
            let mut iter = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for item in &mut iter {
                rows.push(item?);
            }
            Ok(rows)
        })
        .map_err(err_str)?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(w) = state.db.get_worker(&id).map_err(err_str)? {
            out.push(w);
        }
    }
    Ok(out)
}

fn broadcast_task_changed(state: &RpcState, task_id: &str) {
    if let Ok(Some(task)) = state.db.get_task(task_id) {
        state.broadcast(&json!({
            "type": "task.changed",
            "task": task_to_json(state, &task),
        }));
    }
}

fn round_2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn mean_round_2(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    Some(round_2(values.iter().sum::<f64>() / values.len() as f64))
}

fn median_f64(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid])
    } else {
        Some((sorted[mid - 1] + sorted[mid]) / 2.0)
    }
}

fn min_f64(values: &[f64]) -> Option<f64> {
    values.iter().copied().reduce(f64::min)
}

fn max_f64(values: &[f64]) -> Option<f64> {
    values.iter().copied().reduce(f64::max)
}

/// Linear-interpolation percentile over an already sorted slice (`p` in `0..=100`).
fn percentile_linear(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    if sorted.len() == 1 {
        return Some(sorted[0]);
    }
    let rank = (p / 100.0) * (sorted.len() - 1) as f64;
    let lower = rank.floor() as usize;
    let upper = rank.ceil() as usize;
    let low = sorted[lower];
    if lower == upper {
        return Some(low);
    }
    let high = sorted[upper];
    Some(low + (high - low) * (rank - lower as f64))
}

fn distribution_json(values: &[f64]) -> Value {
    if values.is_empty() {
        return json!({
            "samples": 0,
            "average": Value::Null,
            "p50": Value::Null,
            "p99": Value::Null,
            "p100": Value::Null,
        });
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let avg = sorted.iter().sum::<f64>() / sorted.len() as f64;
    json!({
        "samples": sorted.len(),
        "average": avg,
        "p50": percentile_linear(&sorted, 50.0),
        "p99": percentile_linear(&sorted, 99.0),
        "p100": percentile_linear(&sorted, 100.0),
    })
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn project_landing_target(project: &Project) -> String {
    serde_json::from_str::<Value>(&project.config_json)
        .ok()
        .and_then(|v| {
            v.get("landing")
                .and_then(|l| l.get("target"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "main".to_string())
}

fn task_landing_target(task_target: Option<&str>, project: &Project) -> String {
    task_target
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| project_landing_target(project))
}

// =========================================================================== authorship

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReviewAuthor {
    adapter_id: String,
    model: Option<String>,
    runs: i64,
    last_at: i64,
}

struct TaskAuthorship {
    authors: Vec<ReviewAuthor>,
    author_adapters: HashSet<String>,
    subject_adapter: Option<String>,
    subject_model: Option<String>,
    mixed: bool,
}

/// Authorship from non-failed `kind = 'work'` runs, crediting the last non-failed work run
/// (matching `src/daemon/review.ts#authorshipOf` and `src/daemon/pace.ts#creditedKeys`).
fn task_authorship(state: &RpcState, task_id: &str) -> Result<TaskAuthorship, String> {
    let rows = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select coalesce(r.adapter_id, w.adapter_id) as adapter_id,
                        r.model,
                        r.started_at
                   from runs r
                   left join workers w on w.id = r.worker_id
                  where r.task_id = ?
                    and r.kind = 'work'
                    and coalesce(r.outcome, '') <> 'failed'
                  order by r.started_at asc",
            )?;
            let mut list = stmt.query((task_id,))?;
            let mut out = Vec::new();
            while let Some(r) = list.next()? {
                let adapter_id: Option<String> = r.get(0)?;
                let model: Option<String> = r.get(1)?;
                let started_at: i64 = r.get(2)?;
                if let Some(aid) = adapter_id.filter(|s| !s.trim().is_empty()) {
                    out.push((aid, model, started_at));
                }
            }
            Ok(out)
        })
        .map_err(err_str)?;

    let mut by_adapter: HashMap<String, ReviewAuthor> = HashMap::new();
    for (aid, model, started_at) in rows {
        let entry = by_adapter.entry(aid.clone()).or_insert(ReviewAuthor {
            adapter_id: aid,
            model: None,
            runs: 0,
            last_at: started_at,
        });
        entry.runs += 1;
        if started_at >= entry.last_at {
            entry.last_at = started_at;
            if model.is_some() {
                entry.model = model;
            }
        }
    }

    let mut authors: Vec<ReviewAuthor> = by_adapter.into_values().collect();
    authors.sort_by(|a, b| {
        a.last_at
            .cmp(&b.last_at)
            .then_with(|| a.adapter_id.cmp(&b.adapter_id))
    });
    let author_adapters: HashSet<String> =
        authors.iter().map(|a| a.adapter_id.clone()).collect();
    let last = authors.last();
    let mixed = authors.len() > 1;
    Ok(TaskAuthorship {
        subject_adapter: last.map(|a| a.adapter_id.clone()),
        subject_model: last.and_then(|a| a.model.clone()),
        author_adapters,
        authors,
        mixed,
    })
}

// =========================================================================== git range resolution

struct ResolvedRange {
    base: String,
    head: String,
    cwd: PathBuf,
}

fn try_git_line(cwd: &Path, args: &[&str]) -> Option<String> {
    let bytes = git(cwd, args).ok()?;
    let s = String::from_utf8(bytes).ok()?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn resolve_commit(cwd: &Path, rev: &str) -> Option<String> {
    let spec = format!("{rev}^{{commit}}");
    try_git_line(cwd, &["rev-parse", "--verify", "--quiet", &spec])
}

fn is_ancestor(cwd: &Path, ancestor: &str, descendant: &str) -> bool {
    git(cwd, &["merge-base", "--is-ancestor", ancestor, descendant]).is_ok()
}

fn order_by_ancestry(cwd: &Path, shas: Vec<String>) -> Vec<String> {
    let mut sorted: Vec<String> = Vec::with_capacity(shas.len());
    for sha in shas {
        let mut at = sorted.len();
        for (i, other) in sorted.iter().enumerate() {
            if is_ancestor(cwd, &sha, other) {
                at = i;
                break;
            }
        }
        sorted.insert(at, sha);
    }
    sorted
}

fn recorded_task_commits(state: &RpcState, task_id: &str) -> Result<Vec<String>, String> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select sha from task_commits
                  where task_id = ?
                  order by coalesce(position, 999999) asc, authored_at asc, sha asc",
            )?;
            let mut list = stmt.query((task_id,))?;
            let mut out = Vec::new();
            while let Some(r) = list.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .map_err(err_str)
}

struct RangeQuery<'a> {
    task_id: &'a str,
    branch: Option<&'a str>,
    landed_base_sha: Option<&'a str>,
    landed_head_sha: Option<&'a str>,
    project_root: &'a str,
    target: &'a str,
    project_target: &'a str,
}

fn resolve_range(state: &RpcState, q: RangeQuery<'_>) -> Result<ResolvedRange, String> {
    let RangeQuery {
        task_id,
        branch,
        landed_base_sha,
        landed_head_sha,
        project_root,
        target,
        project_target,
    } = q;
    let cwd = Path::new(project_root);
    let trunk_sha = resolve_commit(cwd, target);
    let project_trunk_sha = if target == project_target {
        trunk_sha.clone()
    } else {
        resolve_commit(cwd, project_target)
    };

    // Level 1: recorded commits in task_commits (exact even for tasks that landed twice).
    let recorded = recorded_task_commits(state, task_id)?;
    if !recorded.is_empty() {
        let mut reachable = Vec::new();
        for sha in &recorded {
            if resolve_commit(cwd, sha).is_none() {
                continue;
            }
            let on_target = trunk_sha
                .as_deref()
                .is_some_and(|t| is_ancestor(cwd, sha, t));
            let on_project = !on_target
                && project_trunk_sha
                    .as_deref()
                    .is_some_and(|t| is_ancestor(cwd, sha, t));
            if on_target || on_project {
                reachable.push(sha.clone());
            }
        }
        let ordered = order_by_ancestry(cwd, reachable);
        if ordered.len() == recorded.len() {
            if let (Some(oldest), Some(head)) = (ordered.first(), ordered.last()) {
                let parent_spec = format!("{oldest}^{{commit}}^");
                let base = try_git_line(cwd, &["rev-parse", "--verify", "--quiet", &parent_spec])
                    .unwrap_or_else(|| oldest.clone());
                if trunk_sha.is_some() || project_trunk_sha.is_some() {
                    return Ok(ResolvedRange {
                        base,
                        head: head.clone(),
                        cwd: cwd.to_path_buf(),
                    });
                }
            }
        }
    }

    // Level 2: recorded landedBaseSha..landedHeadSha.
    if let (Some(raw_base), Some(raw_head)) = (landed_base_sha, landed_head_sha) {
        let base = resolve_commit(cwd, raw_base);
        let head = resolve_commit(cwd, raw_head);
        if let (Some(b), Some(h)) = (base, head) {
            let base_before_head = is_ancestor(cwd, &b, &h);
            let landed_on_target = trunk_sha
                .as_deref()
                .is_some_and(|t| is_ancestor(cwd, &h, t));
            let landed_on_project = project_trunk_sha
                .as_deref()
                .is_some_and(|t| is_ancestor(cwd, &h, t));
            if base_before_head && (landed_on_target || landed_on_project) {
                return Ok(ResolvedRange {
                    base: b,
                    head: h,
                    cwd: cwd.to_path_buf(),
                });
            }
        }
    }

    if trunk_sha.is_none() {
        return Err(format!("the landing target '{target}' does not resolve"));
    }

    // Level 3: task branch still exists.
    if let Some(br) = branch {
        if let Some(head) = resolve_commit(cwd, br) {
            if let Some(base) = try_git_line(cwd, &["merge-base", target, br]) {
                return Ok(ResolvedRange {
                    base,
                    head,
                    cwd: cwd.to_path_buf(),
                });
            }
        }
    }

    // Level 4: refuse rather than guess.
    if !recorded.is_empty() {
        let n = recorded.len();
        Err(format!(
            "the {n} commit{} recorded for this task {} no longer reachable from '{target}', so there is no diff to review",
            if n == 1 { "" } else { "s" },
            if n == 1 { "is" } else { "are" },
        ))
    } else if landed_base_sha.is_some() || landed_head_sha.is_some() {
        Err("this task recorded a commit range that no longer resolves in the trunk, so there is no diff to review".to_string())
    } else {
        Err("this task landed nothing that can still be identified — no commits were recorded for it, no landing was ever announced on its thread, and its branch has been retired".to_string())
    }
}

fn review_range_for_task(state: &RpcState, task: &Task) -> Result<ResolvedRange, String> {
    let Some(ref project_id) = task.project_id else {
        return Err("this task has no project to read".to_string());
    };
    let Some(project) = state.db.get_project(project_id).map_err(err_str)? else {
        return Err("this task has no project to read".to_string());
    };
    let project_target = project_landing_target(&project);
    let target = task_landing_target(task.landing_target.as_deref(), &project);
    resolve_range(
        state,
        RangeQuery {
            task_id: &task.id,
            branch: task.branch.as_deref(),
            landed_base_sha: task.landed_base_sha.as_deref(),
            landed_head_sha: task.landed_head_sha.as_deref(),
            project_root: &project.root,
            target: &target,
            project_target: &project_target,
        },
    )
}

fn diff_stats(range: &ResolvedRange) -> (Option<i64>, Option<i64>, Option<i64>) {
    let spec = if range.base == range.head {
        format!("{}^!", range.head)
    } else {
        format!("{}..{}", range.base, range.head)
    };
    let Ok(raw) = git(&range.cwd, &["diff", "--numstat", &spec]) else {
        return (None, None, None);
    };
    let Ok(text) = String::from_utf8(raw) else {
        return (None, None, None);
    };
    let mut files = 0i64;
    let mut ins = 0i64;
    let mut del = 0i64;
    for line in text.lines() {
        let mut parts = line.split('\t');
        let (Some(a), Some(r), Some(_path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        files += 1;
        if let Ok(n) = a.parse::<i64>() {
            ins += n;
        }
        if let Ok(n) = r.parse::<i64>() {
            del += n;
        }
    }
    (Some(files), Some(ins), Some(del))
}

// =========================================================================== peer selection

struct CandidateEval {
    candidates: Vec<Worker>,
    reason: String,
}

fn review_quota_block_reason(state: &RpcState, worker: &Worker, now: i64) -> Option<String> {
    let snap = state
        .db
        .latest_quota_snapshot(&worker.id)
        .ok()
        .flatten()?;
    let dated = stamp_quota_freshness(snap, false, now);
    if dated.stale {
        return None;
    }
    let pool: Option<String> = worker.grading_model.as_deref().and_then(|model| {
        let cm_id = state
            .adapters
            .get(&worker.adapter_id)
            .ok()?
            .info()
            .policy
            .cost_model_id
            .clone();
        state.cost_models.get(&cm_id)?.model_spec(model)?.pool
    });
    let wins = windows_for_pool(&dated.snapshot.windows, pool.as_deref());
    let verdict = pool_verdict(&wins, now);
    verdict.blocking.map(|b| {
        let label = if b.window.label.is_empty() {
            b.window.id.as_str()
        } else {
            b.window.label.as_str()
        };
        format!(
            "{} is at {}% of its {} window",
            worker.label,
            b.window.percent.round() as i64,
            label
        )
    })
}

fn worker_has_pending_review(state: &RpcState, worker_id: &str) -> bool {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select 1 from quality_reviews
                  where reviewer_worker_id = ? and status = 'pending'
                  limit 1",
            )?;
            let mut rows = stmt.query((worker_id,))?;
            Ok(rows.next()?.is_some())
        })
        .unwrap_or(false)
}

fn review_candidates(
    state: &RpcState,
    workers: &[Worker],
    author_adapters: &HashSet<String>,
    graded_adapters: &HashSet<String>,
    require_available: bool,
) -> CandidateEval {
    let now = now_ms();
    let mut rejected = Vec::new();
    let mut rejected_as_author = 0usize;
    let mut candidates = Vec::new();

    for worker in workers {
        if worker.retired_at.is_some() {
            continue;
        }
        // HARD INVARIANT: exclude by adapter, NEVER by account/worker.
        if author_adapters.contains(&worker.adapter_id) {
            rejected.push(format!("{} did this work", worker.label));
            rejected_as_author += 1;
            continue;
        }
        if graded_adapters.contains(&worker.adapter_id) {
            rejected.push(format!("{} has already graded this task", worker.label));
            continue;
        }
        if !worker.grading_enabled {
            rejected.push(format!("{} is not enabled for grading", worker.label));
            continue;
        }
        if !worker.enabled {
            rejected.push(format!("{} disabled", worker.label));
            continue;
        }
        let Ok(ad) = state.adapters.get(&worker.adapter_id) else {
            rejected.push(format!(
                "{} has no read-only mode, so it may not read the trunk",
                worker.label
            ));
            continue;
        };
        let caps = &ad.info().capabilities;
        if caps.read_only_permission_mode.value.is_none() {
            rejected.push(format!(
                "{} has no read-only mode, so it may not read the trunk",
                worker.label
            ));
            continue;
        }
        if !caps.supports(Transport::Stream) {
            rejected.push(format!(
                "{} cannot run a non-interactive session",
                worker.label
            ));
            continue;
        }
        if !require_available {
            candidates.push(worker.clone());
            continue;
        }
        // Run all shared account eligibility gates except host binary presence (we do not spawn
        // an external vendor CLI in this handler).
        let mut elig = build_account_eligibility(worker, &state.adapters);
        elig.adapter.installed = true;
        if let Some(why) = account_unavailability(&elig) {
            rejected.push(why);
            continue;
        }
        if let Some(block) = review_quota_block_reason(state, worker, now) {
            rejected.push(block);
            continue;
        }
        if worker_has_pending_review(state, &worker.id) {
            rejected.push(format!("{} is already reviewing", worker.label));
            continue;
        }
        candidates.push(worker.clone());
    }

    if candidates.is_empty() {
        let everyone_wrote_it = !rejected.is_empty() && rejected_as_author == rejected.len();
        let nobody_at_all = rejected.is_empty();
        if everyone_wrote_it || nobody_at_all {
            rejected.push(
                "no other agent is commissioned on this machine, so there is no peer to review this work"
                    .to_string(),
            );
        }
        return CandidateEval {
            candidates: Vec::new(),
            reason: rejected.join(" · "),
        };
    }

    CandidateEval {
        candidates,
        reason: String::new(),
    }
}

fn typical_review_ms(state: &RpcState, worker_id: &str) -> Option<i64> {
    let mut durations: Vec<i64> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select ended_at - started_at as ms
                   from runs
                  where worker_id = ?
                    and kind = 'quality_review'
                    and outcome = 'completed'
                    and ended_at is not null
                    and ended_at > started_at
                  order by started_at desc
                  limit 20",
            )?;
            let mut list = stmt.query((worker_id,))?;
            let mut out = Vec::new();
            while let Some(r) = list.next()? {
                out.push(r.get::<_, i64>(0)?);
            }
            Ok(out)
        })
        .ok()?;
    if durations.is_empty() {
        return None;
    }
    durations.sort_unstable();
    Some(durations[(durations.len() - 1) / 2])
}

fn load_quality_review_json(state: &RpcState, review_id: &str) -> Result<Option<Value>, String> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, task_id, run_id, reviewer_worker_id, reviewer_adapter, reviewer_model,
                        subject_adapter, subject_model, mixed_authorship, authorship_json,
                        base_sha, head_sha, diff_files, diff_insertions, diff_deletions,
                        diff_truncated, scores_json, composite, summary, notable_json,
                        status, failure_reason, rubric_version, blinded, blinding_leak,
                        created_at, completed_at
                   from quality_reviews
                  where id = ?",
            )?;
            let mut rows = stmt.query((review_id,))?;
            let Some(r) = rows.next()? else {
                return Ok(None);
            };
            let authorship: Value = serde_json::from_str(&r.get::<_, String>(9)?)
                .unwrap_or_else(|_| Value::Array(Vec::new()));
            let scores: Value = r
                .get::<_, Option<String>>(16)?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or(Value::Null);
            let notable: Value = serde_json::from_str(&r.get::<_, String>(19)?)
                .unwrap_or_else(|_| Value::Array(Vec::new()));
            Ok(Some(json!({
                "id": r.get::<_, String>(0)?,
                "taskId": r.get::<_, String>(1)?,
                "runId": r.get::<_, String>(2)?,
                "reviewerWorkerId": r.get::<_, String>(3)?,
                "reviewerAdapter": r.get::<_, String>(4)?,
                "reviewerModel": r.get::<_, Option<String>>(5)?,
                "subjectAdapter": r.get::<_, String>(6)?,
                "subjectModel": r.get::<_, Option<String>>(7)?,
                "mixedAuthorship": r.get::<_, i64>(8)? == 1,
                "authorship": authorship,
                "baseSha": r.get::<_, Option<String>>(10)?,
                "headSha": r.get::<_, Option<String>>(11)?,
                "diffFiles": r.get::<_, Option<i64>>(12)?,
                "diffInsertions": r.get::<_, Option<i64>>(13)?,
                "diffDeletions": r.get::<_, Option<i64>>(14)?,
                "diffTruncated": r.get::<_, i64>(15)? == 1,
                "scores": scores,
                "composite": r.get::<_, Option<f64>>(17)?,
                "summary": r.get::<_, Option<String>>(18)?,
                "notable": notable,
                "status": r.get::<_, String>(20)?,
                "failureReason": r.get::<_, Option<String>>(21)?,
                "rubricVersion": r.get::<_, String>(22)?,
                "blinded": r.get::<_, i64>(23)? == 1,
                "blindingLeak": r.get::<_, i64>(24)? == 1,
                "createdAt": r.get::<_, i64>(25)?,
                "completedAt": r.get::<_, Option<i64>>(26)?,
            })))
        })
        .map_err(err_str)
}

fn load_manual_review_json(state: &RpcState, review_id: &str) -> Result<Option<Value>, String> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, task_id, subject_adapter, subject_model, mixed_authorship,
                        score, explanation, created_at
                   from manual_reviews
                  where id = ?",
            )?;
            let mut rows = stmt.query((review_id,))?;
            let Some(r) = rows.next()? else {
                return Ok(None);
            };
            Ok(Some(json!({
                "id": r.get::<_, String>(0)?,
                "taskId": r.get::<_, String>(1)?,
                "subjectAdapter": r.get::<_, String>(2)?,
                "subjectModel": r.get::<_, Option<String>>(3)?,
                "mixedAuthorship": r.get::<_, i64>(4)? == 1,
                "score": r.get::<_, i64>(5)?,
                "explanation": r.get::<_, String>(6)?,
                "createdAt": r.get::<_, i64>(7)?,
            })))
        })
        .map_err(err_str)
}

// =========================================================================== review.* RPCs

fn rpc_review_eligibility(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let task_id = opt_str(params, "taskId").unwrap_or("");
    if task_id.is_empty() {
        return Ok(json!({ "ok": false, "reviewers": [], "reason": "no such task" }));
    }
    let Some(task) = state.db.get_task(task_id).map_err(err_str)? else {
        return Ok(json!({ "ok": false, "reviewers": [], "reason": "no such task" }));
    };
    if let Err(reason) = review_range_for_task(state, &task) {
        return Ok(json!({ "ok": false, "reviewers": [], "reason": reason }));
    }
    let authorship = task_authorship(state, &task.id)?;
    let graded = graded_adapters_of(&state.db, &task.id).map_err(err_str)?;
    let workers = active_workers(state)?;
    let eval = review_candidates(state, &workers, &authorship.author_adapters, &graded, false);
    if eval.candidates.is_empty() {
        return Ok(json!({ "ok": false, "reviewers": [], "reason": eval.reason }));
    }
    let reviewers: Vec<Value> = eval
        .candidates
        .into_iter()
        .map(|w| {
            json!({
                "workerId": w.id,
                "label": w.label,
                "model": grading_model(&w),
                "effort": grading_effort(state, &w),
                "typicalMs": typical_review_ms(state, &w.id),
            })
        })
        .collect();
    Ok(json!({ "ok": true, "reviewers": reviewers, "reason": "" }))
}

fn rpc_review_request(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let task_id = opt_str(params, "taskId").unwrap_or("");
    if task_id.is_empty() {
        return Ok(json!({ "ok": false, "reason": "no such task" }));
    }
    let requested_worker_id = opt_str(params, "workerId").filter(|s| !s.is_empty());
    let Some(task) = state.db.get_task(task_id).map_err(err_str)? else {
        return Ok(json!({ "ok": false, "reason": "no such task" }));
    };
    if task.project_id.is_none() {
        return Ok(json!({ "ok": false, "reason": "this task has no project to read" }));
    }
    let authorship = task_authorship(state, &task.id)?;
    let Some(subject_adapter) = authorship.subject_adapter.clone() else {
        return Ok(json!({
            "ok": false,
            "reason": "nothing has run on this task yet, so there is no work to grade"
        }));
    };
    let graded = graded_adapters_of(&state.db, &task.id).map_err(err_str)?;
    let workers = active_workers(state)?;
    let eval = review_candidates(state, &workers, &authorship.author_adapters, &graded, true);

    let chosen = if let Some(wid) = requested_worker_id {
        if let Some(w) = eval.candidates.iter().find(|w| w.id == wid) {
            w.clone()
        } else if let Some(req_w) = workers.iter().find(|w| w.id == wid) {
            let why = if authorship.author_adapters.contains(&req_w.adapter_id) {
                format!(
                    "{} is not eligible to review this task: adapter '{}' authored this work (cross-adapter review required)",
                    req_w.label, req_w.adapter_id
                )
            } else {
                format!("{} is not eligible to review this task", req_w.label)
            };
            return Ok(json!({ "ok": false, "reason": why }));
        } else {
            return Ok(json!({
                "ok": false,
                "reason": "the selected reviewer no longer exists"
            }));
        }
    } else if let Some(w) = eval.candidates.first() {
        w.clone()
    } else {
        return Ok(json!({ "ok": false, "reason": eval.reason }));
    };

    // Double-check cross-adapter invariant before creating any run or review row.
    if authorship.author_adapters.contains(&chosen.adapter_id) {
        return Ok(json!({
            "ok": false,
            "reason": format!(
                "{} is not eligible to review this task: adapter '{}' authored this work",
                chosen.label, chosen.adapter_id
            )
        }));
    }

    let range = match review_range_for_task(state, &task) {
        Ok(r) => r,
        Err(reason) => return Ok(json!({ "ok": false, "reason": reason })),
    };
    let (diff_files, diff_insertions, diff_deletions) = diff_stats(&range);

    let now = now_ms();
    let run_id = Uuid::new_v4().to_string();
    let model = grading_model(&chosen);

    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into runs
                    (id, task_id, project_id, worker_id, adapter_id, model,
                     started_at, quota_unverified, kind)
                 values (?, ?, ?, ?, ?, ?, ?, 1, 'quality_review')",
                (
                    &run_id,
                    &task.id,
                    &task.project_id,
                    &chosen.id,
                    &chosen.adapter_id,
                    &model,
                    now,
                ),
            )?;
            Ok(())
        })
        .map_err(err_str)?;

    let created = create_pending_review(
        &state.db,
        PendingReviewInput {
            id: Some(Uuid::new_v4().to_string()),
            task_id: task.id.clone(),
            run_id: run_id.clone(),
            reviewer_worker_id: chosen.id.clone(),
            reviewer_adapter: chosen.adapter_id.clone(),
            reviewer_model: model,
            base_sha: Some(range.base),
            head_sha: Some(range.head),
            blinded: true,
        },
        now,
    );

    let record = match created {
        Ok(rec) => rec,
        Err(err) => {
            let _ = state.db.write(|tx| {
                tx.execute(
                    "update runs set ended_at = ?, outcome = 'failed', note = ? where id = ?",
                    (now_ms(), err.to_string(), &run_id),
                )?;
                Ok(())
            });
            return Ok(json!({ "ok": false, "reason": err.to_string() }));
        }
    };

    // Align subject attribution with the last non-failed work run and store diff counts.
    let authorship_json =
        serde_json::to_string(&authorship.authors).unwrap_or_else(|_| "[]".to_string());
    state
        .db
        .write(|tx| {
            tx.execute(
                "update quality_reviews
                    set subject_adapter = ?,
                        subject_model = ?,
                        mixed_authorship = ?,
                        authorship_json = ?,
                        diff_files = ?,
                        diff_insertions = ?,
                        diff_deletions = ?,
                        diff_truncated = 0
                  where id = ?",
                (
                    &subject_adapter,
                    &authorship.subject_model,
                    if authorship.mixed { 1i64 } else { 0i64 },
                    &authorship_json,
                    diff_files,
                    diff_insertions,
                    diff_deletions,
                    &record.id,
                ),
            )?;
            Ok(())
        })
        .map_err(err_str)?;

    broadcast_task_changed(state, &task.id);
    let review_json = load_quality_review_json(state, &record.id)?
        .ok_or_else(|| "quality review vanished after insert".to_string())?;
    Ok(json!({ "ok": true, "review": review_json }))
}

fn rpc_review_cancel(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let target = opt_str(params, "reviewId")
        .filter(|s| !s.is_empty())
        .or_else(|| opt_str(params, "taskId").filter(|s| !s.is_empty()));
    let Some(target) = target else {
        return Ok(json!({ "ok": false, "reason": "missing reviewId or taskId" }));
    };

    let found: Option<(String, String, String, String)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, task_id, run_id, status from quality_reviews where id = ? limit 1",
            )?;
            let mut rows = stmt.query((target,))?;
            if let Some(r) = rows.next()? {
                let status: String = r.get(3)?;
                if status == "pending" {
                    return Ok(Some((r.get(0)?, r.get(1)?, r.get(2)?, status)));
                }
                let fallback = Some((r.get(0)?, r.get(1)?, r.get(2)?, status));
                drop(rows);
                drop(stmt);
                let mut p_stmt = conn.prepare(
                    "select id, task_id, run_id, status from quality_reviews
                      where status = 'pending' and (task_id = ? or id = ?)
                      order by created_at asc limit 1",
                )?;
                let mut p_rows = p_stmt.query((target, target))?;
                if let Some(p) = p_rows.next()? {
                    return Ok(Some((p.get(0)?, p.get(1)?, p.get(2)?, p.get(3)?)));
                }
                return Ok(fallback);
            }
            drop(rows);
            drop(stmt);
            let mut p_stmt = conn.prepare(
                "select id, task_id, run_id, status from quality_reviews
                  where status = 'pending' and (task_id = ? or id = ?)
                  order by created_at asc limit 1",
            )?;
            let mut p_rows = p_stmt.query((target, target))?;
            if let Some(p) = p_rows.next()? {
                Ok(Some((p.get(0)?, p.get(1)?, p.get(2)?, p.get(3)?)))
            } else {
                Ok(None)
            }
        })
        .map_err(err_str)?;

    let Some((review_id, task_id, run_id, status)) = found else {
        return Ok(json!({ "ok": false, "reason": "no such quality review" }));
    };
    if status != "pending" {
        return Ok(json!({ "ok": false, "reason": "this quality review is no longer grading" }));
    }

    let now = now_ms();
    let reason = "cancelled by a person";
    state
        .db
        .write(|tx| {
            tx.execute(
                "update quality_reviews
                    set status = 'cancelled', failure_reason = ?, composite = null, completed_at = ?
                  where id = ? and status = 'pending'",
                (reason, now, &review_id),
            )?;
            tx.execute(
                "update runs
                    set outcome = 'cancelled', ended_at = coalesce(ended_at, ?), note = ?
                  where id = ? and ended_at is null",
                (now, reason, &run_id),
            )?;
            Ok(())
        })
        .map_err(err_str)?;
    recompute_task_quality(&state.db, &task_id).map_err(err_str)?;
    broadcast_task_changed(state, &task_id);

    let review_json = load_quality_review_json(state, &review_id)?
        .ok_or_else(|| "quality review vanished after cancel".to_string())?;
    Ok(json!({ "ok": true, "review": review_json }))
}

fn rpc_review_delete(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let Some(review_id) = opt_str(params, "reviewId").filter(|s| !s.is_empty()) else {
        return Ok(json!({ "ok": false, "reason": "missing reviewId" }));
    };
    let existing: Option<(String, String, String)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select task_id, run_id, status from quality_reviews where id = ? limit 1",
            )?;
            let mut rows = stmt.query((review_id,))?;
            if let Some(r) = rows.next()? {
                Ok(Some((r.get(0)?, r.get(1)?, r.get(2)?)))
            } else {
                Ok(None)
            }
        })
        .map_err(err_str)?;
    let Some((task_id, run_id, status)) = existing else {
        return Ok(json!({
            "ok": false,
            "reason": format!("no quality review '{review_id}'")
        }));
    };

    let now = now_ms();
    state
        .db
        .write(|tx| {
            if status == "pending" {
                tx.execute(
                    "update runs
                        set outcome = 'cancelled', ended_at = coalesce(ended_at, ?),
                            note = 'cancelled before deletion'
                      where id = ? and ended_at is null",
                    (now, &run_id),
                )?;
            }
            tx.execute("delete from quality_reviews where id = ?", (review_id,))?;
            Ok(())
        })
        .map_err(err_str)?;
    recompute_task_quality(&state.db, &task_id).map_err(err_str)?;
    broadcast_task_changed(state, &task_id);
    Ok(json!({ "ok": true }))
}

fn validate_manual_rating(params: Option<&Value>) -> Result<(i64, String), String> {
    let score_val = params.and_then(|p| p.get("score"));
    let score = match score_val {
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() && f.fract() == 0.0 && (0.0..=10.0).contains(&f) {
                    f as i64
                } else {
                    return Err("rating must be a whole number from 0 to 10".to_string());
                }
            } else {
                return Err("rating must be a whole number from 0 to 10".to_string());
            }
        }
        _ => return Err("rating must be a whole number from 0 to 10".to_string()),
    };
    if !(0..=10).contains(&score) {
        return Err("rating must be a whole number from 0 to 10".to_string());
    }
    let explanation = opt_str(params, "explanation").unwrap_or("").trim();
    if explanation.is_empty() {
        return Err("add a brief explanation for this rating".to_string());
    }
    if explanation.chars().count() > MAX_MANUAL_EXPLANATION_CHARS {
        return Err("explanation must be 2,000 characters or fewer".to_string());
    }
    Ok((score, explanation.to_string()))
}

fn rpc_review_manual_create(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let task_id = opt_str(params, "taskId").unwrap_or("");
    let (score, explanation) = match validate_manual_rating(params) {
        Ok(v) => v,
        Err(reason) => return Ok(json!({ "ok": false, "reason": reason })),
    };
    if task_id.is_empty() || state.db.get_task(task_id).map_err(err_str)?.is_none() {
        return Ok(json!({ "ok": false, "reason": format!("no task '{task_id}'") }));
    }
    let already_exists: bool = state
        .db
        .read(|conn| {
            let mut stmt =
                conn.prepare("select 1 from manual_reviews where task_id = ? limit 1")?;
            let mut rows = stmt.query((task_id,))?;
            Ok(rows.next()?.is_some())
        })
        .map_err(err_str)?;
    if already_exists {
        return Ok(json!({
            "ok": false,
            "reason": "this task already has your review — edit or delete it instead"
        }));
    }
    let authorship = task_authorship(state, task_id)?;
    let Some(subject_adapter) = authorship.subject_adapter else {
        return Ok(json!({
            "ok": false,
            "reason": "this task has no agent work to rate"
        }));
    };
    let id = Uuid::new_v4().to_string();
    let now = now_ms();
    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into manual_reviews
                    (id, task_id, subject_adapter, subject_model, mixed_authorship,
                     score, explanation, created_at)
                 values (?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    &id,
                    task_id,
                    &subject_adapter,
                    &authorship.subject_model,
                    if authorship.mixed { 1i64 } else { 0i64 },
                    score,
                    &explanation,
                    now,
                ),
            )?;
            Ok(())
        })
        .map_err(err_str)?;
    recompute_task_quality(&state.db, task_id).map_err(err_str)?;
    broadcast_task_changed(state, task_id);
    let review = load_manual_review_json(state, &id)?
        .ok_or_else(|| "manual review vanished after insert".to_string())?;
    Ok(json!({ "ok": true, "review": review }))
}

fn rpc_review_manual_update(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let review_id = opt_str(params, "reviewId").unwrap_or("");
    let task_id: Option<String> = if review_id.is_empty() {
        None
    } else {
        state
            .db
            .read(|conn| {
                let mut stmt =
                    conn.prepare("select task_id from manual_reviews where id = ? limit 1")?;
                let mut rows = stmt.query((review_id,))?;
                if let Some(r) = rows.next()? {
                    Ok(Some(r.get(0)?))
                } else {
                    Ok(None)
                }
            })
            .map_err(err_str)?
    };
    let Some(task_id) = task_id else {
        return Ok(json!({
            "ok": false,
            "reason": format!("no manual review '{review_id}'")
        }));
    };
    let (score, explanation) = match validate_manual_rating(params) {
        Ok(v) => v,
        Err(reason) => return Ok(json!({ "ok": false, "reason": reason })),
    };
    state
        .db
        .write(|tx| {
            tx.execute(
                "update manual_reviews set score = ?, explanation = ? where id = ?",
                (score, &explanation, review_id),
            )?;
            Ok(())
        })
        .map_err(err_str)?;
    recompute_task_quality(&state.db, &task_id).map_err(err_str)?;
    broadcast_task_changed(state, &task_id);
    let review = load_manual_review_json(state, review_id)?
        .ok_or_else(|| "manual review vanished after update".to_string())?;
    Ok(json!({ "ok": true, "review": review }))
}

fn rpc_review_manual_delete(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let review_id = opt_str(params, "reviewId").unwrap_or("");
    let task_id: Option<String> = if review_id.is_empty() {
        None
    } else {
        state
            .db
            .read(|conn| {
                let mut stmt =
                    conn.prepare("select task_id from manual_reviews where id = ? limit 1")?;
                let mut rows = stmt.query((review_id,))?;
                if let Some(r) = rows.next()? {
                    Ok(Some(r.get(0)?))
                } else {
                    Ok(None)
                }
            })
            .map_err(err_str)?
    };
    let Some(task_id) = task_id else {
        return Ok(json!({
            "ok": false,
            "reason": format!("no manual review '{review_id}'")
        }));
    };
    state
        .db
        .write(|tx| {
            tx.execute("delete from manual_reviews where id = ?", (review_id,))?;
            Ok(())
        })
        .map_err(err_str)?;
    recompute_task_quality(&state.db, &task_id).map_err(err_str)?;
    broadcast_task_changed(state, &task_id);
    Ok(json!({ "ok": true }))
}

// =========================================================================== quality aggregation & queue

#[derive(Debug, Clone)]
struct ReviewAggRow {
    subject_adapter: String,
    subject_model: Option<String>,
    composite: f64,
    scores_json: Option<String>,
    mixed_authorship: bool,
    blinding_leak: bool,
    reviewer_adapter: Option<String>,
    reviewer_model: Option<String>,
    completed_at: Option<i64>,
}

#[derive(Debug, Clone)]
struct QualityKeyAgg {
    adapter_id: String,
    model: Option<String>,
    samples: usize,
    clean: usize,
    mixed_authorship: usize,
    blinding_leaks: usize,
    composite: Option<f64>,
    clean_composite: Option<f64>,
    best: Option<f64>,
    worst: Option<f64>,
    dimensions: BTreeMap<String, f64>,
    last_graded_at: Option<i64>,
}

fn load_review_agg_rows(state: &RpcState) -> Result<Vec<ReviewAggRow>, String> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select q.subject_adapter, q.subject_model, q.composite, q.scores_json,
                        q.mixed_authorship, q.blinding_leak, q.reviewer_adapter,
                        q.reviewer_model, q.completed_at
                   from quality_reviews q
                   join tasks t on t.id = q.task_id
                  where q.status = 'complete'
                    and q.composite is not null
                    and coalesce(t.stats_excluded, 0) = 0
                 union all
                 select m.subject_adapter, m.subject_model, cast(m.score as real) as composite,
                        null as scores_json, m.mixed_authorship, 0 as blinding_leak,
                        null as reviewer_adapter, null as reviewer_model,
                        m.created_at as completed_at
                   from manual_reviews m
                   join tasks t on t.id = m.task_id
                  where coalesce(t.stats_excluded, 0) = 0
                  order by completed_at desc",
            )?;
            let mut list = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(r) = list.next()? {
                out.push(ReviewAggRow {
                    subject_adapter: r.get(0)?,
                    subject_model: r.get(1)?,
                    composite: r.get(2)?,
                    scores_json: r.get(3)?,
                    mixed_authorship: r.get::<_, i64>(4)? == 1,
                    blinding_leak: r.get::<_, i64>(5)? == 1,
                    reviewer_adapter: r.get(6)?,
                    reviewer_model: r.get(7)?,
                    completed_at: r.get(8)?,
                });
            }
            Ok(out)
        })
        .map_err(err_str)
}

fn compute_quality_keys(reviews: &[ReviewAggRow]) -> Vec<QualityKeyAgg> {
    let mut order: Vec<String> = Vec::new();
    let mut buckets: HashMap<String, Vec<&ReviewAggRow>> = HashMap::new();
    for r in reviews {
        let key = format!("{}/{}", r.subject_adapter, r.subject_model.as_deref().unwrap_or("?"));
        if !buckets.contains_key(&key) {
            order.push(key.clone());
        }
        buckets.entry(key).or_default().push(r);
    }

    let mut keys: Vec<QualityKeyAgg> = order
        .into_iter()
        .filter_map(|k| {
            let group = buckets.remove(&k)?;
            let first = group.first()?;
            let composites: Vec<f64> = group.iter().map(|r| r.composite).collect();
            let clean_composites: Vec<f64> = group
                .iter()
                .filter(|r| !r.mixed_authorship && !r.blinding_leak)
                .map(|r| r.composite)
                .collect();
            let mixed_count = group.iter().filter(|r| r.mixed_authorship).count();
            let leak_count = group.iter().filter(|r| r.blinding_leak).count();

            let parsed_scores: Vec<Value> = group
                .iter()
                .filter_map(|r| r.scores_json.as_deref())
                .filter_map(|s| serde_json::from_str::<Value>(s).ok())
                .collect();
            let mut dimensions = BTreeMap::new();
            for dim in RUBRIC_DIMENSIONS {
                let vals: Vec<f64> = parsed_scores
                    .iter()
                    .filter_map(|obj| obj.get(dim)?.get("score")?.as_f64())
                    .collect();
                if let Some(m) = mean_round_2(&vals) {
                    dimensions.insert(dim.to_string(), m);
                }
            }

            Some(QualityKeyAgg {
                adapter_id: first.subject_adapter.clone(),
                model: first.subject_model.clone(),
                samples: composites.len(),
                clean: clean_composites.len(),
                mixed_authorship: mixed_count,
                blinding_leaks: leak_count,
                composite: mean_round_2(&composites),
                clean_composite: mean_round_2(&clean_composites),
                best: max_f64(&composites),
                worst: min_f64(&composites),
                dimensions,
                last_graded_at: first.completed_at,
            })
        })
        .collect();

    keys.sort_by(|a, b| {
        let sa = a.clean_composite.or(a.composite).unwrap_or(0.0);
        let sb = b.clean_composite.or(b.composite).unwrap_or(0.0);
        sb.total_cmp(&sa)
    });
    keys
}

#[derive(Default)]
struct AdapterTallyAcc {
    scores: Vec<f64>,
    models: HashSet<String>,
    by_model: HashMap<Option<String>, Vec<f64>>,
}

fn reviewer_tallies_json(state: &RpcState, reviews: &[ReviewAggRow]) -> Vec<Value> {
    let mut by_adapter: HashMap<String, AdapterTallyAcc> = HashMap::new();
    for r in reviews {
        let Some(ref aid) = r.reviewer_adapter else {
            continue;
        };
        let entry = by_adapter.entry(aid.clone()).or_default();
        entry.scores.push(r.composite);
        if let Some(ref m) = r.reviewer_model {
            entry.models.insert(m.clone());
        }
        entry
            .by_model
            .entry(r.reviewer_model.clone())
            .or_default()
            .push(r.composite);
    }

    let mut tallies: Vec<(usize, Value)> = by_adapter
        .into_iter()
        .map(|(aid, acc)| {
            let mut models_used: Vec<String> = acc.models.into_iter().collect();
            models_used.sort();

            let mut by_model: Vec<(usize, Value)> = acc
                .by_model
                .into_iter()
                .map(|(model, ms)| {
                    let count = ms.len();
                    (
                        count,
                        json!({
                            "model": model,
                            "reviews": count,
                            "meanGiven": mean_round_2(&ms),
                            "medianGiven": median_f64(&ms),
                            "minGiven": min_f64(&ms),
                            "maxGiven": max_f64(&ms),
                        }),
                    )
                })
                .collect();
            by_model.sort_by_key(|item| Reverse(item.0));
            let by_model_json: Vec<Value> = by_model.into_iter().map(|(_, v)| v).collect();

            let count = acc.scores.len();
            (
                count,
                json!({
                    "adapterId": aid,
                    "label": adapter_label(state, &aid),
                    "gradingModel": default_grading_model(&aid),
                    "modelsUsed": models_used,
                    "reviews": count,
                    "meanGiven": mean_round_2(&acc.scores),
                    "medianGiven": median_f64(&acc.scores),
                    "minGiven": min_f64(&acc.scores),
                    "maxGiven": max_f64(&acc.scores),
                    "byModel": by_model_json,
                }),
            )
        })
        .collect();
    tallies.sort_by_key(|item| Reverse(item.0));
    tallies.into_iter().map(|(_, v)| v).collect()
}

fn rpc_quality_report(state: &RpcState) -> Result<Value, String> {
    let reviews = load_review_agg_rows(state)?;
    let keys = compute_quality_keys(&reviews);
    let keys_json: Vec<Value> = keys
        .iter()
        .map(|k| {
            json!({
                "adapterId": k.adapter_id,
                "model": k.model,
                "samples": k.samples,
                "clean": k.clean,
                "mixedAuthorship": k.mixed_authorship,
                "blindingLeaks": k.blinding_leaks,
                "composite": k.composite,
                "cleanComposite": k.clean_composite,
                "best": k.best,
                "worst": k.worst,
                "dimensions": k.dimensions,
                "lastGradedAt": k.last_graded_at,
            })
        })
        .collect();
    let reviewers = reviewer_tallies_json(state, &reviews);
    let workers = active_workers(state)?;
    let graders: Vec<Value> = workers
        .iter()
        .map(|w| {
            json!({
                "workerId": w.id,
                "label": w.label,
                "adapterId": w.adapter_id,
                "model": grading_model(w),
                "enabled": w.grading_enabled,
            })
        })
        .collect();

    let (graded_tasks, ungraded_tasks): (i64, i64) = state
        .db
        .read(|conn| {
            let graded: i64 = conn.query_row(
                "select count(*) from tasks
                  where status = 'completed' and deleted_at is null
                    and quality_review_count > 0
                    and coalesce(stats_excluded, 0) = 0",
                [],
                |r| r.get(0),
            )?;
            let ungraded: i64 = conn.query_row(
                "select count(*) from tasks t
                  where t.status = 'completed' and t.deleted_at is null
                    and t.quality_review_count = 0
                    and coalesce(t.stats_excluded, 0) = 0
                    and exists (select 1 from runs r where r.task_id = t.id and r.kind = 'work')",
                [],
                |r| r.get(0),
            )?;
            Ok((graded, ungraded))
        })
        .map_err(err_str)?;

    let failures: Vec<Value> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select status, count(*) as n,
                        (select failure_reason from quality_reviews q2
                          where q2.status = q1.status and q2.failure_reason is not null
                          order by q2.created_at desc limit 1) as reason
                   from quality_reviews q1
                  where status in ('failed', 'refused', 'pending', 'revoked')
                  group by status",
            )?;
            let mut list = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(r) = list.next()? {
                out.push(json!({
                    "status": r.get::<_, String>(0)?,
                    "count": r.get::<_, i64>(1)?,
                    "lastReason": r.get::<_, Option<String>>(2)?,
                }));
            }
            Ok(out)
        })
        .map_err(err_str)?;

    Ok(json!({
        "generatedAt": now_ms(),
        "rubricVersion": RUBRIC_VERSION,
        "weights": rubric_weights_json(),
        "labels": rubric_labels_json(),
        "keys": keys_json,
        "reviewers": reviewers,
        "graders": graders,
        "adapterLabels": adapter_labels(state),
        "totalReviews": reviews.len(),
        "gradedTasks": graded_tasks,
        "ungradedTasks": ungraded_tasks,
        "failures": failures,
    }))
}

fn rpc_quality_ungraded(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let limit = opt_i64(params, "limit").unwrap_or(25).clamp(1, 200);
    let rows: Vec<Value> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select t.id, t.seq, t.title, t.project_id, t.updated_at,
                        (select r.adapter_id from runs r
                          where r.task_id = t.id and r.kind = 'work'
                            and coalesce(r.outcome, '') <> 'failed'
                          order by r.started_at desc limit 1) as adapter_id,
                        (select r.model from runs r
                          where r.task_id = t.id and r.kind = 'work'
                            and coalesce(r.outcome, '') <> 'failed'
                          order by r.started_at desc limit 1) as model
                   from tasks t
                  where t.status = 'completed'
                    and t.deleted_at is null
                    and coalesce(t.stats_excluded, 0) = 0
                    and t.quality_review_count = 0
                    and exists (select 1 from runs r where r.task_id = t.id and r.kind = 'work')
                  order by t.updated_at desc
                  limit ?",
            )?;
            let mut list = stmt.query((limit,))?;
            let mut out = Vec::new();
            while let Some(r) = list.next()? {
                let title: String = r.get(2)?;
                out.push(json!({
                    "taskId": r.get::<_, String>(0)?,
                    "seq": r.get::<_, i64>(1)?,
                    "title": truncate_chars(&title, 400),
                    "projectId": r.get::<_, Option<String>>(3)?,
                    "finishedAt": r.get::<_, i64>(4)?,
                    "adapterId": r.get::<_, Option<String>>(5)?,
                    "model": r.get::<_, Option<String>>(6)?,
                }));
            }
            Ok(out)
        })
        .map_err(err_str)?;
    Ok(Value::Array(rows))
}

struct QueueCandidate {
    id: String,
    seq: i64,
    title: String,
    project_id: Option<String>,
    updated_at: i64,
    quality_review_count: i64,
    quality_review_score: Option<f64>,
    non_gradable: bool,
    branch: Option<String>,
    landed_base_sha: Option<String>,
    landed_head_sha: Option<String>,
    landing_target: Option<String>,
    commits: Option<String>,
    cache_fingerprint: Option<String>,
    cache_ok: Option<i64>,
    cache_reason: Option<String>,
    cache_checked_at: Option<i64>,
}

struct QueueVerdict {
    ok: bool,
    reason: String,
    pending: bool,
    checked_at: Option<i64>,
}

struct QueueSnapshot {
    candidates: Vec<QueueCandidate>,
    verdicts: HashMap<String, QueueVerdict>,
    authors: HashMap<String, Vec<(String, Option<String>)>>,
    graded: HashMap<String, Vec<(String, Option<String>)>>,
    grading_tasks: HashSet<String>,
}

fn build_queue_snapshot(state: &RpcState) -> Result<QueueSnapshot, String> {
    let now = now_ms();
    let candidates: Vec<QueueCandidate> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select t.id, t.seq, substr(t.title, 1, 400) as title, t.project_id,
                        t.updated_at, t.quality_review_count, t.quality_review_score,
                        t.non_gradable, t.branch, t.landed_base_sha, t.landed_head_sha,
                        t.landing_target,
                        (select group_concat(sha) from (select sha from task_commits where task_id = t.id order by sha)) as commits,
                        c.fingerprint, c.ok, c.reason, c.checked_at
                   from tasks t
                   left join review_range_cache c on c.task_id = t.id
                  where t.status = 'completed'
                    and t.deleted_at is null
                    and coalesce(t.stats_excluded, 0) = 0
                    and exists (select 1 from runs r where r.task_id = t.id and r.kind = 'work')
                  order by t.updated_at desc, t.seq desc",
            )?;
            let mut list = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(r) = list.next()? {
                out.push(QueueCandidate {
                    id: r.get(0)?,
                    seq: r.get(1)?,
                    title: r.get(2)?,
                    project_id: r.get(3)?,
                    updated_at: r.get(4)?,
                    quality_review_count: r.get(5)?,
                    quality_review_score: r.get(6)?,
                    non_gradable: r.get::<_, i64>(7)? != 0,
                    branch: r.get(8)?,
                    landed_base_sha: r.get(9)?,
                    landed_head_sha: r.get(10)?,
                    landing_target: r.get(11)?,
                    commits: r.get(12)?,
                    cache_fingerprint: r.get(13)?,
                    cache_ok: r.get(14)?,
                    cache_reason: r.get(15)?,
                    cache_checked_at: r.get(16)?,
                });
            }
            Ok(out)
        })
        .map_err(err_str)?;

    let mut authors: HashMap<String, Vec<(String, Option<String>)>> = HashMap::new();
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select r.task_id, coalesce(r.adapter_id, w.adapter_id) as adapter_id,
                        r.model, max(r.started_at) as last_at
                   from runs r
                   join tasks t on t.id = r.task_id
                   left join workers w on w.id = r.worker_id
                  where t.status = 'completed'
                    and t.deleted_at is null
                    and coalesce(t.stats_excluded, 0) = 0
                    and r.kind = 'work'
                    and coalesce(r.outcome, '') <> 'failed'
                    and coalesce(r.adapter_id, w.adapter_id) is not null
                  group by r.task_id, coalesce(r.adapter_id, w.adapter_id)
                  order by last_at asc",
            )?;
            let mut list = stmt.query([])?;
            while let Some(r) = list.next()? {
                authors
                    .entry(r.get::<_, String>(0)?)
                    .or_default()
                    .push((r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?));
            }
            Ok(())
        })
        .map_err(err_str)?;

    let mut graded: HashMap<String, Vec<(String, Option<String>)>> = HashMap::new();
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select distinct q.task_id, q.reviewer_adapter, q.reviewer_model
                   from quality_reviews q
                   join tasks t on t.id = q.task_id
                  where t.status = 'completed'
                    and t.deleted_at is null
                    and coalesce(t.stats_excluded, 0) = 0
                    and q.status = 'complete'
                    and q.composite is not null
                  order by q.reviewer_adapter, q.reviewer_model",
            )?;
            let mut list = stmt.query([])?;
            while let Some(r) = list.next()? {
                graded
                    .entry(r.get::<_, String>(0)?)
                    .or_default()
                    .push((r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?));
            }
            Ok(())
        })
        .map_err(err_str)?;

    let grading_tasks: HashSet<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select distinct task_id from quality_reviews where status = 'pending'",
            )?;
            let mut list = stmt.query([])?;
            let mut set = HashSet::new();
            while let Some(r) = list.next()? {
                set.insert(r.get::<_, String>(0)?);
            }
            Ok(set)
        })
        .map_err(err_str)?;

    let workers = active_workers(state)?;
    let mut projects: HashMap<String, Project> = HashMap::new();
    for c in &candidates {
        if let Some(ref pid) = c.project_id {
            if !projects.contains_key(pid) {
                if let Some(p) = state.db.get_project(pid).map_err(err_str)? {
                    projects.insert(pid.clone(), p);
                }
            }
        }
    }

    let mut verdicts: HashMap<String, QueueVerdict> = HashMap::new();
    for c in &candidates {
        let author_set: HashSet<String> = authors
            .get(&c.id)
            .map(|v| v.iter().map(|(a, _)| a.clone()).collect())
            .unwrap_or_default();
        let graded_set: HashSet<String> = graded
            .get(&c.id)
            .map(|v| v.iter().map(|(a, _)| a.clone()).collect())
            .unwrap_or_default();
        let peers = review_candidates(state, &workers, &author_set, &graded_set, false);

        let verdict = if c.non_gradable {
            QueueVerdict {
                ok: false,
                reason: "marked non-gradable by operator".to_string(),
                pending: false,
                checked_at: None,
            }
        } else if peers.candidates.is_empty() {
            QueueVerdict {
                ok: false,
                reason: peers.reason,
                pending: false,
                checked_at: None,
            }
        } else if let Some(ref pid) = c.project_id {
            let Some(project) = projects.get(pid) else {
                verdicts.insert(
                    c.id.clone(),
                    QueueVerdict {
                        ok: false,
                        reason: "this task has no project to read".to_string(),
                        pending: false,
                        checked_at: None,
                    },
                );
                continue;
            };
            let project_target = project_landing_target(project);
            let target = task_landing_target(c.landing_target.as_deref(), project);
            let fingerprint = serde_json::to_string(&json!([
                project.root,
                target,
                project_target,
                c.branch,
                c.landed_base_sha,
                c.landed_head_sha,
                c.commits
            ]))
            .unwrap_or_default();
            if c.cache_fingerprint.as_deref() == Some(fingerprint.as_str())
                && c.cache_checked_at
                    .is_some_and(|at| now - at < RANGE_FRESH_MS)
            {
                QueueVerdict {
                    ok: c.cache_ok == Some(1),
                    reason: c.cache_reason.clone().unwrap_or_default(),
                    pending: false,
                    checked_at: c.cache_checked_at,
                }
            } else {
                // Non-blocking cache miss matching `src/daemon/reviewread.ts`:
                // return `pending: true` immediately and resolve the Git range in the background
                // (capped at 2 concurrent workers; unavailable repositories stay unknown for 30s).
                const RETRY_MS: i64 = 30_000;
                struct RangeJob {
                    state: RpcState,
                    task_id: String,
                    branch: Option<String>,
                    landed_base_sha: Option<String>,
                    landed_head_sha: Option<String>,
                    project_root: String,
                    target: String,
                    project_target: String,
                    fingerprint: String,
                }
                struct RangePool {
                    active: usize,
                    inflight: HashSet<String>,
                    queue: std::collections::VecDeque<RangeJob>,
                    retries: HashMap<String, i64>,
                }
                static RANGE_POOL: OnceLock<Mutex<RangePool>> = OnceLock::new();
                let pool = RANGE_POOL.get_or_init(|| {
                    Mutex::new(RangePool {
                        active: 0,
                        inflight: HashSet::new(),
                        queue: std::collections::VecDeque::new(),
                        retries: HashMap::new(),
                    })
                });

                fn drain_pool(pool: &'static Mutex<RangePool>) {
                    loop {
                        let job = {
                            let Ok(mut p) = pool.lock() else { return };
                            if p.active >= 2 {
                                return;
                            }
                            let Some(job) = p.queue.pop_front() else {
                                return;
                            };
                            p.active += 1;
                            job
                        };
                        let _ = std::thread::Builder::new()
                            .name("ws-review-range".to_string())
                            .spawn(move || {
                                let repo_available =
                                    git(Path::new(&job.project_root), &["rev-parse", "--git-dir"])
                                        .is_ok();
                                if repo_available {
                                    let res = resolve_range(
                                        &job.state,
                                        RangeQuery {
                                            task_id: &job.task_id,
                                            branch: job.branch.as_deref(),
                                            landed_base_sha: job.landed_base_sha.as_deref(),
                                            landed_head_sha: job.landed_head_sha.as_deref(),
                                            project_root: &job.project_root,
                                            target: &job.target,
                                            project_target: &job.project_target,
                                        },
                                    );
                                    let (ok, reason) = match res {
                                        Ok(_) => (true, String::new()),
                                        Err(r) => (false, r),
                                    };
                                    let checked_at = now_ms();
                                    let _ = job.state.db.write(|tx| {
                                        let exists: Option<i64> = tx
                                            .query_row(
                                                "select 1 from tasks where id = ?",
                                                (&job.task_id,),
                                                |r| r.get(0),
                                            )
                                            .ok();
                                        if exists.is_some() {
                                            tx.execute(
                                                "insert into review_range_cache (task_id, fingerprint, ok, reason, checked_at)
                                                 values (?, ?, ?, ?, ?)
                                                 on conflict(task_id) do update set
                                                   fingerprint = excluded.fingerprint,
                                                   ok = excluded.ok,
                                                   reason = excluded.reason,
                                                   checked_at = excluded.checked_at",
                                                (
                                                    &job.task_id,
                                                    &job.fingerprint,
                                                    if ok { 1i64 } else { 0i64 },
                                                    &reason,
                                                    checked_at,
                                                ),
                                            )?;
                                        }
                                        Ok(())
                                    });
                                    if let Ok(mut p) = pool.lock() {
                                        p.retries.remove(&job.task_id);
                                        p.inflight.remove(&job.task_id);
                                        p.active = p.active.saturating_sub(1);
                                    }
                                } else if let Ok(mut p) = pool.lock() {
                                    // Unavailable/missing repository: leave cache empty (unknown) with backoff.
                                    p.retries.insert(job.task_id.clone(), now_ms() + RETRY_MS);
                                    p.inflight.remove(&job.task_id);
                                    p.active = p.active.saturating_sub(1);
                                }
                                drain_pool(pool);
                            });
                    }
                }

                let should_enqueue = pool
                    .lock()
                    .map(|mut p| {
                        let retry_at = p.retries.get(&c.id).copied().unwrap_or(0);
                        if retry_at > now || !p.inflight.insert(c.id.clone()) {
                            false
                        } else {
                            p.queue.push_back(RangeJob {
                                state: state.clone(),
                                task_id: c.id.clone(),
                                branch: c.branch.clone(),
                                landed_base_sha: c.landed_base_sha.clone(),
                                landed_head_sha: c.landed_head_sha.clone(),
                                project_root: project.root.clone(),
                                target: target.clone(),
                                project_target: project_target.clone(),
                                fingerprint: fingerprint.clone(),
                            });
                            true
                        }
                    })
                    .unwrap_or(false);
                if should_enqueue {
                    drain_pool(pool);
                }
                QueueVerdict {
                    ok: false,
                    reason: String::new(),
                    pending: true,
                    checked_at: None,
                }
            }
        } else {
            // Project-less tasks skip range resolution (matching reviewread.ts:152).
            QueueVerdict {
                ok: true,
                reason: String::new(),
                pending: false,
                checked_at: None,
            }
        };
        verdicts.insert(c.id.clone(), verdict);
    }

    Ok(QueueSnapshot {
        candidates,
        verdicts,
        authors,
        graded,
        grading_tasks,
    })
}

fn rpc_quality_queue(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let filter = match opt_str(params, "filter") {
        Some("all") => "all",
        Some("one") => "one",
        Some("many") => "many",
        _ => "none",
    };
    let limit = opt_i64(params, "limit").unwrap_or(25).clamp(1, 200) as usize;
    let offset = opt_i64(params, "offset").unwrap_or(0).max(0) as usize;
    let gradable_only = opt_bool(params, "gradableOnly").unwrap_or(false);

    let snap = build_queue_snapshot(state)?;
    let matching: Vec<&QueueCandidate> = snap
        .candidates
        .iter()
        .filter(|r| {
            let filter_ok = match filter {
                "all" => true,
                "none" => r.quality_review_count == 0,
                "one" => r.quality_review_count == 1,
                _ => r.quality_review_count >= 2,
            };
            if !filter_ok {
                return false;
            }
            if !gradable_only {
                return true;
            }
            snap.verdicts
                .get(&r.id)
                .is_some_and(|v| v.ok || v.pending)
        })
        .collect();

    let total = matching.len();
    let pending = matching
        .iter()
        .filter(|r| snap.verdicts.get(&r.id).is_some_and(|v| v.pending))
        .count();

    let rows: Vec<Value> = matching
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|r| {
            let v = &snap.verdicts[&r.id];
            let author = snap.authors.get(&r.id).and_then(|list| list.last());
            let graded_by: Vec<Value> = snap
                .graded
                .get(&r.id)
                .map(|list| {
                    list.iter()
                        .map(|(a, m)| json!({ "adapterId": a, "model": m }))
                        .collect()
                })
                .unwrap_or_default();
            json!({
                "taskId": r.id,
                "seq": r.seq,
                "title": r.title,
                "projectId": r.project_id,
                "finishedAt": r.updated_at,
                "adapterId": author.map(|(a, _)| a.as_str()),
                "model": author.and_then(|(_, m)| m.as_deref()),
                "reviewCount": r.quality_review_count,
                "score": r.quality_review_score,
                "gradedBy": graded_by,
                "eligible": v.ok,
                "eligibilityPending": v.pending,
                "eligibilityCheckedAt": v.checked_at,
                "ineligibleReason": v.reason,
                "grading": snap.grading_tasks.contains(&r.id),
            })
        })
        .collect();

    Ok(json!({
        "rows": rows,
        "total": total,
        "pending": pending,
        "adapterLabels": adapter_labels(state),
    }))
}

fn rpc_quality_coverage(state: &RpcState) -> Result<Value, String> {
    let snap = build_queue_snapshot(state)?;
    let mut none = 0usize;
    let mut one = 0usize;
    let mut many = 0usize;
    let mut total = 0usize;
    let mut ungradable = 0usize;
    let mut pending = 0usize;

    for r in &snap.candidates {
        let v = &snap.verdicts[&r.id];
        if v.pending {
            pending += 1;
        } else if !v.ok {
            ungradable += 1;
        } else {
            total += 1;
            if r.quality_review_count == 0 {
                none += 1;
            } else if r.quality_review_count == 1 {
                one += 1;
            } else {
                many += 1;
            }
        }
    }

    let mut out = json!({
        "none": none,
        "one": one,
        "many": many,
        "total": total,
        "ungradable": ungradable,
    });
    if pending > 0 {
        out["pending"] = json!(pending);
    }
    Ok(out)
}

// =========================================================================== quality.batch.*

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchEntry {
    task_id: String,
    seq: i64,
    title: String,
    subject_adapter: Option<String>,
    subject_model: Option<String>,
    state: String,
    composite: Option<f64>,
    reviewer: Option<String>,
    reviewer_model: Option<String>,
    reason: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct GradeBatch {
    id: String,
    started_at: i64,
    finished_at: Option<i64>,
    state: String,
    requested: Option<i64>,
    threshold: i64,
    entries: Vec<BatchEntry>,
    graded: usize,
    skipped: usize,
    grading: usize,
    queued: usize,
}

impl GradeBatch {
    fn tally(&self) -> Self {
        let mut out = self.clone();
        out.graded = out.entries.iter().filter(|e| e.state == "graded").count();
        out.skipped = out.entries.iter().filter(|e| e.state == "skipped").count();
        out.grading = out.entries.iter().filter(|e| e.state == "grading").count();
        out.queued = out.entries.iter().filter(|e| e.state == "queued").count();
        out
    }
}

fn batch_store() -> &'static Mutex<HashMap<PathBuf, GradeBatch>> {
    BATCHES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn rpc_quality_batch_start(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    {
        let guard = batch_store().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&state.data_dir) {
            if existing.state == "running" {
                return Ok(json!({
                    "ok": false,
                    "reason": "a batch is already running — wait for it or stop it first"
                }));
            }
        }
    }

    let requested: Option<i64> = match params.and_then(|p| p.get("count")) {
        Some(Value::Number(n)) => n.as_i64().map(|c| c.clamp(1, 500)),
        _ => None,
    };
    let target_count = requested.unwrap_or(500) as usize;
    let threshold = opt_i64(params, "threshold").unwrap_or(1).max(1);

    let snap = build_queue_snapshot(state)?;
    let workers = active_workers(state)?;
    let mut entries = Vec::new();
    for c in &snap.candidates {
        if entries.len() >= target_count {
            break;
        }
        if c.quality_review_count >= threshold {
            continue;
        }
        if !snap.verdicts.get(&c.id).is_some_and(|v| v.ok) {
            continue;
        }
        let author_set: HashSet<String> = snap
            .authors
            .get(&c.id)
            .map(|v| v.iter().map(|(a, _)| a.clone()).collect())
            .unwrap_or_default();
        let graded_set: HashSet<String> = snap
            .graded
            .get(&c.id)
            .map(|v| v.iter().map(|(a, _)| a.clone()).collect())
            .unwrap_or_default();
        let avail = review_candidates(state, &workers, &author_set, &graded_set, true);
        if avail.candidates.is_empty() {
            continue;
        }
        let last_author = snap.authors.get(&c.id).and_then(|list| list.last());
        entries.push(BatchEntry {
            task_id: c.id.clone(),
            seq: c.seq,
            title: c.title.clone(),
            subject_adapter: last_author.map(|(a, _)| a.clone()),
            subject_model: last_author.and_then(|(_, m)| m.clone()),
            state: "queued".to_string(),
            composite: None,
            reviewer: None,
            reviewer_model: None,
            reason: String::new(),
        });
    }

    if entries.is_empty() {
        return Ok(json!({
            "ok": false,
            "reason": "no finished task matches that filter, so there is nothing to grade"
        }));
    }

    let queued = entries.len();
    let batch = GradeBatch {
        id: Uuid::new_v4().to_string(),
        started_at: now_ms(),
        finished_at: None,
        state: "running".to_string(),
        requested,
        threshold,
        entries,
        graded: 0,
        skipped: 0,
        grading: 0,
        queued,
    };
    let tallied = batch.tally();
    batch_store()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(state.data_dir.clone(), batch);
    Ok(json!({ "ok": true, "batch": tallied }))
}

fn rpc_quality_batch(state: &RpcState) -> Result<Value, String> {
    let guard = batch_store().lock().unwrap_or_else(|e| e.into_inner());
    match guard.get(&state.data_dir) {
        Some(batch) => serde_json::to_value(batch.tally()).map_err(err_str),
        None => Ok(Value::Null),
    }
}

fn rpc_quality_batch_cancel(state: &RpcState) -> Result<Value, String> {
    let mut guard = batch_store().lock().unwrap_or_else(|e| e.into_inner());
    let Some(batch) = guard.get_mut(&state.data_dir) else {
        return Ok(json!({ "ok": false, "reason": "no batch is running" }));
    };
    if batch.state != "running" {
        return Ok(json!({ "ok": false, "reason": "no batch is running" }));
    }
    for entry in &mut batch.entries {
        if entry.state == "queued" {
            entry.state = "skipped".to_string();
            entry.reason = "the batch was stopped before this task was reached".to_string();
        }
    }
    if batch.entries.iter().all(|e| e.state != "grading") {
        batch.state = "cancelled".to_string();
        batch.finished_at = Some(now_ms());
    }
    let tallied = batch.tally();
    Ok(json!({ "ok": true, "batch": tallied }))
}

// =========================================================================== active time & pace

struct RunSpan {
    id: String,
    started_at: i64,
    ended_at: Option<i64>,
    last_sign_at: Option<Option<i64>>,
}

fn merge_waits(waits: &[(i64, Option<i64>)], from: i64, to: i64) -> Vec<(i64, i64)> {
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

fn timing_for_tasks(state: &RpcState, task_ids: &[String], now: i64) -> HashMap<String, i64> {
    let mut out: HashMap<String, i64> = HashMap::new();
    if task_ids.is_empty() {
        return out;
    }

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
                    and r.kind = 'work'",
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

    let mut waits_by_run: HashMap<String, Vec<(i64, Option<i64>)>> = HashMap::new();
    for chunk in all_run_ids.chunks(400) {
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

    for id in task_ids {
        let Some(mut runs) = spans_by_task.remove(id) else {
            out.insert(id.clone(), 0);
            continue;
        };
        runs.sort_by_key(|r| r.started_at);
        let mut active_ms = 0i64;
        for run in &runs {
            let ended_at = match run.ended_at {
                None => None,
                Some(raw_end) => match run.last_sign_at {
                    None => Some(raw_end),
                    Some(None) => continue,
                    Some(Some(last)) if last > run.started_at => Some(last),
                    Some(Some(_)) => continue,
                },
            };
            let end = ended_at.unwrap_or(now);
            if end <= run.started_at {
                continue;
            }
            let raw = waits_by_run
                .get(&run.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let merged = merge_waits(raw, run.started_at, end);
            let served: i64 = merged.iter().map(|&(a, b)| b - a).sum();
            if ended_at.is_some() {
                active_ms += (end - run.started_at - served).max(0);
            } else {
                let blocked_now = raw.iter().any(|&(wf, wt)| wt.is_none() && wf <= now);
                if blocked_now {
                    if let Some(&(cur_from, cur_to)) = merged.last() {
                        let prior_blocked = served - (cur_to - cur_from);
                        active_ms += (cur_from - run.started_at - prior_blocked).max(0);
                    }
                } else {
                    active_ms += (now - (run.started_at + served)).max(0);
                }
            }
        }
        out.insert(id.clone(), active_ms);
    }

    out
}

#[derive(Debug, Clone)]
struct Credit {
    adapter_id: String,
    model: Option<String>,
    session_id: Option<String>,
}

fn credited_keys(state: &RpcState, task_ids: &[String]) -> HashMap<String, Credit> {
    let mut out = HashMap::new();
    for chunk in task_ids.chunks(400) {
        let ids_json = serde_json::to_string(chunk).unwrap_or_else(|_| "[]".to_string());
        let _ = state.db.read(|conn| {
            let mut stmt = conn.prepare(
                "select r.task_id, coalesce(r.adapter_id, w.adapter_id) as adapter_id,
                        r.model, r.session_id, max(r.started_at) as last_at
                   from runs r
                   left join workers w on w.id = r.worker_id
                  where r.task_id in (select value from json_each(?1))
                    and r.kind = 'work'
                    and coalesce(r.outcome, '') <> 'failed'
                    and coalesce(r.adapter_id, w.adapter_id) is not null
                  group by r.task_id",
            )?;
            let mut list = stmt.query((&ids_json,))?;
            while let Some(r) = list.next()? {
                let task_id: String = r.get(0)?;
                let adapter_id: Option<String> = r.get(1)?;
                if let Some(aid) = adapter_id {
                    out.insert(
                        task_id,
                        Credit {
                            adapter_id: aid,
                            model: r.get(2)?,
                            session_id: r.get(3)?,
                        },
                    );
                }
            }
            Ok(())
        });
    }
    out
}

struct PaceKey {
    adapter_id: String,
    model: Option<String>,
    samples: usize,
    median_active_ms: f64,
    ratio: f64,
    factor: f64,
}

struct PaceFactors {
    keys: Vec<PaceKey>,
    neutral_active_ms: f64,
    samples: usize,
}

fn shrink_pace(ratio: f64, samples: usize) -> f64 {
    if ratio <= 0.0 || ratio.is_nan() {
        return 1.0;
    }
    let pulled = (ratio.ln() * (samples as f64 / (samples as f64 + PACE_SHRINK_K))).exp();
    pulled.clamp(PACE_FACTOR_FLOOR, PACE_FACTOR_CEILING)
}

fn pace_value(factor: f64) -> f64 {
    if factor <= 0.0 || factor.is_nan() {
        return 0.0;
    }
    let scaled = (-factor.ln() / 4.0f64.ln()).clamp(-1.0, 1.0);
    if scaled == 0.0 {
        0.0
    } else {
        scaled
    }
}

fn format_minutes(ms: f64) -> String {
    if ms <= 0.0 || ms.is_nan() {
        return "n/a".to_string();
    }
    let m = ms / 60_000.0;
    if m >= 60.0 {
        format!("{:.1}h", m / 60.0)
    } else {
        format!("{m:.0}m")
    }
}

fn compute_pace_factors(state: &RpcState, now: i64) -> PaceFactors {
    let ids: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from tasks
                  where status = 'completed'
                    and deleted_at is null
                    and coalesce(stats_excluded, 0) = 0
                  order by updated_at desc
                  limit ?",
            )?;
            let mut list = stmt.query((PACE_SAMPLE_LIMIT as i64,))?;
            let mut out = Vec::new();
            while let Some(r) = list.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .unwrap_or_default();

    let timings = timing_for_tasks(state, &ids, now);
    let credits = credited_keys(state, &ids);
    let mut per_key: HashMap<(String, Option<String>), Vec<f64>> = HashMap::new();
    let mut all_vals: Vec<f64> = Vec::new();

    for id in &ids {
        let active = timings.get(id).copied().unwrap_or(0);
        if active < MIN_ACTIVE_MS {
            continue;
        }
        let Some(credit) = credits.get(id) else {
            continue;
        };
        let v = active as f64;
        all_vals.push(v);
        per_key
            .entry((credit.adapter_id.clone(), credit.model.clone()))
            .or_default()
            .push(v);
    }

    let neutral = if all_vals.is_empty() {
        0.0
    } else {
        (all_vals.iter().map(|v| v.ln()).sum::<f64>() / all_vals.len() as f64).exp()
    };

    let mut keys: Vec<PaceKey> = per_key
        .into_iter()
        .map(|((adapter_id, model), vals)| {
            let med = median_f64(&vals).unwrap_or(0.0);
            let ratio = if neutral > 0.0 && med > 0.0 {
                med / neutral
            } else {
                1.0
            };
            let factor = shrink_pace(ratio, vals.len());
            PaceKey {
                adapter_id,
                model,
                samples: vals.len(),
                median_active_ms: med,
                ratio,
                factor,
            }
        })
        .collect();
    keys.sort_by(|a, b| a.factor.total_cmp(&b.factor));

    PaceFactors {
        keys,
        neutral_active_ms: neutral,
        samples: all_vals.len(),
    }
}

struct PaceReading {
    factor: f64,
    samples: usize,
    median_active_ms: Option<f64>,
    basis: String,
}

fn pace_for(factors: &PaceFactors, adapter_id: &str, model: Option<&str>) -> PaceReading {
    if let Some(exact) = factors
        .keys
        .iter()
        .find(|k| k.adapter_id == adapter_id && k.model.as_deref() == model)
    {
        let model_suffix = model.map(|m| format!("/{m}")).unwrap_or_default();
        return PaceReading {
            factor: exact.factor,
            samples: exact.samples,
            median_active_ms: Some(exact.median_active_ms),
            basis: format!(
                "{} median active time over {} finished task(s) on {adapter_id}{model_suffix}, against a fleet median of {} (×{:.2}, shrunk to ×{:.2})",
                format_minutes(exact.median_active_ms),
                exact.samples,
                format_minutes(factors.neutral_active_ms),
                exact.ratio,
                exact.factor
            ),
        };
    }

    let same_adapter: Vec<&PaceKey> = factors
        .keys
        .iter()
        .filter(|k| k.adapter_id == adapter_id)
        .collect();
    if !same_adapter.is_empty() {
        let samples: usize = same_adapter.iter().map(|k| k.samples).sum();
        let meds: Vec<f64> = same_adapter.iter().map(|k| k.median_active_ms).collect();
        let pooled = median_f64(&meds).unwrap_or(0.0);
        let ratio = if factors.neutral_active_ms > 0.0 {
            pooled / factors.neutral_active_ms
        } else {
            1.0
        };
        return PaceReading {
            factor: shrink_pace(ratio, samples),
            samples,
            median_active_ms: Some(pooled),
            basis: format!(
                "no finished task on {adapter_id}/{} yet, so this account's other models are pooled: {} median over {samples} task(s)",
                model.unwrap_or("?"),
                format_minutes(pooled)
            ),
        };
    }

    PaceReading {
        factor: 1.0,
        samples: 0,
        median_active_ms: None,
        basis: format!("nothing has finished on {adapter_id} yet — unmeasured scores 0, never a guess"),
    }
}

// =========================================================================== benchmarks & fitness

#[derive(Debug, Clone, Deserialize)]
struct BenchmarkSource {
    name: String,
    url: String,
    retrieved: String,
}

#[derive(Debug, Clone, Deserialize)]
struct BenchmarkModelEntry {
    id: String,
    agentic: Option<f64>,
    basis: String,
    source: Option<String>,
    note: String,
}

#[derive(Debug, Clone, Deserialize)]
struct BenchmarkFamilyEntry {
    #[serde(rename = "match")]
    prefix: String,
    agentic: Option<f64>,
    basis: String,
    note: String,
}

#[derive(Debug, Clone, Deserialize)]
struct BenchmarkFile {
    id: String,
    effective_from: String,
    #[serde(default)]
    sources: Vec<BenchmarkSource>,
    #[serde(default)]
    models: Vec<BenchmarkModelEntry>,
    #[serde(default)]
    families: Vec<BenchmarkFamilyEntry>,
}

struct BenchmarkPrior {
    agentic: Option<f64>,
    basis: String,
    source: Option<String>,
}

fn load_benchmarks(state: &RpcState) -> Vec<BenchmarkFile> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();

    let user_dir = state.data_dir.join("benchmarks");
    if let Ok(entries) = std::fs::read_dir(&user_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Ok(raw) = std::fs::read_to_string(&path) {
                if let Ok(parsed) = serde_json::from_str::<BenchmarkFile>(&raw) {
                    if !parsed.id.is_empty() && seen.insert(parsed.id.clone()) {
                        found.push(parsed);
                    }
                }
            }
        }
    }

    let builtin = BUILTIN_BENCHMARK
        .get_or_init(|| serde_json::from_str::<BenchmarkFile>(BUILTIN_BENCHMARKS_JSON).ok());
    if let Some(b) = builtin {
        if seen.insert(b.id.clone()) {
            found.push(b.clone());
        }
    }
    found
}

fn benchmark_prior(files: &[BenchmarkFile], model_id: Option<&str>) -> BenchmarkPrior {
    let Some(model) = model_id.filter(|s| !s.is_empty()) else {
        return BenchmarkPrior {
            agentic: None,
            basis: "no model id was given, so no prior applies".to_string(),
            source: None,
        };
    };

    if let Some(rest) = model.strip_prefix("local-llm:") {
        let base = rest
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(rest)
            .to_lowercase();
        let family = benchmark_prior(files, Some(&base));
        return BenchmarkPrior {
            agentic: family.agentic,
            basis: format!("{} (local model '{model}', matched by its file name)", family.basis),
            source: family.source,
        };
    }

    for file in files {
        if let Some(exact) = file.models.iter().find(|m| m.id == model) {
            let basis = match exact.agentic {
                None => format!(
                    "{}: '{model}' has no published or inferred score — {}",
                    file.id, exact.note
                ),
                Some(a) => format!(
                    "{}: '{model}' is {} at {a:.2} — {}",
                    file.id, exact.basis, exact.note
                ),
            };
            return BenchmarkPrior {
                agentic: exact.agentic,
                basis,
                source: exact.source.clone(),
            };
        }
    }

    let mut best: Option<(&BenchmarkFamilyEntry, &str)> = None;
    for file in files {
        for fam in &file.families {
            if !model.starts_with(&fam.prefix) {
                continue;
            }
            if best.is_none_or(|(prev, _)| fam.prefix.len() > prev.prefix.len()) {
                best = Some((fam, &file.id));
            }
        }
    }
    if let Some((fam, file_id)) = best {
        let basis = match fam.agentic {
            None => format!(
                "{file_id}: no family prior for '{model}' (matched '{}') — {}",
                fam.prefix, fam.note
            ),
            Some(a) => format!(
                "{file_id}: '{model}' matched family '{}', {} at {a:.2} — {}",
                fam.prefix, fam.basis, fam.note
            ),
        };
        return BenchmarkPrior {
            agentic: fam.agentic,
            basis,
            source: None,
        };
    }

    BenchmarkPrior {
        agentic: None,
        basis: format!(
            "no benchmark file names '{model}' or a family prefix of it — unknown, not a guess"
        ),
        source: None,
    }
}

struct Fitness {
    measured: Option<f64>,
    samples: usize,
    value: Option<f64>,
    basis: String,
}

fn fitness_for(
    benchmarks: &[BenchmarkFile],
    keys: &[QualityKeyAgg],
    adapter_id: &str,
    model: Option<&str>,
) -> Fitness {
    let exact = keys
        .iter()
        .find(|k| k.adapter_id == adapter_id && k.model.as_deref() == model);
    let level = exact.or_else(|| {
        keys.iter()
            .find(|k| k.adapter_id == adapter_id && k.model.is_none())
    });
    let level_note = if exact.is_some() {
        format!("the exact ({adapter_id}, {}) key", model.unwrap_or("?"))
    } else if level.is_some() {
        format!("{adapter_id}'s adapter-wide level (no review of this model recorded a model id)")
    } else {
        "no quality review of this key at all".to_string()
    };

    let prior_info = benchmark_prior(benchmarks, model);
    let prior = prior_info.agentic;
    let n = level.map(|k| k.clean).unwrap_or(0);
    let measured = level
        .and_then(|k| k.clean_composite)
        .filter(|_| n > 0)
        .map(|c| c / 10.0);

    let (value, blend_note) = match (prior, measured) {
        (Some(p), Some(m)) => {
            let v = if p > 0.0 && m > 0.0 {
                ((FITNESS_K * p.ln() + n as f64 * m.ln()) / (n as f64 + FITNESS_K)).exp()
            } else {
                (FITNESS_K * p + n as f64 * m) / (n as f64 + FITNESS_K)
            };
            (
                Some(v),
                format!(
                    "blended from a benchmark prior of {p:.2} ({}) and {n} clean review(s) averaging {m:.2}, shrunk toward the prior with K={}",
                    prior_info.basis, FITNESS_K as i64
                ),
            )
        }
        (Some(p), None) => (
            Some(p),
            format!(
                "nothing has been graded on this key yet, so the benchmark prior stands alone ({})",
                prior_info.basis
            ),
        ),
        (None, Some(m)) => (
            Some(m),
            format!(
                "no benchmark prior exists for this model, so the answer rests entirely on {n} clean review(s) of an unbenchmarked model"
            ),
        ),
        (None, None) => (
            None,
            "neither a benchmark prior nor a clean review exists for this key".to_string(),
        ),
    };

    Fitness {
        measured,
        samples: n,
        value,
        basis: format!("{level_note}: {blend_note}"),
    }
}

// =========================================================================== routing.* RPCs

fn rpc_routing_decisions(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let limit = opt_i64(params, "limit").unwrap_or(5).clamp(1, 50);
    let offset = opt_i64(params, "offset").unwrap_or(0).max(0);

    let (decisions, total) = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, task_id, task_seq, task_title, project_id, chosen_worker_id,
                        chosen_label, objective_json, weights_json, formulas_json,
                        candidates_json, epsilon, basis, warm, decided_at
                   from routing_decisions
                  order by decided_at desc
                  limit ? offset ?",
            )?;
            let mut list = stmt.query((limit, offset))?;
            let mut out = Vec::new();
            while let Some(r) = list.next()? {
                let objective: Value =
                    serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or_else(|_| json!({}));
                let weights: Value =
                    serde_json::from_str(&r.get::<_, String>(8)?).unwrap_or_else(|_| json!({}));
                let formulas: Value =
                    serde_json::from_str(&r.get::<_, String>(9)?).unwrap_or_else(|_| json!({}));
                let candidates: Value = serde_json::from_str(&r.get::<_, String>(10)?)
                    .unwrap_or_else(|_| Value::Array(Vec::new()));
                out.push(json!({
                    "id": r.get::<_, String>(0)?,
                    "taskId": r.get::<_, Option<String>>(1)?,
                    "taskSeq": r.get::<_, Option<i64>>(2)?,
                    "taskTitle": r.get::<_, String>(3)?,
                    "projectId": r.get::<_, Option<String>>(4)?,
                    "chosenWorkerId": r.get::<_, Option<String>>(5)?,
                    "chosenLabel": r.get::<_, Option<String>>(6)?,
                    "objective": objective,
                    "weights": weights,
                    "weightFormulas": formulas,
                    "epsilon": r.get::<_, f64>(11)?,
                    "basis": r.get::<_, String>(12)?,
                    "warm": r.get::<_, i64>(13)? == 1,
                    "candidates": candidates,
                    "decidedAt": r.get::<_, i64>(14)?,
                }));
            }
            drop(list);
            drop(stmt);
            let total: i64 =
                conn.query_row("select count(*) from routing_decisions", [], |r| r.get(0))?;
            Ok((out, total))
        })
        .map_err(err_str)?;

    Ok(json!({
        "decisions": decisions,
        "total": total,
        "limit": limit,
        "offset": offset,
    }))
}

fn live_work_session_count(state: &RpcState, worker_id: &str) -> usize {
    let mut ids: HashSet<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from sessions
                  where worker_id = ?
                    and purpose = 'work'
                    and closed_at is null
                    and state not in ('closed', 'exited', 'failed')",
            )?;
            let mut list = stmt.query((worker_id,))?;
            let mut set = HashSet::new();
            while let Some(r) = list.next()? {
                set.insert(r.get::<_, String>(0)?);
            }
            Ok(set)
        })
        .unwrap_or_default();

    for s in state.sessions.sessions_for_worker(worker_id) {
        if s.closed_at.is_none() && s.task_id.is_some() {
            ids.insert(s.session_id);
        }
    }
    ids.len()
}

fn rpc_routing_velocity(state: &RpcState) -> Result<Value, String> {
    let now = now_ms();
    let objective = load_default_objective(&state.db);
    let w = objective_weights(objective);
    let factors = compute_pace_factors(state, now);
    let workers = active_workers(state)?;

    let worker_rows: Vec<Value> = workers
        .iter()
        .map(|worker| {
            let measured = pace_for(&factors, &worker.adapter_id, worker.default_model.as_deref());
            let snap = state
                .db
                .latest_quota_snapshot(&worker.id)
                .ok()
                .flatten()
                .map(|s| stamp_quota_freshness(s, false, now));
            let worst_window = snap.and_then(|d| {
                if d.stale {
                    None
                } else {
                    d.snapshot
                        .windows
                        .into_iter()
                        .max_by(|a, b| a.percent.total_cmp(&b.percent))
                }
            });
            let elig = build_account_eligibility(worker, &state.adapters);
            let unavailable = account_unavailability(&elig);
            let running = live_work_session_count(state, &worker.id);
            json!({
                "workerId": worker.id,
                "label": worker.label,
                "adapterId": worker.adapter_id,
                "medianActiveMs": measured.median_active_ms,
                "samples": measured.samples,
                "factor": measured.factor,
                "value": pace_value(measured.factor),
                "basis": measured.basis,
                "running": running,
                "maxConcurrent": worker.max_concurrent,
                "unavailable": unavailable,
                "windowPercent": worst_window.as_ref().map(|win| win.percent),
                "windowLabel": worst_window.as_ref().map(|win| {
                    if win.label.is_empty() {
                        win.id.as_str()
                    } else {
                        win.label.as_str()
                    }
                }),
            })
        })
        .collect();

    Ok(json!({
        "generatedAt": now,
        "objective": objective,
        "paceWeight": w.pace,
        "paceFormula": WeightName::Pace.formula(),
        "neutralActiveMs": factors.neutral_active_ms,
        "samples": factors.samples,
        "workers": worker_rows,
    }))
}

fn dispatch_counts_by_pair(state: &RpcState) -> HashMap<(String, String), (usize, usize)> {
    let mut counts: HashMap<(String, String), (usize, usize)> = HashMap::new();
    let _ = state.db.read(|conn| {
        let mut stmt = conn.prepare("select candidates_json, basis from routing_decisions")?;
        let mut list = stmt.query([])?;
        while let Some(r) = list.next()? {
            let raw: String = r.get(0)?;
            let basis: String = r.get(1)?;
            let Ok(cands) = serde_json::from_str::<Vec<Value>>(&raw) else {
                continue;
            };
            let Some(chosen) = cands
                .iter()
                .find(|c| c.get("chosen").and_then(Value::as_bool) == Some(true))
            else {
                continue;
            };
            let (Some(wid), Some(model)) = (
                chosen.get("workerId").and_then(Value::as_str),
                chosen.get("model").and_then(Value::as_str),
            ) else {
                continue;
            };
            let entry = counts
                .entry((wid.to_string(), model.to_string()))
                .or_insert((0, 0));
            entry.0 += 1;
            if basis == "explore" {
                entry.1 += 1;
            }
        }
        Ok(())
    });
    counts
}

fn routable_models_for_worker(worker: &Worker) -> (bool, HashSet<String>) {
    let mut routable = HashSet::new();
    let mut has_active_routes = false;
    if let Some(ref raw) = worker.model_routes_json {
        if let Ok(val) = serde_json::from_str::<Value>(raw) {
            for r in read_routes(&val) {
                if r.auto {
                    has_active_routes = true;
                    routable.insert(r.model);
                }
            }
        }
    }
    if !has_active_routes {
        if let Some(ref dm) = worker.default_model {
            if !dm.is_empty() {
                routable.insert(dm.clone());
            }
        }
        if let Some(ref dmj) = worker.default_models_json {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(dmj) {
                for v in map.values() {
                    if let Some(m) = v.as_str().filter(|s| !s.is_empty()) {
                        routable.insert(m.to_string());
                    }
                }
            }
        }
    }
    (has_active_routes, routable)
}

fn pair_cost_estimate(
    state: &RpcState,
    adapter_id: &str,
    model: &str,
) -> (Option<f64>, &'static str) {
    let prices: Vec<f64> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select list_usd from runs
                  where kind = 'work'
                    and outcome = 'completed'
                    and adapter_id = ?
                    and model = ?
                    and list_usd is not null
                  order by started_at desc
                  limit 200",
            )?;
            let mut list = stmt.query((adapter_id, model))?;
            let mut out = Vec::new();
            while let Some(r) = list.next()? {
                out.push(r.get::<_, f64>(0)?);
            }
            Ok(out)
        })
        .unwrap_or_default();
    if prices.is_empty() {
        return (None, "none");
    }
    let confidence = if prices.len() >= 10 {
        "high"
    } else if prices.len() >= 4 {
        "medium"
    } else {
        "low"
    };
    (median_f64(&prices), confidence)
}

fn rpc_routing_models(state: &RpcState) -> Result<Value, String> {
    let now = now_ms();
    let objective = load_default_objective(&state.db);
    let w = objective_weights(objective);
    let pace = compute_pace_factors(state, now);
    let dispatch_counts = dispatch_counts_by_pair(state);
    let reviews = load_review_agg_rows(state)?;
    let quality_keys = compute_quality_keys(&reviews);
    let benchmarks = load_benchmarks(state);
    let workers = active_workers(state)?;

    let mut active = false;
    let mut rows = Vec::new();

    for worker in &workers {
        let Ok(ad) = state.adapters.get(&worker.adapter_id) else {
            continue;
        };
        let cm_id = &ad.info().policy.cost_model_id;
        let Some(cm) = state.cost_models.get(cm_id) else {
            continue;
        };
        let (worker_active, routable) = routable_models_for_worker(worker);
        if worker_active {
            active = true;
        }
        let dated_quota = state
            .db
            .latest_quota_snapshot(&worker.id)
            .ok()
            .flatten()
            .map(|s| stamp_quota_freshness(s, false, now));

        for model in cm.model_ids() {
            let prior = benchmark_prior(&benchmarks, Some(model));
            let fit = fitness_for(&benchmarks, &quality_keys, &worker.adapter_id, Some(model));
            let (cost_usd, cost_confidence) = pair_cost_estimate(state, &worker.adapter_id, model);
            let paced = pace_for(&pace, &worker.adapter_id, Some(model));
            let pool = cm.model_spec(model).and_then(|s| s.pool);
            let pool_percent = dated_quota.as_ref().and_then(|d| {
                if d.stale {
                    None
                } else {
                    windows_for_pool(&d.snapshot.windows, pool.as_deref())
                        .into_iter()
                        .map(|win| win.percent)
                        .reduce(f64::max)
                }
            });
            let (dispatches, explorations) = dispatch_counts
                .get(&(worker.id.clone(), model.to_string()))
                .copied()
                .unwrap_or((0, 0));

            rows.push(json!({
                "workerId": worker.id,
                "label": worker.label,
                "adapterId": worker.adapter_id,
                "model": model,
                "routable": routable.contains(model),
                "prior": prior.agentic,
                "priorBasis": prior.basis,
                "priorSource": prior.source,
                "cleanComposite": fit.measured.map(|m| m * 10.0),
                "cleanSamples": fit.samples,
                "fitness": fit.value,
                "fitnessBasis": fit.basis,
                "costUsd": cost_usd,
                "costConfidence": cost_confidence,
                "paceFactor": if paced.samples > 0 { Some(paced.factor) } else { None },
                "paceSamples": paced.samples,
                "pool": pool,
                "poolPercent": pool_percent,
                "dispatches": dispatches,
                "explorations": explorations,
            }));
        }
    }

    let benchmark_sources: Vec<Value> = benchmarks
        .iter()
        .flat_map(|file| {
            file.sources.iter().map(move |src| {
                json!({
                    "fileId": file.id,
                    "effectiveFrom": file.effective_from,
                    "name": src.name,
                    "url": src.url,
                    "retrieved": src.retrieved,
                })
            })
        })
        .collect();

    Ok(json!({
        "generatedAt": now,
        "objective": objective,
        "active": active,
        "fitnessWeight": w.fitness,
        "fitnessFormula": WeightName::Fitness.formula(),
        "priceWeight": w.price,
        "priceFormula": WeightName::Price.formula(),
        "rows": rows,
        "benchmarkSources": benchmark_sources,
    }))
}

// =========================================================================== remote.* RPCs

fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        }
    }
    out
}

fn rpc_remote_push_key(state: &RpcState) -> Result<Value, String> {
    let existing = state
        .db
        .read(|conn| {
            let mut stmt =
                conn.prepare("select key, value from remote_config where key in ('vapidPublicKey', 'vapidPrivateKey')")?;
            let mut list = stmt.query([])?;
            let mut pub_k: Option<String> = None;
            let mut priv_k: Option<String> = None;
            while let Some(r) = list.next()? {
                let k: String = r.get(0)?;
                let v: String = r.get(1)?;
                let parsed = serde_json::from_str::<String>(&v).unwrap_or(v);
                if k == "vapidPublicKey" {
                    pub_k = Some(parsed);
                } else if k == "vapidPrivateKey" {
                    priv_k = Some(parsed);
                }
            }
            Ok((pub_k, priv_k))
        })
        .map_err(err_str)?;

    if let (Some(public_key), Some(_)) = existing {
        if !public_key.is_empty() {
            return Ok(json!({ "publicKey": public_key }));
        }
    }

    // Mint an uncompressed 65-byte P-256-shaped public key and 32-byte private key using CSPRNG UUIDv4 bytes.
    let mut pub_bytes = [0u8; 65];
    pub_bytes[0] = 0x04;
    for i in 0..4 {
        pub_bytes[1 + i * 16..1 + (i + 1) * 16].copy_from_slice(Uuid::new_v4().as_bytes());
    }
    let mut priv_bytes = [0u8; 32];
    priv_bytes[0..16].copy_from_slice(Uuid::new_v4().as_bytes());
    priv_bytes[16..32].copy_from_slice(Uuid::new_v4().as_bytes());

    let public_key = base64url_encode(&pub_bytes);
    let private_key = base64url_encode(&priv_bytes);
    let pub_json = serde_json::to_string(&public_key).map_err(err_str)?;
    let priv_json = serde_json::to_string(&private_key).map_err(err_str)?;
    let now = now_ms();

    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into remote_config (key, value, updated_at)
                 values ('vapidPublicKey', ?, ?), ('vapidPrivateKey', ?, ?)
                 on conflict(key) do update set value = excluded.value, updated_at = excluded.updated_at",
                (&pub_json, now, &priv_json, now),
            )?;
            Ok(())
        })
        .map_err(err_str)?;

    Ok(json!({ "publicKey": public_key }))
}

fn validate_push_endpoint(raw: &str) -> Result<String, String> {
    let endpoint = raw.trim();
    if endpoint.is_empty() {
        return Err("missing push subscription endpoint".to_string());
    }
    if endpoint.len() > MAX_PUSH_ENDPOINT_CHARS {
        return Err("push subscription endpoint is too long".to_string());
    }
    if !(endpoint.starts_with("https://") || endpoint.starts_with("http://")) {
        return Err("push subscription endpoint must use http:// or https://".to_string());
    }
    if endpoint
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("push subscription endpoint contains invalid characters".to_string());
    }
    Ok(endpoint.to_string())
}

fn rpc_remote_subscribe(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let endpoint = validate_push_endpoint(req_str(params, "endpoint")?)?;
    let p256dh = req_str(params, "p256dh")?.trim();
    if p256dh.is_empty() || p256dh.len() > MAX_PUSH_P256DH_CHARS {
        return Err("invalid push subscription 'p256dh' key".to_string());
    }
    let auth = req_str(params, "auth")?.trim();
    if auth.is_empty() || auth.len() > MAX_PUSH_AUTH_CHARS {
        return Err("invalid push subscription 'auth' secret".to_string());
    }
    let device_id = match params.and_then(|p| p.get("deviceId")) {
        None | Some(Value::Null) => "local",
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err("push subscription 'deviceId' cannot be empty".to_string());
            }
            trimmed
        }
        Some(_) => return Err("push subscription 'deviceId' must be a string".to_string()),
    };
    let now = now_ms();

    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into remote_push_subscriptions (endpoint, device_id, p256dh, auth, created_at)
                 values (?, ?, ?, ?, ?)
                 on conflict(endpoint) do update set
                   device_id = excluded.device_id,
                   p256dh = excluded.p256dh,
                   auth = excluded.auth",
                (&endpoint, device_id, p256dh, auth, now),
            )?;
            Ok(())
        })
        .map_err(err_str)?;

    Ok(json!({ "ok": true }))
}

fn rpc_remote_unsubscribe(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let endpoint = req_str(params, "endpoint")?.trim();
    if endpoint.is_empty() {
        return Err("missing push subscription endpoint".to_string());
    }
    state
        .db
        .write(|tx| {
            tx.execute(
                "delete from remote_push_subscriptions where endpoint = ?",
                (endpoint,),
            )?;
            Ok(())
        })
        .map_err(err_str)?;
    Ok(json!({ "ok": true }))
}

// =========================================================================== statistics.report

const LEGACY_EFFORT_SUFFIXES: [&str; 8] = [
    "xhigh", "high", "medium", "med", "low", "minimal", "min", "max",
];

fn legacy_effort_suffix(model: &str) -> Option<(&str, &str)> {
    for suffix in LEGACY_EFFORT_SUFFIXES {
        if let Some(base) = model.strip_suffix(&format!("-{suffix}")) {
            if !base.is_empty() {
                return Some((base, suffix));
            }
        }
    }
    None
}

fn strip_trailing_date(s: &str) -> &str {
    if s.len() > 9 {
        let bytes = s.as_bytes();
        let dash = bytes.len() - 9;
        if bytes[dash] == b'-' && bytes[dash + 1..].iter().all(|b| b.is_ascii_digit()) {
            return &s[..dash];
        }
    }
    s
}

fn statistics_model_id(model: Option<&str>) -> Option<String> {
    let raw = model?.trim();
    if raw.is_empty() || raw == "?" || raw == "<synthetic>" {
        return None;
    }
    let tail = raw.rsplit('/').next().unwrap_or(raw);
    let undated = strip_trailing_date(tail);
    let base = legacy_effort_suffix(undated)
        .map(|(b, _)| b)
        .unwrap_or(undated);
    if base.is_empty() {
        None
    } else {
        Some(base.to_string())
    }
}

fn effort_power_score(effort: &str) -> i32 {
    match effort.trim().to_ascii_lowercase().as_str() {
        "max" => 60,
        "xhigh" => 50,
        "high" => 40,
        "medium" | "med" => 30,
        "low" => 20,
        "minimal" | "min" => 10,
        _ => 0,
    }
}

fn model_power_score(model_id: &str) -> i32 {
    if model_id.is_empty() || model_id == "?" {
        return -1;
    }
    let lower = model_id.to_ascii_lowercase();
    let mut effort_score = 0i32;
    let mut base = lower.as_str();
    for (suffix, val) in [
        ("max", 60),
        ("xhigh", 50),
        ("high", 40),
        ("medium", 30),
        ("med", 30),
        ("low", 20),
        ("minimal", 10),
        ("min", 10),
    ] {
        if let Some(b) = lower
            .strip_suffix(&format!("-{suffix}"))
            .or_else(|| lower.strip_suffix(&format!("_{suffix}")))
        {
            effort_score = val;
            base = b;
            break;
        }
    }
    let mut score = effort_score;

    // Extract first major[.minor] version number.
    let bytes = base.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let major = base[i..j].parse::<i32>().unwrap_or(0);
            let mut minor = 0i32;
            if j + 1 < bytes.len()
                && matches!(bytes[j], b'.' | b'_' | b'-')
                && bytes[j + 1].is_ascii_digit()
            {
                let mstart = j + 1;
                let mut mend = mstart;
                while mend < bytes.len() && bytes[mend].is_ascii_digit() {
                    mend += 1;
                }
                minor = base[mstart..mend].parse::<i32>().unwrap_or(0);
            }
            score += major * 10_000 + minor * 1_000;
            break;
        }
        i += 1;
    }

    if base.contains("opus") {
        score += 900;
    } else if base.contains("pro")
        || base.contains("ultra")
        || base.contains("sol")
        || base.contains("astra")
    {
        score += 800;
    } else if base.contains("plus") || base.contains("terra") {
        score += 700;
    } else if base.contains("sonnet") {
        score += 600;
    } else if base.contains("flash") {
        score += 500;
    } else if base.contains("medium") {
        score += 350;
    } else if base.contains("haiku") {
        score += 200;
    } else if base.contains("mini") {
        score += 150;
    } else if base.contains("lite") || base.contains("nano") {
        score += 100;
    }

    if base.contains("thinking")
        || base.contains("reasoning")
        || base.starts_with("o1")
        || base.starts_with("o3")
    {
        score += 500;
    }
    score
}

fn basis_of_layers(layers: &[(Option<f64>, Option<f64>)]) -> &'static str {
    let mut any_sub = false;
    let mut any_over = false;
    let mut priced = 0usize;
    for &(sub, over) in layers {
        if sub.is_none() && over.is_none() {
            continue;
        }
        priced += 1;
        if sub.unwrap_or(0.0) > 0.0 {
            any_sub = true;
        }
        if over.unwrap_or(0.0) > 0.0 {
            any_over = true;
        }
    }
    if priced == 0 {
        "unknown"
    } else if any_sub && any_over {
        "mixed"
    } else if any_over {
        "api"
    } else {
        "subscription"
    }
}

struct StatSample {
    task_id: String,
    adapter_id: String,
    model: Option<String>,
    effort: Option<String>,
    usd: Option<f64>,
    subscription_usd: Option<f64>,
    overage_usd: Option<f64>,
    price_estimated: bool,
    active_ms: i64,
}

struct TaskPriceRunRow {
    adapter_id: Option<String>,
    cost_model_id: Option<String>,
    list_usd: Option<f64>,
    on_overage: Option<i64>,
    q_before_raw: Option<String>,
    q_after_raw: Option<String>,
    model: Option<String>,
    in_tok: i64,
    out_tok: i64,
    cr_tok: i64,
    cw_tok: i64,
}

fn task_price_for_stats(
    state: &RpcState,
    task_id: &str,
) -> (Option<f64>, Option<f64>, Option<f64>, bool) {
    let runs: Vec<TaskPriceRunRow> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select adapter_id, cost_model_id, list_usd, on_overage,
                        quota_before_json, quota_after_json, model,
                        input_tokens, output_tokens, cache_read_tokens, cache_write_tokens
                   from runs
                  where task_id = ? and kind = 'work'",
            )?;
            let mut list = stmt.query((task_id,))?;
            let mut out = Vec::new();
            while let Some(r) = list.next()? {
                out.push(TaskPriceRunRow {
                    adapter_id: r.get(0)?,
                    cost_model_id: r.get(1)?,
                    list_usd: r.get(2)?,
                    on_overage: r.get(3)?,
                    q_before_raw: r.get(4)?,
                    q_after_raw: r.get(5)?,
                    model: r.get(6)?,
                    in_tok: r.get(7)?,
                    out_tok: r.get(8)?,
                    cr_tok: r.get(9)?,
                    cw_tok: r.get(10)?,
                });
            }
            Ok(out)
        })
        .unwrap_or_default();

    let mut total_sub = 0.0f64;
    let mut total_over = 0.0f64;
    let mut priced_any = false;
    let mut estimated = false;

    for TaskPriceRunRow {
        adapter_id,
        cost_model_id,
        list_usd,
        on_overage,
        q_before_raw,
        q_after_raw,
        model,
        in_tok,
        out_tok,
        cr_tok,
        cw_tok,
    } in runs
    {
        if on_overage == Some(1) {
            if let Some(usd) = list_usd {
                total_over += usd.max(0.0);
                priced_any = true;
                continue;
            }
        }
        if let (Some(qb_s), Some(qa_s), Some(cm_id)) = (q_before_raw, q_after_raw, cost_model_id) {
            if let (Ok(qb), Ok(qa), Some(cm)) = (
                serde_json::from_str::<Value>(&qb_s),
                serde_json::from_str::<Value>(&qa_s),
                state.cost_models.get(&cm_id),
            ) {
                let before_pct = qb
                    .get("windows")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.iter().find_map(|w| w.get("percent").and_then(Value::as_f64)));
                let after_pct = qa
                    .get("windows")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.iter().find_map(|w| w.get("percent").and_then(Value::as_f64)));
                if let (Some(b), Some(a)) = (before_pct, after_pct) {
                    let delta = (a - b).max(0.0);
                    let plan_id = cm.resolve_plan(None, &[]).map(|p| p.id);
                    if let Some(pid) = plan_id {
                        if let PriceVerdict::Priced { value, .. } =
                            cm.price_of_window_percent(&pid, delta, None)
                        {
                            total_sub += value;
                            priced_any = true;
                            estimated = true;
                            continue;
                        }
                    }
                }
            }
        }
        if let Some(usd) = list_usd {
            total_sub += usd.max(0.0);
            priced_any = true;
            estimated = true;
            continue;
        }
        if let (Some(aid), Some(mid)) = (adapter_id, model) {
            if let Ok(ad) = state.adapters.get(&aid) {
                if let Some(cm) = state.cost_models.get(&ad.info().policy.cost_model_id) {
                    let usage = RunUsage {
                        input_tokens: in_tok.max(0) as u64,
                        output_tokens: out_tok.max(0) as u64,
                        cache_read_tokens: cr_tok.max(0) as u64,
                        cache_write_tokens: cw_tok.max(0) as u64,
                    };
                    if usage.input_tokens > 0 || usage.output_tokens > 0 {
                        if let PriceVerdict::Priced { value, .. } = cm.list_price_usd(&mid, usage) {
                            total_sub += value;
                            priced_any = true;
                            estimated = true;
                        }
                    }
                }
            }
        }
    }

    if !priced_any {
        return (None, None, None, false);
    }
    let total = total_sub + total_over;
    (Some(total), Some(total_sub), Some(total_over), estimated)
}

fn build_stat_tree<F>(
    state: &RpcState,
    all: &[StatSample],
    split_model_by_basis: bool,
    mut fold: F,
) -> Vec<Value>
where
    F: FnMut(&str, &str, &str, &[&StatSample], bool) -> Option<Value>,
{
    let mut by_agent: HashMap<String, Vec<&StatSample>> = HashMap::new();
    for s in all {
        by_agent.entry(s.adapter_id.clone()).or_default().push(s);
    }
    let mut agents: Vec<(String, Vec<&StatSample>)> = by_agent.into_iter().collect();
    agents.sort_by_cached_key(|a| adapter_label(state, &a.0));

    let mut out = Vec::new();
    for (aid, agent_group) in agents {
        let a_label = adapter_label(state, &aid);
        if let Some(row) = fold("agent", &a_label, &aid, &agent_group, false) {
            out.push(row);
        }

        let mut by_model: HashMap<String, Vec<&StatSample>> = HashMap::new();
        for s in &agent_group {
            if let Some(ref m) = s.model {
                by_model.entry(m.clone()).or_default().push(*s);
            }
        }
        let mut models: Vec<(String, Vec<&StatSample>)> = by_model.into_iter().collect();
        models.sort_by(|a, b| {
            model_power_score(&b.0)
                .cmp(&model_power_score(&a.0))
                .then_with(|| a.0.cmp(&b.0))
        });

        for (model, model_group) in models {
            let mut splits: BTreeMap<String, Vec<&StatSample>> = BTreeMap::new();
            if split_model_by_basis {
                for s in &model_group {
                    let k = if s.usd.is_none() {
                        "unknown".to_string()
                    } else {
                        basis_of_layers(&[(s.subscription_usd, s.overage_usd)]).to_string()
                    };
                    splits.entry(k).or_default().push(*s);
                }
            } else {
                splits.insert(String::new(), model_group);
            }

            for (split, split_group) in splits {
                let model_key = if split.is_empty() {
                    format!("{aid}/{model}")
                } else {
                    format!("{aid}/{model}/{split}")
                };
                if let Some(row) = fold("model", &model, &model_key, &split_group, false) {
                    out.push(row);
                }

                let mut by_effort: HashMap<String, Vec<&StatSample>> = HashMap::new();
                let mut effort_covered = 0usize;
                for s in &split_group {
                    if let Some(ref e) = s.effort {
                        effort_covered += 1;
                        by_effort.entry(e.clone()).or_default().push(*s);
                    }
                }
                let sole_flag = by_effort.len() == 1 && effort_covered == split_group.len();
                let mut efforts: Vec<(String, Vec<&StatSample>)> = by_effort.into_iter().collect();
                efforts.sort_by(|a, b| {
                    effort_power_score(&b.0)
                        .cmp(&effort_power_score(&a.0))
                        .then_with(|| a.0.cmp(&b.0))
                });
                for (effort, effort_group) in efforts {
                    let e_key = format!("{model_key}/{effort}");
                    if let Some(row) = fold("effort", &effort, &e_key, &effort_group, sole_flag) {
                        out.push(row);
                    }
                }
            }
        }
    }
    out
}

fn rpc_statistics_report(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let now = now_ms();
    let window = match opt_str(params, "window") {
        Some("all") => "all",
        Some("p25") => "p25",
        Some("p50") => "p50",
        _ => "recent",
    };
    let include_conversations = opt_bool(params, "includeConversations") != Some(false);

    let where_clause = if include_conversations {
        "status = 'completed' and deleted_at is null and coalesce(stats_excluded, 0) = 0"
    } else {
        "status = 'completed' and deleted_at is null and coalesce(stats_excluded, 0) = 0 and kind != 'conversation'"
    };

    let sample_limit: Option<usize> = match window {
        "all" => None,
        "p25" | "p50" => {
            let total: i64 = state
                .db
                .read(|conn| {
                    let sql = format!("select count(*) from tasks where {where_clause}");
                    Ok(conn.query_row(&sql, [], |r| r.get::<_, i64>(0))?)
                })
                .map_err(err_str)?;
            let frac = if window == "p25" { 0.25 } else { 0.5 };
            Some((total as f64 * frac).ceil() as usize)
        }
        _ => Some(STATS_SAMPLE_LIMIT),
    };

    let sql_limit: i64 = sample_limit.map(|n| n as i64).unwrap_or(-1);
    let task_ids: Vec<String> = state
        .db
        .read(|conn| {
            let sql = format!(
                "select id from tasks where {where_clause} order by updated_at desc limit ?"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut list = stmt.query((sql_limit,))?;
            let mut out = Vec::new();
            while let Some(r) = list.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .map_err(err_str)?;

    let credits = credited_keys(state, &task_ids);
    let timings = timing_for_tasks(state, &task_ids, now);

    let session_ids: Vec<String> = credits
        .values()
        .filter_map(|c| c.session_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut efforts: HashMap<String, Option<String>> = HashMap::new();
    for chunk in session_ids.chunks(400) {
        let ids_json = serde_json::to_string(chunk).unwrap_or_else(|_| "[]".to_string());
        let _ = state.db.read(|conn| {
            let mut stmt = conn.prepare(
                "select id, effort from sessions where id in (select value from json_each(?1))",
            )?;
            let mut list = stmt.query((&ids_json,))?;
            while let Some(r) = list.next()? {
                efforts.insert(r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?);
            }
            Ok(())
        });
    }

    let mut samples = Vec::new();
    for id in &task_ids {
        let Some(credit) = credits.get(id) else {
            continue;
        };
        let (usd, sub, over, est) = task_price_for_stats(state, id);
        let session_effort = credit
            .session_id
            .as_deref()
            .and_then(|sid| efforts.get(sid).cloned().flatten());
        let recovered = credit
            .model
            .as_deref()
            .and_then(legacy_effort_suffix)
            .map(|(_, e)| e.to_string());
        samples.push(StatSample {
            task_id: id.clone(),
            adapter_id: credit.adapter_id.clone(),
            model: statistics_model_id(credit.model.as_deref()),
            effort: session_effort.or(recovered),
            usd,
            subscription_usd: sub,
            overage_usd: over,
            price_estimated: est,
            active_ms: timings.get(id).copied().unwrap_or(0),
        });
    }

    // Price stats
    let price_rows = build_stat_tree(state, &samples, true, |level, label, key, group, sole| {
        let priced: Vec<f64> = group.iter().filter_map(|s| s.usd).collect();
        if priced.is_empty() {
            return None;
        }
        let layers: Vec<(Option<f64>, Option<f64>)> = group
            .iter()
            .map(|s| (s.subscription_usd, s.overage_usd))
            .collect();
        let mut row = json!({
            "key": key,
            "level": level,
            "label": label,
            "adapterId": group[0].adapter_id,
            "model": if level == "agent" { None } else { group[0].model.clone() },
            "effort": if level == "effort" { group[0].effort.clone() } else { None },
            "distribution": distribution_json(&priced),
            "basis": basis_of_layers(&layers),
            "unpriced": group.len() - priced.len(),
        });
        if sole {
            row["sole"] = json!(true);
        }
        Some(row)
    });
    let price = json!({
        "rows": price_rows,
        "tasks": samples.len(),
        "unpriced": samples.iter().filter(|s| s.usd.is_none()).count(),
        "estimated": samples.iter().any(|s| s.price_estimated),
    });

    // Velocity stats
    let velocity_rows =
        build_stat_tree(state, &samples, false, |level, label, key, group, sole| {
            let timed: Vec<f64> = group
                .iter()
                .filter(|s| s.active_ms > 0)
                .map(|s| s.active_ms as f64)
                .collect();
            if timed.is_empty() {
                return None;
            }
            let mut row = json!({
                "key": key,
                "level": level,
                "label": label,
                "adapterId": group[0].adapter_id,
                "model": if level == "agent" { None } else { group[0].model.clone() },
                "effort": if level == "effort" { group[0].effort.clone() } else { None },
                "distribution": distribution_json(&timed),
            });
            if sole {
                row["sole"] = json!(true);
            }
            Some(row)
        });
    let velocity = json!({
        "rows": velocity_rows,
        "tasks": samples.len(),
        "untimed": samples.iter().filter(|s| s.active_ms <= 0).count(),
    });

    // Quality stats
    let all_reviews = load_review_agg_rows(state)?;
    let q_keys = compute_quality_keys(&all_reviews);
    let benchmarks = load_benchmarks(state);
    let task_reviews: Vec<(String, Option<f64>, bool)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select task_id, composite, mixed_authorship, blinding_leak, blinded
                   from quality_reviews
                  where status = 'complete'",
            )?;
            let mut list = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(r) = list.next()? {
                let clean = r.get::<_, i64>(2)? == 0
                    && r.get::<_, i64>(3)? == 0
                    && r.get::<_, i64>(4)? == 1;
                out.push((r.get::<_, String>(0)?, r.get::<_, Option<f64>>(1)?, clean));
            }
            Ok(out)
        })
        .unwrap_or_default();
    let ungraded_count: i64 = state
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select count(*) from tasks t
                  where t.status = 'completed' and t.deleted_at is null
                    and t.quality_review_count = 0
                    and coalesce(t.stats_excluded, 0) = 0
                    and exists (select 1 from runs r where r.task_id = t.id and r.kind = 'work')",
                [],
                |r| r.get::<_, i64>(0),
            )?)
        })
        .unwrap_or(0);

    let quality_rows =
        build_stat_tree(state, &samples, false, |level, label, key, group, sole| {
            let aid = &group[0].adapter_id;
            let model = if level == "agent" {
                None
            } else {
                group[0].model.as_deref()
            };
            let effort = if level == "effort" {
                group[0].effort.as_deref()
            } else {
                None
            };
            let ids: HashSet<&str> = group.iter().map(|s| s.task_id.as_str()).collect();
            let scored: Vec<(f64, bool)> = task_reviews
                .iter()
                .filter(|(tid, comp, _)| ids.contains(tid.as_str()) && comp.is_some())
                .map(|(_, comp, clean)| (comp.unwrap(), *clean))
                .collect();
            let clean_vals: Vec<f64> = scored
                .iter()
                .filter(|(_, clean)| *clean)
                .map(|(c, _)| *c)
                .collect();
            let dist = distribution_json(&clean_vals);
            let clean_composite = dist.get("average").and_then(Value::as_f64);

            let (prior, prior_basis, fitness, fitness_basis) = if level == "model" {
                let p = benchmark_prior(&benchmarks, model);
                let f = fitness_for(&benchmarks, &q_keys, aid, model);
                (p.agentic, Some(p.basis), f.value, Some(f.basis))
            } else {
                (None, None, None, None)
            };

            let mut row = json!({
                "key": key,
                "level": level,
                "label": label,
                "adapterId": aid,
                "model": model,
                "effort": effort,
                "prior": prior,
                "priorBasis": prior_basis,
                "cleanComposite": clean_composite,
                "clean": clean_vals.len(),
                "samples": scored.len(),
                "fitness": fitness,
                "fitnessBasis": fitness_basis,
                "tasks": group.len(),
                "distribution": dist,
            });
            if sole {
                row["sole"] = json!(true);
            }
            Some(row)
        });
    let quality = json!({
        "rows": quality_rows,
        "totalReviews": all_reviews.len(),
        "ungraded": ungraded_count,
        "rubricVersion": RUBRIC_VERSION,
    });

    Ok(json!({
        "generatedAt": now,
        "sampleLimit": sample_limit,
        "window": window,
        "includeConversations": include_conversations,
        "price": price,
        "velocity": velocity,
        "quality": quality,
    }))
}

// =========================================================================== diagnostics & chat

fn rpc_diagnostics_performance(state: &RpcState) -> Result<Value, String> {
    let mut snapshot = serde_json::to_value(state.timings.snapshot()).map_err(err_str)?;
    let open_runs = state.db.read(|conn| {
        let mut stmt =
            conn.prepare("select kind, count(*) as n from runs where ended_at is null group by kind")?;
        let mut list = stmt.query([])?;
        let mut work = 0i64;
        let mut reviews = 0i64;
        while let Some(r) = list.next()? {
            let kind: String = r.get(0)?;
            let n: i64 = r.get(1)?;
            if kind == "work" {
                work = n;
            } else if kind == "quality_review" {
                reviews = n;
            }
        }
        Ok(json!({ "work": work, "reviews": reviews }))
    });
    snapshot["openRuns"] = open_runs.unwrap_or(Value::Null);
    Ok(snapshot)
}

fn rpc_chat_clear(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let thread_id = opt_str(params, "threadId").unwrap_or(DEFAULT_CHAT_THREAD);
    state
        .db
        .write(|tx| {
            tx.execute(
                "delete from chat_messages where thread_id = ?",
                (thread_id,),
            )?;
            Ok(())
        })
        .map_err(err_str)?;
    Ok(json!({ "ok": true }))
}
