//! Session history derived from runs, for the shared fleet and project Conversations view.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::{json, Value};

use super::{err_str, opt_str, opt_u64, RpcState};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Conversation {
    session_id: String,
    conversation_id: String,
    adapter_id: String,
    worker_id: String,
    worker_label: String,
    project_id: Option<String>,
    project_name: Option<String>,
    cwd: String,
    state: String,
    current_branch: Option<String>,
    context_tokens: Option<i64>,
    started_at: i64,
    closed_at: Option<i64>,
    tasks: Vec<ConversationTask>,
    task_count: usize,
    run_count: usize,
    outcome: Option<String>,
    tokens: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConversationTask {
    task_id: String,
    seq: i64,
    title: String,
    runs: usize,
    first_at: i64,
    last_at: i64,
    started_warm: Option<bool>,
    tokens: i64,
    timeline: Vec<ConversationRun>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConversationRun {
    run_id: String,
    task_id: String,
    seq: i64,
    title: String,
    started_at: i64,
    ended_at: Option<i64>,
    outcome: Option<String>,
    started_warm: Option<bool>,
    tokens: i64,
    model: Option<String>,
    kind: String,
}

pub(super) fn list(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = opt_str(params, "projectId");
    let limit = opt_u64(params, "limit").unwrap_or(100).clamp(1, 500) as i64;
    let conversations = state
        .db
        .read(|conn| {
            // Limit the sessions before the join so even the last session gets its full timeline.
            // Scope both the session and its task titles when a project is requested.
            let mut stmt = conn.prepare(
                "with selected as (
                    select id, vendor_session_id, adapter_id, worker_id, project_id, cwd, state,
                           current_branch, context_tokens, started_at, closed_at
                      from sessions
                     where purpose = 'work' and (?1 is null or project_id = ?1)
                     order by started_at desc, id
                     limit ?2
                 )
                 select s.id as session_id, coalesce(s.vendor_session_id, s.id) as conversation_id,
                        s.adapter_id, s.worker_id, coalesce(w.label, substr(s.worker_id, 1, 8)) as worker_label,
                        s.project_id, p.name as project_name, s.cwd, s.state, s.current_branch,
                        s.context_tokens, s.started_at as session_started_at, s.closed_at,
                        r.id as run_id, t.id as task_id, t.seq, coalesce(t.title_summary, t.title) as title,
                        r.started_at as run_started_at, r.ended_at, r.outcome, r.started_warm,
                        r.input_tokens + r.output_tokens + r.cache_read_tokens + r.cache_write_tokens as tokens,
                        r.model, coalesce(r.kind, 'work') as kind
                   from selected s
                   left join workers w on w.id = s.worker_id
                   left join projects p on p.id = s.project_id
                   left join runs r on r.session_id = s.id
                   left join tasks t on t.id = r.task_id and (?1 is null or t.project_id = ?1)
                  order by s.started_at desc, s.id, r.started_at, r.rowid",
            )?;
            let mut rows = stmt.query((project_id, limit))?;
            let mut conversations: Vec<Conversation> = Vec::new();
            let mut task_indexes = HashMap::new();
            while let Some(row) = rows.next()? {
                let session_id: String = row.get("session_id")?;
                if conversations.last().is_none_or(|c| c.session_id != session_id) {
                    task_indexes.clear();
                    conversations.push(Conversation {
                        session_id,
                        conversation_id: row.get("conversation_id")?,
                        adapter_id: row.get("adapter_id")?,
                        worker_id: row.get("worker_id")?,
                        worker_label: row.get("worker_label")?,
                        project_id: row.get("project_id")?,
                        project_name: row.get("project_name")?,
                        cwd: row.get("cwd")?,
                        state: row.get("state")?,
                        current_branch: row.get("current_branch")?,
                        context_tokens: row.get("context_tokens")?,
                        started_at: row.get("session_started_at")?,
                        closed_at: row.get("closed_at")?,
                        tasks: Vec::new(),
                        task_count: 0,
                        run_count: 0,
                        outcome: None,
                        tokens: 0,
                    });
                }
                let Some(task_id) = row.get::<_, Option<String>>("task_id")? else {
                    continue;
                };
                let run = ConversationRun {
                    run_id: row.get("run_id")?,
                    task_id,
                    seq: row.get("seq")?,
                    title: row.get("title")?,
                    started_at: row.get("run_started_at")?,
                    ended_at: row.get("ended_at")?,
                    outcome: row.get("outcome")?,
                    started_warm: row.get("started_warm")?,
                    tokens: row.get("tokens")?,
                    model: row.get("model")?,
                    kind: row.get("kind")?,
                };
                let conversation = conversations.last_mut().expect("session for current row");
                let task_index = *task_indexes.entry(run.task_id.clone()).or_insert_with(|| {
                    let index = conversation.tasks.len();
                    conversation.tasks.push(ConversationTask {
                        task_id: run.task_id.clone(),
                        seq: run.seq,
                        title: run.title.clone(),
                        runs: 0,
                        first_at: run.started_at,
                        last_at: run.started_at,
                        started_warm: None,
                        tokens: 0,
                        timeline: Vec::new(),
                    });
                    conversation.task_count += 1;
                    index
                });
                let task = &mut conversation.tasks[task_index];
                task.runs += 1;
                task.last_at = run.started_at;
                task.started_warm = task.started_warm.max(run.started_warm);
                task.tokens += run.tokens;
                conversation.run_count += 1;
                conversation.tokens += run.tokens;
                match (conversation.outcome.as_deref(), run.outcome.as_deref()) {
                    (_, None) | (Some("failed"), _) => {}
                    (None, Some(outcome)) | (_, Some(outcome @ "failed")) => {
                        conversation.outcome = Some(outcome.to_owned());
                    }
                    (Some(previous), Some(outcome)) if previous != outcome => {
                        conversation.outcome = Some("mixed".to_owned());
                    }
                    _ => {}
                }
                task.timeline.push(run);
            }
            Ok(conversations)
        })
        .map_err(err_str)?;
    Ok(json!(conversations))
}
