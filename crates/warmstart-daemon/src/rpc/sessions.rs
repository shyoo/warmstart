//! Live session RPC handlers (`session.*`) backed by `warmstart_runner::SessionRegistry`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tokio::sync::broadcast;
use warmstart_adapters::{DecodeOptions, PlanContext, SpawnRequest, Transport};
use warmstart_db::{NewSession, Session as DbSession};
use warmstart_runner::{
    OutputFraming, PtySpawnSpec, RunnerEvent, SessionRecord, SessionState, StreamSpawnSpec,
};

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

fn encode_project_dir(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

pub(crate) fn compute_transcript_path(isolation_root: &str, cwd: &Path, session_id: &str) -> String {
    Path::new(isolation_root)
        .join("projects")
        .join(encode_project_dir(cwd))
        .join(format!("{session_id}.jsonl"))
        .to_string_lossy()
        .into_owned()
}

fn session_state_str(state: SessionState) -> &'static str {
    match state {
        SessionState::Starting => "starting",
        SessionState::Live => "live",
        SessionState::Closing => "closing",
        SessionState::Closed => "closed",
        SessionState::Failed => "failed",
    }
}

fn session_context_window(state: &RpcState, adapter_id: &str, model: Option<&str>) -> Option<u64> {
    let model = model.filter(|m| !m.trim().is_empty())?;
    let ad = state.adapters.get(adapter_id).ok()?;
    let cm = state.cost_models.get(&ad.info().policy.cost_model_id)?;
    cm.model_spec(model).and_then(|spec| spec.context_window)
}

