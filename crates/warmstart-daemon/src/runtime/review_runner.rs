//! Background execution runner for pending peer `quality_reviews` and `GradeBatch` entries.
//!
//! Spawns a tool-less, read-only review invocation on the designated non-author reviewer worker,
//! validates the returned JSON against the closed 7-dimension rubric (`warmstart_workflow::review`),
//! persists the score via `complete_review` (which re-verifies the cross-adapter invariant), and
//! advances any active `GradeBatch`.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{json, Value};
use warmstart_workflow::review::{
    complete_review, refuse_review, DimensionScore, ReviewScores, RUBRIC_DIMENSIONS,
};

use crate::rpc::RpcState;

/// Extract JSON object text from a raw reviewer reply (handles ```json fences or raw JSON).
fn extract_json_object(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if v.is_object() {
            return Some(v);
        }
    }
    // Check NDJSON lines (stream-json / JSONL adapters emit result/assistant_text lines).
    let mut candidate_text = String::new();
    for line in trimmed.lines() {
        let l = line.trim();
        if let Ok(obj) = serde_json::from_str::<Value>(l) {
            if let Some(t) = obj
                .get("result")
                .and_then(Value::as_str)
                .or_else(|| obj.get("text").and_then(Value::as_str))
            {
                candidate_text = t.to_string();
            } else if obj.get("scores").is_some() {
                return Some(obj);
            }
        }
    }
    let haystack = if candidate_text.is_empty() {
        trimmed
    } else {
        candidate_text.as_str()
    };
    if let Ok(v) = serde_json::from_str::<Value>(haystack.trim()) {
        if v.is_object() {
            return Some(v);
        }
    }
    if let (Some(start), Some(end)) = (haystack.find('{'), haystack.rfind('}')) {
        if end > start {
            if let Ok(v) = serde_json::from_str::<Value>(&haystack[start..=end]) {
                if v.is_object() {
                    return Some(v);
                }
            }
        }
    }
    None
}

/// Validate a reviewer's JSON reply against the closed 7-dimension rubric v1.0 schema.
pub fn parse_review_reply(raw: &str) -> Result<(ReviewScores, String, Vec<String>), String> {
    let parsed = extract_json_object(raw)
        .ok_or_else(|| "reviewer reply did not contain a valid JSON object".to_string())?;
    let scores_obj = parsed
        .get("scores")
        .and_then(Value::as_object)
        .ok_or_else(|| "reviewer JSON missing 'scores' object".to_string())?;

    let mut scores: ReviewScores = ReviewScores::new();
    for dim in RUBRIC_DIMENSIONS {
        let key = dim.as_str();
        let entry = match scores_obj.get(key) {
            Some(Value::Object(map)) => {
                let s = match map.get("score") {
                    Some(Value::Number(n)) => {
                        let f = n.as_f64().ok_or_else(|| format!("invalid score for {key}"))?;
                        if !f.is_finite() || !(0.0..=10.0).contains(&f) {
                            return Err(format!("score for {key} out of range 0..=10: {f}"));
                        }
                        Some(f)
                    }
                    Some(Value::Null) | None => None,
                    Some(_) => return Err(format!("score for {key} must be a number or null")),
                };
                let rationale = map
                    .get("rationale")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                DimensionScore {
                    score: s,
                    rationale,
                }
            }
            Some(Value::Number(n)) => {
                let f = n.as_f64().ok_or_else(|| format!("invalid score for {key}"))?;
                if !f.is_finite() || !(0.0..=10.0).contains(&f) {
                    return Err(format!("score for {key} out of range 0..=10: {f}"));
                }
                DimensionScore {
                    score: Some(f),
                    rationale: String::new(),
                }
            }
            Some(Value::Null) | None => DimensionScore {
                score: None,
                rationale: String::new(),
            },
            Some(_) => return Err(format!("invalid entry for dimension {key}")),
        };
        scores.insert(dim, entry);
    }

    if scores.values().all(|v| v.score.is_none()) {
        return Err("reviewer JSON scored zero dimensions".to_string());
    }

    let summary = parsed
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let notable: Vec<String> = parsed
        .get("notable")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    Ok((scores, summary, notable))
}

