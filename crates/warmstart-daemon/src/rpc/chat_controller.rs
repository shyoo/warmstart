//! Chat thread and zero-token controller RPC handlers (`chat.*`, `controller.*`).
//!
//! Every controller eligibility check flows through `warmstart_scheduler::eligibility::check_eligibility`
//! for `EligibilityPurpose::Judgment`.

use serde_json::{json, Value};
use warmstart_scheduler::eligibility::{check_eligibility, EligibilityPurpose};

use super::{err_str, opt_i64, opt_str, req_str, RpcState};
use crate::performance::now_ms;
use crate::scheduler_loop::build_dispatch_eligibility;

const HOURLY_CAP: i64 = 20;
const HOUR_MS: i64 = 60 * 60 * 1000;

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        "chat.history" => rpc_chat_history(state, params),
        "chat.send" => rpc_chat_send(state, params),
        "controller.report" => rpc_controller_report(state, params),
        "controller.drain" => rpc_controller_drain(state),
        other => Err(format!("unknown chat/controller method '{other}'")),
    }
}

fn can_judge(role: &str) -> bool {
    role == "controller" || role == "both"
}

fn evaluate_controllers(state: &RpcState) -> Result<(Vec<Value>, bool, String), String> {
    let ids: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from workers where retired_at is null order by sort_order asc, created_at asc",
            )?;
            let mut rows = Vec::new();
            let mut iter = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for item in &mut iter {
                rows.push(item?);
            }
            Ok(rows)
        })
        .map_err(err_str)?;

    let mut controllers = Vec::with_capacity(ids.len());
    let mut any_available = false;
    let mut reasons = Vec::new();

    for id in ids {
        let Some(w) = state.db.get_worker(&id).map_err(err_str)? else {
            continue;
        };
        if !can_judge(&w.role) {
            continue;
        }
        let account = build_dispatch_eligibility(&w, &state.adapters);
        let refusal = check_eligibility(&account, EligibilityPurpose::Judgment);
        let available = refusal.is_none();
        if available {
            any_available = true;
        }
        let reason = match refusal {
            Some(r) if !r.why.trim().is_empty() => r.why,
            Some(_) => format!("{} unavailable for judgment", w.label),
            None => "ready".to_string(),
        };
        if !available && !reason.is_empty() {
            reasons.push(reason.clone());
        }
        controllers.push(json!({
            "id": w.id,
            "workerId": w.id,
            "label": w.label,
            "role": w.role,
            "available": available,
            "reason": reason,
        }));
    }

    let summary = if reasons.is_empty() {
        "no controller designated".to_string()
    } else {
        reasons.join("; ")
    };
    Ok((controllers, any_available, summary))
}

fn pending_consult_count(state: &RpcState) -> i64 {
    state
        .db
        .read(|conn| {
            let count: i64 = conn.query_row(
                "select count(*) from consults where status = 'pending'",
                [],
                |r| r.get(0),
            )?;
            Ok(count)
        })
        .unwrap_or(0)
}

fn rpc_chat_history(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let thread_id = opt_str(params, "threadId").unwrap_or("default");
    let rows = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, thread_id, role, text, session_id, ts
                   from chat_messages
                  where thread_id = ?
                  order by ts asc, id asc",
            )?;
            let mut list = stmt.query((thread_id,))?;
            let mut out = Vec::new();
            while let Some(r) = list.next()? {
                out.push(json!({
                    "id": r.get::<_, i64>(0)?,
                    "threadId": r.get::<_, String>(1)?,
                    "role": r.get::<_, String>(2)?,
                    "text": r.get::<_, String>(3)?,
                    "sessionId": r.get::<_, Option<String>>(4)?,
                    "ts": r.get::<_, i64>(5)?,
                }));
            }
            Ok(out)
        })
        .map_err(err_str)?;
    Ok(Value::Array(rows))
}

fn rpc_chat_send(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let text = req_str(params, "text")?.trim();
    if text.is_empty() {
        return Err("chat text cannot be empty".to_string());
    }
    let thread_id = opt_str(params, "threadId").unwrap_or("default");
    let now = now_ms();

    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into chat_messages (thread_id, role, text, ts) values (?, 'human', ?, ?)",
                (thread_id, text, now),
            )?;
            Ok(())
        })
        .map_err(err_str)?;

    let (_controllers, any_available, summary) = evaluate_controllers(state)?;
    if !any_available {
        let reason = format!("no controller available: {summary}");
        state
            .db
            .write(|tx| {
                tx.execute(
                    "insert into chat_messages (thread_id, role, text, ts) values (?, 'system', ?, ?)",
                    (thread_id, &reason, now),
                )?;
                Ok(())
            })
            .map_err(err_str)?;
        state.broadcast(&json!({
            "type": "chat.message",
            "threadId": thread_id,
            "role": "system",
            "text": reason,
        }));
        return Ok(json!({
            "ok": false,
            "threadId": thread_id,
            "reason": reason,
        }));
    }

    Ok(json!({
        "ok": true,
        "threadId": thread_id,
        "queued": true,
    }))
}