/// Canonical renderer-facing `Session` wire object combining DB metadata with live runtime state.
pub(crate) fn session_wire_json(
    state: &RpcState,
    db_row: Option<&DbSession>,
    live: Option<&SessionRecord>,
) -> Option<Value> {
    let id = live
        .map(|r| r.session_id.as_str())
        .or_else(|| db_row.map(|r| r.id.as_str()))?;
    let worker_id = live
        .map(|r| r.worker_id.as_str())
        .or_else(|| db_row.map(|r| r.worker_id.as_str()))?;
    let adapter_id = live
        .map(|r| r.adapter_id.as_str())
        .or_else(|| db_row.map(|r| r.adapter_id.as_str()))?;
    let transport = live
        .map(|r| r.transport.as_str())
        .or_else(|| db_row.map(|r| r.transport.as_str()))
        .unwrap_or("stream");
    let purpose = db_row
        .map(|r| r.purpose.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("work");
    let cwd = live
        .map(|r| r.cwd.to_string_lossy().into_owned())
        .or_else(|| db_row.map(|r| r.cwd.clone()))
        .unwrap_or_default();
    let project_id = db_row.and_then(|r| r.project_id.as_deref());
    let task_id = live.and_then(|r| r.task_id.as_deref());
    let run_id = live.and_then(|r| r.run_id.as_deref());
    let state_str = live
        .map(|r| session_state_str(r.state))
        .or_else(|| db_row.map(|r| r.state.as_str()))
        .unwrap_or("closed");
    let pid = live
        .and_then(|r| r.pid.map(i64::from))
        .or_else(|| db_row.and_then(|r| r.pid));
    let model = db_row.and_then(|r| r.model.as_deref());
    let effort = if warmstart_core::orchestrator::is_orchestrator_model_id(model) {
        None
    } else {
        db_row.and_then(|r| r.effort.as_deref())
    };
    let context_tokens = db_row.and_then(|r| r.context_tokens);
    let context_window = session_context_window(state, adapter_id, model);
    let cache_expires_at = db_row.and_then(|r| r.cache_expires_at);
    let last_request_started_at = db_row.and_then(|r| r.last_request_started_at);
    let tokens_since_compact = db_row.map(|r| r.tokens_since_compact).unwrap_or(0);
    let transcript_path = db_row.and_then(|r| r.transcript_path.as_deref());
    let started_at = live
        .map(|r| r.started_at)
        .or_else(|| db_row.map(|r| r.started_at))
        .unwrap_or(0);
    let closed_at = live
        .and_then(|r| r.closed_at)
        .or_else(|| db_row.and_then(|r| r.closed_at));
    let last_activity_at = live.and_then(|r| r.last_activity_at);
    let prompted_at = live.and_then(|r| r.prompted_at);

    Some(json!({
        "id": id,
        "sessionId": id,
        "workerId": worker_id,
        "adapterId": adapter_id,
        "transport": transport,
        "purpose": purpose,
        "cwd": cwd,
        "projectId": project_id,
        "taskId": task_id,
        "runId": run_id,
        "state": state_str,
        "pid": pid,
        "model": model,
        "effort": effort,
        "contextTokens": context_tokens,
        "contextWindow": context_window,
        "cacheExpiresAt": cache_expires_at,
        "lastRequestStartedAt": last_request_started_at,
        "tokensSinceCompact": tokens_since_compact,
        "transcriptPath": transcript_path,
        "startedAt": started_at,
        "closedAt": closed_at,
        "lastActivityAt": last_activity_at,
        "promptedAt": prompted_at,
        "idle": state_str == "idle",
    }))
}

pub(crate) fn session_json_by_id(state: &RpcState, session_id: &str) -> Option<Value> {
    let live = state.sessions.get(session_id);
    let db_row = state.db.get_session(session_id).ok().flatten();
    session_wire_json(state, db_row.as_ref(), live.as_ref())
}

fn rpc_session_list(state: &RpcState) -> Result<Value, String> {
    let out: Vec<Value> = state
        .sessions
        .list_live()
        .iter()
        .filter_map(|rec| {
            let db_row = state.db.get_session(&rec.session_id).ok().flatten();
            session_wire_json(state, db_row.as_ref(), Some(rec))
        })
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
    let raw_cwd = req_str(params, "cwd")?;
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

    let projectless = matches!(purpose, "login" | "probe" | "consult");
    let cwd = if raw_cwd == "." && projectless {
        let scratch = state.data_dir.join("scratch");
        let _ = std::fs::create_dir_all(&scratch);
        scratch
    } else {
        PathBuf::from(raw_cwd)
    };
    let _ = std::fs::create_dir_all(&worker.isolation_root);

    let transport_str = opt_str(params, "transport").unwrap_or("pty");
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
        });

    let minted_session_id = uuid::Uuid::new_v4().to_string();
    let adapter = state.adapters.get(&worker.adapter_id).ok();
    let adapter_info = adapter.map(|a| a.info().clone());
    let mints_session_id = adapter_info
        .as_ref()
        .map(|info| info.capabilities.mints_session_id.value)
        .unwrap_or(false);
    let transcript_path = if custom_argv.is_none() && mints_session_id {
        Some(compute_transcript_path(
            &worker.isolation_root,
            &cwd,
            &minted_session_id,
        ))
    } else {
        None
    };

    let route_argv_through_adapter = custom_argv.as_ref().is_some_and(|argv| {
        if argv.is_empty() {
            return true;
        }
        let matches_login = adapter_info.as_ref().is_some_and(|info| match &info.login {
            warmstart_adapters::spec::AdapterLogin::Cli { argv: login_argv } => {
                login_argv == argv
            }
            _ => false,
        });
        let matches_first_run = adapter
            .and_then(|a| a.first_run())
            .is_some_and(|fr| fr.argv == *argv);
        let flag_or_slash = argv.first().is_some_and(|s| {
            if s.starts_with('-') {
                true
            } else if s.starts_with('/') {
                let win_cmd_switch = cfg!(windows)
                    && (s.eq_ignore_ascii_case("/d")
                        || s.eq_ignore_ascii_case("/c")
                        || s.eq_ignore_ascii_case("/k"));
                !win_cmd_switch && !Path::new(s).exists()
            } else {
                false
            }
        });
        matches_login || matches_first_run || flag_or_slash
    });

    let (command, args, env_overrides) = if let Some(argv) = custom_argv {
        if route_argv_through_adapter {
            let mut req = SpawnRequest::new(
                minted_session_id.clone(),
                &worker.isolation_root,
                &cwd,
                transport,
            );
            req.argv = Some(argv);
            let ctx = adapter
                .map(PlanContext::host_for)
                .unwrap_or_else(PlanContext::host);
            let plan = state
                .adapters
                .plan(&worker.adapter_id, &req, &ctx)
                .map_err(|e| {
                    let cli_name = adapter_info
                        .as_ref()
                        .map(|info| info.command.clone())
                        .unwrap_or_else(|| worker.adapter_id.clone());
                    format!("{cli_name}: {e}")
                })?;
            (
                plan.command.to_string_lossy().into_owned(),
                plan.args,
                plan.env,
            )
        } else {
            let (cmd, args) = resolve_argv_command(&argv);
            (cmd, args, BTreeMap::new())
        }
    } else {
        let req = SpawnRequest::new(
            minted_session_id.clone(),
            &worker.isolation_root,
            &cwd,
            transport,
        );
        let ctx = adapter
            .map(PlanContext::host_for)
            .unwrap_or_else(PlanContext::host);
        let plan = state
            .adapters
            .plan(&worker.adapter_id, &req, &ctx)
            .map_err(|e| {
                let cli_name = adapter_info
                    .as_ref()
                    .map(|info| info.command.clone())
                    .unwrap_or_else(|| worker.adapter_id.clone());
                format!("{cli_name}: {e}")
            })?;
        (
            plan.command.to_string_lossy().into_owned(),
            plan.args,
            plan.env,
        )
    };

    // Subscribe BEFORE spawning so fast-exiting login probes never slip past the watcher.
    let login_rx = if purpose == "login" {
        Some(state.sessions.subscribe())
    } else {
        None
    };

    let agent_url = state.agent_url();
    let session_id = match transport {
        Transport::Pty => state
            .sessions
            .spawn_pty(PtySpawnSpec {
                session_id: Some(minted_session_id.clone()),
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
                    session_id: Some(minted_session_id.clone()),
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
    if let Ok(mut row) = state.db.insert_session(&NewSession {
        id: session_id.clone(),
        worker_id: worker.id.clone(),
        adapter_id: worker.adapter_id.clone(),
        transport: transport_str.to_string(),
        cwd: cwd.to_string_lossy().into_owned(),
        state: "live".to_string(),
        started_at: now,
        project_id: opt_str(params, "projectId").map(ToOwned::to_owned),
        model: worker.default_model.clone(),
        effort: if warmstart_core::orchestrator::is_orchestrator_model_id(
            worker.default_model.as_deref(),
        ) {
            None
        } else {
            worker.default_effort.clone()
        },
    }) {
        if transcript_path.is_some() || purpose != "work" {
            row.transcript_path = transcript_path.clone();
            row.purpose = purpose.to_string();
            let _ = state.db.update_session(&row);
        }
    }

    if let Some(mut rx) = login_rx {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let watcher_state = state.clone();
            let watched_session_id = session_id.clone();
            let watched_worker_id = worker.id.clone();
            handle.spawn(async move {
                let mut shutdown_rx = watcher_state.shutdown_tx.subscribe();
                let mut exited = watcher_state.sessions.get(&watched_session_id).is_none();
                while !exited {
                    tokio::select! {
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                return;
                            }
                        }
                        ev = rx.recv() => {
                            match ev {
                                Ok(RunnerEvent::SessionExit { session_id, .. })
                                    if session_id == watched_session_id =>
                                {
                                    exited = true;
                                }
                                Ok(_) => {}
                                Err(broadcast::error::RecvError::Lagged(_)) => {
                                    if watcher_state.sessions.get(&watched_session_id).is_none() {
                                        exited = true;
                                    }
                                }
                                Err(broadcast::error::RecvError::Closed) => return,
                            }
                        }
                    }
                }
                if let Ok(Some(mut row)) = watcher_state.db.get_session(&watched_session_id) {
                    if row.closed_at.is_none() {
                        row.state = "closed".to_string();
                        row.closed_at = Some(now_ms());
                        let _ = watcher_state.db.update_session(&row);
                    }
                }
                let refresh_state = watcher_state.clone();
                let refresh_worker = watched_worker_id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = super::workers::refresh_worker_identity(&refresh_state, &refresh_worker);
                })
                .await;
            });
        }
    }

    let rec = state
        .sessions
        .get(&session_id)
        .ok_or_else(|| format!("session '{session_id}' vanished after spawn"))?;
    let db_row = state.db.get_session(&session_id).ok().flatten();
    session_wire_json(state, db_row.as_ref(), Some(&rec))
        .ok_or_else(|| format!("session '{session_id}' vanished after spawn"))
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
        let was_login = row.purpose == "login";
        let worker_id = row.worker_id.clone();
        row.state = "closed".to_string();
        row.closed_at = Some(now_ms());
        let _ = state.db.update_session(&row);
        if was_login && !closed {
            let _ = super::workers::refresh_worker_identity(state, &worker_id);
        }
    }
    Ok(json!({ "ok": true, "id": id, "closed": closed }))
}