fn build_review_prompt(task_title: &str, diff_text: &str) -> String {
    let dims = RUBRIC_DIMENSIONS
        .iter()
        .map(|d| d.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let clipped = if diff_text.len() > 64_000 {
        let mut end = 64_000;
        while end > 0 && !diff_text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}\n\n[diff truncated]", &diff_text[..end])
    } else {
        diff_text.to_string()
    };
    format!(
        "You are grading a completed coding task blindly against rubric v1.0. \
         You have no tools. Respond with JSON only: \
         {{\"scores\":{{<dim>:{{\"score\":0-10|null,\"rationale\":\"...\"}}}},\"summary\":\"...\",\"notable\":[]}} \
         for dimensions: {dims}.\n\nTask: {task_title}\n\nDiff:\n{clipped}\n"
    )
}

fn run_reviewer_cli(
    binary: &PathBuf,
    prompt: &str,
    cwd: Option<&PathBuf>,
) -> Result<String, String> {
    let mut cmd = if cfg!(windows)
        && binary
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
    {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let mut c = Command::new("cmd.exe");
            c.raw_arg(format!("/d /s /c \"\"{}\"\"", binary.display()));
            c
        }
        #[cfg(not(windows))]
        {
            Command::new(binary)
        }
    } else {
        Command::new(binary)
    };
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("WARMSTART_REVIEW_MODE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Scrub Claude/Anthropic env prefixes just like normal spawns.
    for (k, _) in std::env::vars() {
        let upper = k.to_ascii_uppercase();
        if upper.starts_with("CLAUDE") || upper.starts_with("ANTHROPIC_") {
            cmd.env_remove(&k);
        }
    }
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn reviewer CLI {}: {e}", binary.display()))?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        let _ = stdin.write_all(prompt.as_bytes());
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("reviewer CLI failed waiting for output: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "reviewer CLI exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn load_review_diff(project_root: Option<&str>, base_sha: Option<&str>, head_sha: Option<&str>) -> String {
    let (Some(root), Some(base), Some(head)) = (project_root, base_sha, head_sha) else {
        return String::new();
    };
    warmstart_vcs::git(std::path::Path::new(root), &["diff", &format!("{base}..{head}")])
        .ok()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

/// Process pending `quality_reviews` whose reviewer worker is enabled and runnable.
///
/// Uses `state.dispatch_override.binary_override` when set (deterministic mock-CLI tests);
/// otherwise skips silently unless the reviewer's adapter binary is installed on this host.
struct PendingReviewRow {
    review_id: String,
    task_id: String,
    run_id: String,
    worker_id: String,
    adapter_id: String,
    base_sha: Option<String>,
    head_sha: Option<String>,
}

/// Returns the number of reviews completed or refused during this pass.
pub fn drain_pending_reviews_once(state: &RpcState, now: i64) -> usize {
    let override_bin = state
        .dispatch_override
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .and_then(|o| o.binary_override);

    let pending: Vec<PendingReviewRow> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, task_id, run_id, reviewer_worker_id, reviewer_adapter, base_sha, head_sha
                   from quality_reviews
                  where status = 'pending'
                  order by created_at asc
                  limit 8",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(PendingReviewRow {
                    review_id: r.get(0)?,
                    task_id: r.get(1)?,
                    run_id: r.get(2)?,
                    worker_id: r.get(3)?,
                    adapter_id: r.get(4)?,
                    base_sha: r.get(5)?,
                    head_sha: r.get(6)?,
                });
            }
            Ok(out)
        })
        .unwrap_or_default();

    let mut processed = 0usize;
    for PendingReviewRow {
        review_id,
        task_id,
        run_id,
        worker_id,
        adapter_id,
        base_sha,
        head_sha,
    } in pending
    {
        let Some(worker) = state.db.get_worker(&worker_id).ok().flatten() else {
            continue;
        };
        if !worker.enabled || worker.retired_at.is_some() {
            continue;
        }
        let binary = match &override_bin {
            Some(bin) if bin.is_file() => bin.clone(),
            _ => match state
                .adapters
                .get(&adapter_id)
                .ok()
                .and_then(|a| warmstart_os::which(&a.info().command))
            {
                Some(found) => found,
                None => continue,
            },
        };
        // Only run background reviews when a real override or installed binary is available.
        let Some(task) = state.db.get_task(&task_id).ok().flatten() else {
            continue;
        };
        let project_root = task
            .project_id
            .as_deref()
            .and_then(|pid| state.db.get_project(pid).ok().flatten())
            .map(|p| p.root);
        let diff_text = load_review_diff(
            project_root.as_deref(),
            base_sha.as_deref(),
            head_sha.as_deref(),
        );
        let prompt = build_review_prompt(&task.title, &diff_text);
        let cwd = project_root.as_ref().map(PathBuf::from);

        match run_reviewer_cli(&binary, &prompt, cwd.as_ref())
            .and_then(|out| parse_review_reply(&out))
        {
            Ok((scores, summary, notable)) => {
                if let Ok(rec) = complete_review(
                    &state.db,
                    &review_id,
                    &scores,
                    &summary,
                    &notable,
                    false,
                    now,
                ) {
                    let _ = state.db.write(|tx| {
                        tx.execute(
                            "update runs set ended_at = coalesce(ended_at, ?), outcome = 'completed', note = ?
                              where id = ?",
                            (now, "quality review completed", &run_id),
                        )?;
                        Ok(())
                    });
                    crate::rpc::analytics_ext::record_batch_review_result(
                        state,
                        &task_id,
                        rec.composite,
                        Some(&worker.label),
                        rec.reviewer_model.as_deref(),
                        None,
                        now,
                    );
                    if let Ok(Some(fresh)) = state.db.get_task(&task_id) {
                        let task_json = crate::rpc::tasks::task_to_json(state, &fresh);
                        state.broadcast(&json!({ "type": "task.changed", "task": task_json }));
                    }
                    processed += 1;
                }
            }
            Err(reason) => {
                let _ = refuse_review(&state.db, &review_id, &reason, now);
                let _ = state.db.write(|tx| {
                    tx.execute(
                        "update runs set ended_at = coalesce(ended_at, ?), outcome = 'failed', note = ?
                          where id = ?",
                        (now, &reason, &run_id),
                    )?;
                    Ok(())
                });
                crate::rpc::analytics_ext::record_batch_review_result(
                    state,
                    &task_id,
                    None,
                    Some(&worker.label),
                    None,
                    Some(&reason),
                    now,
                );
                if let Ok(Some(fresh)) = state.db.get_task(&task_id) {
                    let task_json = crate::rpc::tasks::task_to_json(state, &fresh);
                    state.broadcast(&json!({ "type": "task.changed", "task": task_json }));
                }
                processed += 1;
            }
        }
    }
    processed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_review_reply_accepts_closed_rubric_and_rejects_empty() {
        let ok_raw = r#"```json
{"scores":{"requirement_fidelity":{"score":9,"rationale":"matches ask"},"correctness":{"score":8,"rationale":"clean"},"tests":{"score":7,"rationale":"good"},"codebase_fit":{"score":9,"rationale":"fits"},"scope_discipline":{"score":9,"rationale":"minimal"},"maintainability":{"score":8,"rationale":"clear"},"self_sufficiency":{"score":8,"rationale":"complete"}},"summary":"Solid change.","notable":["adds test"]}
```"#;
        let (scores, summary, notable) = parse_review_reply(ok_raw).expect("valid review");
        assert_eq!(summary, "Solid change.");
        assert_eq!(notable, vec!["adds test".to_string()]);
        assert_eq!(
            scores
                .get(&warmstart_workflow::review::ReviewDimension::Correctness)
                .and_then(|d| d.score),
            Some(8.0)
        );
        assert!(parse_review_reply("no json here").is_err());
        assert!(parse_review_reply(r#"{"scores":{}}"#).is_err());
        assert!(parse_review_reply(r#"{"scores":{"correctness":{"score":12}}}"#).is_err());
    }
}