fn rpc_controller_report(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let limit = opt_i64(params, "limit").unwrap_or(40).clamp(0, 500);
    let offset = opt_i64(params, "offset").unwrap_or(0).max(0);
    let now = now_ms();
    let since = now - HOUR_MS;

    let (controllers, _any_available, _summary) = evaluate_controllers(state)?;
    let pending = pending_consult_count(state);

    let (total, used_this_hour, recent) = state
        .db
        .read(|conn| {
            let total: i64 =
                conn.query_row("select count(*) from consults", [], |r| r.get(0))?;
            let used_this_hour: i64 = conn.query_row(
                "select count(*) from consults where started_at is not null and started_at >= ?",
                (since,),
                |r| r.get(0),
            )?;
            let mut stmt = conn.prepare(
                "select c.id, c.kind, c.subject_id, t.seq, coalesce(t.title_summary, t.title),
                        c.status, c.question, c.detail, c.worker_id, w.label, c.session_id,
                        c.answer_json, c.outcome, c.fallback_reason, c.created_at, c.started_at, c.ended_at,
                        coalesce((
                            select sum(tr.input_tokens + tr.output_tokens + tr.cache_read_tokens +
                                       tr.cache_write_1h_tokens + tr.cache_write_5m_tokens)
                              from turns tr
                             where tr.session_id = c.session_id
                        ), 0) as spent_tokens
                   from consults c
              left join tasks t on t.id = c.subject_id
              left join workers w on w.id = c.worker_id
                  order by c.created_at desc
                  limit ? offset ?",
            )?;
            let mut rows = stmt.query((limit, offset))?;
            let mut recent = Vec::new();
            while let Some(r) = rows.next()? {
                let answer_json: Option<String> = r.get(11)?;
                let answer = answer_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .unwrap_or(Value::Null);
                let session_id: Option<String> = r.get(10)?;
                let spent_tokens: i64 = if session_id.is_some() { r.get(17)? } else { 0 };
                recent.push(json!({
                    "id": r.get::<_, String>(0)?,
                    "kind": r.get::<_, String>(1)?,
                    "subjectId": r.get::<_, Option<String>>(2)?,
                    "subjectSeq": r.get::<_, Option<i64>>(3)?,
                    "subjectTitle": r.get::<_, Option<String>>(4)?,
                    "status": r.get::<_, String>(5)?,
                    "question": r.get::<_, String>(6)?,
                    "detail": r.get::<_, Option<String>>(7)?,
                    "workerId": r.get::<_, Option<String>>(8)?,
                    "workerLabel": r.get::<_, Option<String>>(9)?,
                    "sessionId": session_id,
                    "answer": answer,
                    "outcome": r.get::<_, Option<String>>(12)?,
                    "fallbackReason": r.get::<_, Option<String>>(13)?,
                    "spentTokens": spent_tokens,
                    "createdAt": r.get::<_, i64>(14)?,
                    "startedAt": r.get::<_, Option<i64>>(15)?,
                    "endedAt": r.get::<_, Option<i64>>(16)?,
                }));
            }
            Ok((total, used_this_hour, recent))
        })
        .map_err(err_str)?;

    let spent_tokens: i64 = recent
        .iter()
        .filter_map(|c| c.get("spentTokens").and_then(Value::as_i64))
        .sum();
    let fallbacks = recent
        .iter()
        .filter(|c| c.get("status").and_then(Value::as_str) == Some("fallback"))
        .count();

    Ok(json!({
        "generatedAt": now,
        "controllers": controllers,
        "pending": pending,
        "usedThisHour": used_this_hour,
        "hourlyCap": HOURLY_CAP,
        "recent": recent,
        "total": total,
        "spentTokens": spent_tokens,
        "fallbacks": fallbacks,
    }))
}

fn drop_overtaken_consults(state: &RpcState, now: i64) {
    let _ = state.db.write(|tx| {
        tx.execute(
            "update consults
                set status = 'failed',
                    outcome = 'Dropped: subject task settled',
                    ended_at = coalesce(ended_at, ?)
              where status = 'pending'
                and subject_id is not null
                and (
                    not exists (
                        select 1 from tasks t where t.id = consults.subject_id and t.deleted_at is null
                    )
                    or exists (
                        select 1 from tasks t
                         where t.id = consults.subject_id
                           and t.status in ('completed', 'failed', 'cancelled')
                    )
                )",
            (now,),
        )?;
        Ok(())
    });
}

fn rpc_controller_drain(state: &RpcState) -> Result<Value, String> {
    drop_overtaken_consults(state, now_ms());
    let (_controllers, any_available, summary) = evaluate_controllers(state)?;
    let pending = pending_consult_count(state);
    let note = if !any_available {
        format!("no controller available: {summary}")
    } else if pending == 0 {
        "no pending consults".to_string()
    } else {
        format!("{pending} pending consult(s) retained; zero-token drain does not invoke an LLM")
    };
    Ok(json!({
        "answered": 0,
        "pending": pending,
        "note": note,
    }))
}