pub(crate) async fn rpc_session_close_async(
    state: &RpcState,
    params: Option<&Value>,
) -> Result<Value, String> {
    let id = req_str(params, "id")?.to_string();
    let closed = state
        .sessions
        .close_and_wait(&id, std::time::Duration::from_secs(5))
        .await;
    let db_state = state.clone();
    let db_id = id.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(Some(mut row)) = db_state.db.get_session(&db_id) {
            let was_login = row.purpose == "login";
            let worker_id = row.worker_id.clone();
            row.state = "closed".to_string();
            row.closed_at = Some(now_ms());
            let _ = db_state.db.update_session(&row);
            if was_login && !closed {
                let _ = super::workers::refresh_worker_identity(&db_state, &worker_id);
            }
        }
    })
    .await;
    Ok(json!({ "ok": true, "id": id, "closed": closed }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_project_dir_replaces_non_alphanumeric() {
        let cwd = Path::new(r"C:\Dev\my_repo.v2");
        assert_eq!(encode_project_dir(cwd), "C--Dev-my-repo-v2");
    }

    #[test]
    fn compute_transcript_path_contains_session_id_and_jsonl() {
        let sid = "12345678-1234-4123-8123-123456789abc";
        let path = compute_transcript_path("/tmp/iso", Path::new("/tmp/work repo"), sid);
        assert!(path.contains("projects"), "path: {path}");
        assert!(path.contains("-tmp-work-repo"), "path: {path}");
        assert!(path.ends_with(&format!("{sid}.jsonl")), "path: {path}");
    }
}
