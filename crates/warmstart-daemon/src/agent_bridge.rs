//! Per-session `/agent` authentication and RPC bridge backed by `warmstart-runner`.
//!
//! Enforces every `/agent` invariant before any handler runs:
//! - Constant-time bearer lookup against `SessionRegistry::agent_tokens` (rejects empty, unknown,
//!   revoked, and daemon master tokens).
//! - Method allowlist strictly restricted to `warmstart_runner::AGENT_METHODS` (never `task.delete`).
//! - Requires an open run (`ended_at IS NULL`) for the authenticated session.
//! - `question.ask` origin narrowed to `warmstart_runner::AGENT_ASK_ORIGINS`.
//! - Per-session rolling rate limit via `AgentTokenStore::rate_limit_refusal`.
//! - Overwrites `params.sessionId` with the token-authenticated session id so callers cannot spoof.

use std::sync::Arc;

use serde_json::{Map, Value};
use warmstart_db::Db;
use warmstart_protocol::{RpcRequest, RpcResponse};
use warmstart_runner::{
    is_agent_method, is_allowed_ask_origin, SessionRegistry, AGENT_CLI_COMMAND,
};

use crate::performance::now_ms;
use crate::rpc::{dispatch_rpc, AgentAuthHandler, RpcState};

const NO_OPEN_RUN_MESSAGE: &str = "This session has no open run, so there is nothing to act for: the run already ended — by task_complete, await_human, or a question filed for a person. STOP HERE; you will be started again if there is more to do.";

/// [`AgentAuthHandler`] backed by `warmstart_runner::SessionRegistry` and SQLite run state.
pub struct RunnerAgentAuth {
    sessions: Arc<SessionRegistry>,
    db: Arc<Db>,
}

impl RunnerAgentAuth {
    pub fn new(sessions: Arc<SessionRegistry>, db: Arc<Db>) -> Self {
        Self { sessions, db }
    }

    fn has_open_run(&self, session_id: &str) -> bool {
        self.db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select 1 from runs where session_id = ? and ended_at is null limit 1",
                )?;
                let mut rows = stmt.query((session_id,))?;
                Ok(rows.next()?.is_some())
            })
            .unwrap_or(false)
    }

    fn authorize_and_sanitize(
        &self,
        session_id: &str,
        request: &RpcRequest,
    ) -> Result<RpcRequest, (u16, String)> {
        if !is_agent_method(&request.method) {
            return Err((
                200,
                format!(
                    "{} is not a worker tool and is not reachable from {AGENT_CLI_COMMAND}.",
                    request.method
                ),
            ));
        }

        if !self.has_open_run(session_id) {
            return Err((200, NO_OPEN_RUN_MESSAGE.to_string()));
        }

        if request.method == "question.ask" {
            let origin = request
                .params
                .as_ref()
                .and_then(|p| p.get("origin"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !is_allowed_ask_origin(origin) {
                return Err((
                    200,
                    format!(
                        "A question from {AGENT_CLI_COMMAND} may only be an ask_human or a checkpoint."
                    ),
                ));
            }
        }

        if let Some(reason) = self
            .sessions
            .agent_tokens
            .rate_limit_refusal(session_id, now_ms())
        {
            return Err((200, reason));
        }

        let mut map = match request.params.clone() {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        map.insert(
            "sessionId".to_string(),
            Value::String(session_id.to_string()),
        );

        Ok(RpcRequest {
            id: request.id.clone(),
            method: request.method.clone(),
            params: Some(Value::Object(map)),
        })
    }

    /// Async variant allowing long-polling handlers (such as `agent.split`) over `/agent`.
    pub async fn handle_agent_rpc_async(
        &self,
        session_id: &str,
        request: &RpcRequest,
        rpc_state: &RpcState,
    ) -> Result<Value, (u16, String)> {
        let sanitized = self.authorize_and_sanitize(session_id, request)?;
        if sanitized.method == "question.ask" {
            return crate::rpc::workflow::rpc_question_ask_for_helper(
                rpc_state,
                sanitized.params.as_ref(),
            )
            .map_err(|msg| (200, msg));
        }
        let (code, resp) = crate::rpc::dispatch_rpc_async(rpc_state, &sanitized).await;
        unwrap_rpc_response(code, resp)
    }
}

impl AgentAuthHandler for RunnerAgentAuth {
    fn authorize_token(&self, bearer_token: &str) -> Option<String> {
        self.sessions
            .agent_tokens
            .session_for_agent_token(bearer_token)
    }

    fn handle_agent_rpc(
        &self,
        session_id: &str,
        request: &RpcRequest,
        rpc_state: &RpcState,
    ) -> Result<Value, (u16, String)> {
        let sanitized = self.authorize_and_sanitize(session_id, request)?;
        if sanitized.method == "question.ask" {
            return crate::rpc::workflow::rpc_question_ask_for_helper(
                rpc_state,
                sanitized.params.as_ref(),
            )
            .map_err(|msg| (200, msg));
        }
        let (code, resp) = dispatch_rpc(rpc_state, &sanitized);
        unwrap_rpc_response(code, resp)
    }

    fn handle_agent_rpc_async<'a>(
        &'a self,
        session_id: String,
        request: RpcRequest,
        rpc_state: RpcState,
    ) -> crate::rpc::AgentRpcFuture<'a> {
        Box::pin(async move {
            RunnerAgentAuth::handle_agent_rpc_async(self, &session_id, &request, &rpc_state).await
        })
    }
}

fn unwrap_rpc_response(code: u16, resp: RpcResponse) -> Result<Value, (u16, String)> {
    match resp {
        RpcResponse::Ok(ok) => Ok(ok.result),
        RpcResponse::Err(err) => Err((code, err.error.message)),
    }
}
