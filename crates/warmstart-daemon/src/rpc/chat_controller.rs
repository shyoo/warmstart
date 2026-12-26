//! Chat thread and zero-token controller RPC handlers (`chat.*`, `controller.*`).
//!
//! Every controller eligibility check flows through `warmstart_scheduler::eligibility::check_eligibility`
//! for `EligibilityPurpose::Judgment`.

use serde_json::{json, Value};
use warmstart_scheduler::eligibility::{check_eligibility, EligibilityPurpose};

use super::{err_str, opt_str, req_str, RpcState};
use crate::performance::now_ms;
use crate::scheduler_loop::build_dispatch_eligibility;

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        "chat.history" => rpc_chat_history(state, params),
        "chat.send" => rpc_chat_send(state, params),
        "controller.report" => rpc_controller_report(state),
        "controller.drain" => rpc_controller_drain(state),
        other => Err(format!("unknown chat/controller method '{other}'")),
    }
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
        let account = build_dispatch_eligibility(&w, &state.adapters);
        let refusal = check_eligibility(&account, EligibilityPurpose::Judgment);
        let available = refusal.is_none();
        if available {
            any_available = true;
        }
        let reason = match refusal {
            Some(r) if !r.why.trim().is_empty() => r.why,
            Some(_) => format!("{} unavailable for judgment", w.label),
            None => String::new(),
        };
        if !reason.is_empty() {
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

fn rpc_controller_report(state: &RpcState) -> Result<Value, String> {
    let (controllers, _any_available, _summary) = evaluate_controllers(state)?;
    let pending = pending_consult_count(state);
    Ok(json!({
        "controllers": controllers,
        "pending": pending,
        "spentTokens": 0,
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
