//! Live session RPC handlers (`session.*`) backed by `warmstart_runner::SessionRegistry`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{json, Value};
use warmstart_adapters::{DecodeOptions, PlanContext, SpawnRequest, Transport};
use warmstart_db::NewSession;
use warmstart_runner::{OutputFraming, PtySpawnSpec, SessionRecord, StreamSpawnSpec};

use super::{err_str, opt_str, opt_u64, req_str, RpcState};
use crate::performance::now_ms;

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        "session.list" => rpc_session_list(state),
        "session.spawn" => rpc_session_spawn(state, params),
        "session.backscroll" => rpc_session_backscroll(state, params),
        "session.close" => rpc_session_close(state, params),
        other => Err(format!("unknown session method '{other}'")),
    }
}

fn session_to_json(rec: &SessionRecord) -> Value {
    json!({
        "id": rec.session_id,
        "sessionId": rec.session_id,
        "workerId": rec.worker_id,
        "adapterId": rec.adapter_id,
        "transport": rec.transport,
        "cwd": rec.cwd.to_string_lossy().into_owned(),
        "taskId": rec.task_id,
        "runId": rec.run_id,
        "state": rec.state,
        "pid": rec.pid,
        "startedAt": rec.started_at,
        "closedAt": rec.closed_at,
    })
}

fn rpc_session_list(state: &RpcState) -> Result<Value, String> {
    let out: Vec<Value> = state
        .sessions
        .list_live()
        .iter()
        .map(session_to_json)
        .collect();
    Ok(Value::Array(out))
}

fn resolve_argv_command(raw: &[String]) -> (String, Vec<String>) {
    let first = raw[0].clone();
    let rest = raw[1..].to_vec();
    if cfg!(windows) && first.starts_with('/') {
        let mut args = vec![first];
        args.extend(rest);
        return ("cmd.exe".to_string(), args);
    }
    if let Some(found) = warmstart_os::which(&first) {
        return (found.to_string_lossy().into_owned(), rest);
    }
    (first, rest)
}

fn rpc_session_spawn(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let worker_id = req_str(params, "workerId")?;
    let cwd = PathBuf::from(req_str(params, "cwd")?);
    let worker = state
        .db
        .get_worker(worker_id)
        .map_err(err_str)?
        .ok_or_else(|| format!("worker '{worker_id}' not found"))?;

    if worker.human_occupied {
        return Err(format!("worker '{}' is human-occupied", worker.label));
    }

    let purpose = opt_str(params, "purpose").unwrap_or("work");
    if !worker.enabled && purpose != "login" {
        return Err(format!("worker '{}' is disabled", worker.label));
    }

    let transport_str = opt_str(params, "transport").unwrap_or("stream");
    let transport = match transport_str {
        "pty" => Transport::Pty,
        "stream" => Transport::Stream,
        other => return Err(format!("unsupported transport '{other}'")),
    };
    let cols = opt_u64(params, "cols").unwrap_or(80).clamp(1, u16::MAX as u64) as u16;
    let rows = opt_u64(params, "rows").unwrap_or(24).clamp(1, u16::MAX as u64) as u16;
    let task_id = opt_str(params, "taskId").map(ToOwned::to_owned);
    let run_id = opt_str(params, "runId").map(ToOwned::to_owned);

    let custom_argv: Option<Vec<String>> = params
        .and_then(|p| p.get("argv"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty());

    let (command, args, env_overrides) = if let Some(argv) = custom_argv {
        let (cmd, args) = resolve_argv_command(&argv);
        (cmd, args, BTreeMap::new())
    } else {
        let req = SpawnRequest::new(
            uuid::Uuid::new_v4().to_string(),
            &worker.isolation_root,
            &cwd,
            transport,
        );
        let ctx = PlanContext::host();
        let plan = state
            .adapters
            .plan(&worker.adapter_id, &req, &ctx)
            .map_err(|e| {
                let cli_name = state
                    .adapters
                    .get(&worker.adapter_id)
                    .map(|a| a.info().command.clone())
                    .unwrap_or_else(|_| worker.adapter_id.clone());
                format!("{cli_name}: {e}")
            })?;
        (
            plan.command.to_string_lossy().into_owned(),
            plan.args,
            plan.env,
        )
    };

    let agent_url = state.agent_url();
    let session_id = match transport {
        Transport::Pty => state
            .sessions
            .spawn_pty(PtySpawnSpec {
                session_id: None,
                worker_id: worker.id.clone(),
                adapter_id: worker.adapter_id.clone(),
                command,
                args,
                cwd: cwd.clone(),
                cols,
                rows,
                env_overrides,
                task_id: task_id.clone(),
                run_id: run_id.clone(),
                agent_url,
            })
            .map_err(err_str)?,
        Transport::Stream => {
            let decoder = state
                .adapters
                .get(&worker.adapter_id)
                .map_err(err_str)?
                .stream_decoder(DecodeOptions::default());
            state
                .sessions
                .spawn_stream(StreamSpawnSpec {
                    session_id: None,
                    worker_id: worker.id.clone(),
                    adapter_id: worker.adapter_id.clone(),
                    command: PathBuf::from(command),
                    args,
                    cwd: cwd.clone(),
                    env_overrides,
                    task_id: task_id.clone(),
                    run_id: run_id.clone(),
                    output_framing: OutputFraming::Message,
                    decoder,
                    agent_url,
                })
                .map_err(err_str)?
        }
    };

    let now = now_ms();
    let _ = state.db.insert_session(&NewSession {
        id: session_id.clone(),
        worker_id: worker.id.clone(),
        adapter_id: worker.adapter_id.clone(),
        transport: transport_str.to_string(),
        cwd: cwd.to_string_lossy().into_owned(),
        state: "live".to_string(),
        started_at: now,
        project_id: opt_str(params, "projectId").map(ToOwned::to_owned),
        model: worker.default_model.clone(),
        effort: worker.default_effort.clone(),
    });

    let rec = state
        .sessions
        .get(&session_id)
        .ok_or_else(|| format!("session '{session_id}' vanished after spawn"))?;
    Ok(session_to_json(&rec))
}

fn rpc_session_backscroll(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let data = state.sessions.scrollback(id).unwrap_or_default();
    Ok(json!({ "id": id, "data": data }))
}

fn rpc_session_close(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let closed = state.sessions.close_session(id);
    if let Ok(Some(mut row)) = state.db.get_session(id) {
        row.state = "closed".to_string();
        row.closed_at = Some(now_ms());
        let _ = state.db.update_session(&row);
    }
    Ok(json!({ "ok": true, "id": id, "closed": closed }))
}
