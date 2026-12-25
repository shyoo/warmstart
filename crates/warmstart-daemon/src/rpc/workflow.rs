//! Human questions and approval rule/record RPC handlers (`question.*`, `approval.*`).

use serde_json::{json, Value};
use warmstart_workflow::approvals::{
    add_rule, answer_approval, list_rules, open_approvals, RuleEffect,
};
use warmstart_workflow::questions::{
    answer_question, create_question, open_questions, NewQuestionInput,
};

use super::{err_str, opt_i64, opt_str, req_str, RpcState};
use crate::performance::now_ms;

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        "question.ask" => rpc_question_ask(state, params),
        "question.list" => rpc_question_list(state, params),
        "question.answer" => rpc_question_answer(state, params),
        "approval.list" => rpc_approval_list(state, params),
        "approval.listRules" => rpc_approval_list_rules(state, params),
        "approval.addRule" => rpc_approval_add_rule(state, params),
        "approval.answer" => rpc_approval_answer(state, params),
        other => Err(format!("unknown workflow method '{other}'")),
    }
}

fn rpc_question_ask(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let question = req_str(params, "question")?.to_string();
    let session_id = opt_str(params, "sessionId").unwrap_or("system").to_string();
    let origin = opt_str(params, "origin").unwrap_or("ask_human").to_string();
    let kind = opt_str(params, "kind").unwrap_or("choice").to_string();
    let header = opt_str(params, "header").map(ToOwned::to_owned);
    let options_json = params
        .and_then(|p| p.get("options"))
        .map(|v| v.to_string());
    let action_json = params
        .and_then(|p| p.get("action"))
        .map(|v| v.to_string());
    let wait_ms = opt_i64(params, "waitMs");

    let record = create_question(
        &state.db,
        NewQuestionInput {
            id: None,
            session_id,
            run_id: opt_str(params, "runId").map(ToOwned::to_owned),
            task_id: opt_str(params, "taskId").map(ToOwned::to_owned),
            project_id: opt_str(params, "projectId").map(ToOwned::to_owned),
            origin,
            kind,
            question,
            header,
            options_json,
            wait_ms,
            action_json,
        },
        now_ms(),
    )
    .map_err(err_str)?;

    let out = serde_json::to_value(&record).map_err(err_str)?;
    state.broadcast(&json!({ "type": "question.asked", "question": out }));
    Ok(out)
}

fn rpc_question_list(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let task_id = opt_str(params, "taskId");
    let rows = open_questions(&state.db, task_id).map_err(err_str)?;
    serde_json::to_value(rows).map_err(err_str)
}

fn rpc_question_answer(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let answered_by = opt_str(params, "answeredBy").unwrap_or("human");
    let answer_val = if let Some(a) = params.and_then(|p| p.get("answer")) {
        a.clone()
    } else {
        json!({
            "optionIds": params.and_then(|p| p.get("optionIds")).cloned().unwrap_or_else(|| json!([])),
            "text": params.and_then(|p| p.get("text")).cloned().unwrap_or(Value::Null),
        })
    };
    let answer_json = serde_json::to_string(&answer_val).map_err(err_str)?;
    let answered = answer_question(&state.db, id, &answer_json, answered_by, now_ms())
        .map_err(err_str)?;
    if !answered {
        return Err(format!("question '{id}' not found or already answered"));
    }

    if let Ok(mut waiters) = state.question_waiters.lock() {
        if let Some(tx) = waiters.remove(id) {
            let _ = tx.send(answer_val.clone());
        }
    }

    state.broadcast(&json!({
        "type": "question.answered",
        "id": id,
        "answer": answer_val,
    }));
    Ok(json!({ "ok": true, "id": id, "answered": true }))
}

fn rpc_approval_list(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let task_id = opt_str(params, "taskId");
    let rows = open_approvals(&state.db, task_id).map_err(err_str)?;
    serde_json::to_value(rows).map_err(err_str)
}

fn rpc_approval_list_rules(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = opt_str(params, "projectId");
    let rows = list_rules(&state.db, project_id).map_err(err_str)?;
    serde_json::to_value(rows).map_err(err_str)
}

fn rpc_approval_add_rule(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let tool = req_str(params, "tool")?;
    let pattern = req_str(params, "pattern")?;
    let effect_raw = req_str(params, "effect")?;
    let effect = RuleEffect::parse(effect_raw).map_err(err_str)?;
    let project_id = opt_str(params, "projectId");
    let created_by = opt_str(params, "createdBy").unwrap_or("human");
    let rule = add_rule(&state.db, project_id, tool, pattern, effect, created_by, now_ms())
        .map_err(err_str)?;
    let out = serde_json::to_value(&rule).map_err(err_str)?;
    state.broadcast(&json!({ "type": "approval.ruleChanged", "rule": out }));
    Ok(out)
}

fn rpc_approval_answer(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let answer = req_str(params, "answer")?;
    let answered_by = opt_str(params, "answeredBy").unwrap_or("human");
    let ok = answer_approval(&state.db, id, answer, answered_by, now_ms()).map_err(err_str)?;
    if !ok {
        return Err(format!("approval '{id}' not found or already answered"));
    }
    state.broadcast(&json!({
        "type": "approval.answered",
        "id": id,
        "answer": answer,
    }));
    Ok(json!({ "ok": true, "id": id, "answer": answer }))
}
