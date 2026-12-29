//! Canonical wire protocol and shared domain types for Warmstart's Rust backend.
//!
//! Field names and JSON representations match `src/shared/protocol.ts`, `src/shared/tasks.ts`,
//! `src/shared/modelclass.ts`, and `src/daemon/server.ts` at baseline `v0.3.18`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

/// Latest SQLite `user_version` in the `v0.3.18` TypeScript daemon (`MIGRATION_COUNT` in `src/daemon/db.ts`).
pub const SCHEMA_BASELINE_VERSION: u32 = 101;

/// Published by `orchestratord` at `<dataDir>/orchestratord.json` (mode 0600 on Unix).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct DaemonEndpoint {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub version: String,
    pub started_at: i64,
}

/// Identifier carried on JSON RPC requests and responses.
///
/// The TypeScript wire contract uses `number` (`Date.now()` / monotonic counter); strings are
/// accepted when deserializing to tolerate external callers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(untagged)]
pub enum RpcId {
    Number(i64),
    String(String),
}

/// RPC request envelope accepted by `POST /rpc` and `POST /agent`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct RpcRequest {
    pub id: RpcId,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// Structured error returned when an RPC fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RpcError {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// RPC response envelope returned by `POST /rpc` and `POST /agent`.
///
/// Matches `src/shared/protocol.ts`:
/// - success: `{ "id": ..., "ok": true, "result": ... }`
/// - failure: `{ "id": ..., "ok": false, "error": { "message": "...", "code"?: "..." } }`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcResponse {
    Ok(RpcOkResponse),
    Err(RpcErrResponse),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcOkResponse {
    pub id: RpcId,
    pub ok: bool,
    pub result: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcErrResponse {
    pub id: RpcId,
    pub ok: bool,
    pub error: RpcError,
}

impl RpcResponse {
    pub fn ok(id: RpcId, result: Value) -> Self {
        Self::Ok(RpcOkResponse {
            id,
            ok: true,
            result,
        })
    }

    pub fn err(id: RpcId, message: impl Into<String>, code: Option<String>) -> Self {
        Self::Err(RpcErrResponse {
            id,
            ok: false,
            error: RpcError {
                message: message.into(),
                code,
            },
        })
    }

    pub fn id(&self) -> &RpcId {
        match self {
            Self::Ok(r) => &r.id,
            Self::Err(r) => &r.id,
        }
    }

    pub fn is_ok(&self) -> bool {
        match self {
            Self::Ok(r) => r.ok,
            Self::Err(_) => false,
        }
    }
}

/// Daemon log levels matching `LogLevel` in `src/shared/protocol.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

/// Built-in capability tiers matching `ModelClass` in `src/shared/modelclass.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum ModelClass {
    High,
    Med,
    Low,
}

/// Optimization weight vector matching `Objective` in `src/shared/tasks.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, TS)]
pub struct Objective {
    pub cost: f64,
    pub velocity: f64,
    pub quality: f64,
}

/// Built-in objective presets matching `PRESETS` in `src/shared/tasks.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum ObjectivePreset {
    Economy,
    Balanced,
    Velocity,
    Quality,
}

impl ObjectivePreset {
    pub fn weights(self) -> Objective {
        match self {
            Self::Economy => Objective {
                cost: 0.7,
                velocity: 0.15,
                quality: 0.15,
            },
            Self::Balanced => Objective {
                cost: 0.3,
                velocity: 0.3,
                quality: 0.4,
            },
            Self::Velocity => Objective {
                cost: 0.15,
                velocity: 0.7,
                quality: 0.15,
            },
            Self::Quality => Objective {
                cost: 0.15,
                velocity: 0.15,
                quality: 0.7,
            },
        }
    }
}

/// Task lifecycle state matching `TaskStatus` in `src/shared/tasks.ts` (post-t1608, no `draft`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Ready,
    Blocked,
    Scheduled,
    Assigned,
    Running,
    AwaitingHuman,
    WaitingWorkers,
    Idle,
    PausedQuota,
    PausedUser,
    LandingQueued,
    Cancelling,
    Cancelled,
    Completed,
    Failed,
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed)
    }

    /// Semantic rank used when sorting the Tasks table by `status` (higher = shown first in
    /// descending order: `running` -> active -> `awaiting_human` -> paused -> `blocked` ->
    /// `scheduled` -> `failed` -> `cancelled` -> `completed`).
    ///
    /// Kept in lockstep with `TASK_STATUS_SORT_RANK` in `src/shared/tasks.ts`.
    pub fn sort_rank(self) -> u8 {
        match self {
            Self::Running => 15,
            Self::Assigned => 14,
            Self::LandingQueued => 13,
            Self::Cancelling => 12,
            Self::Ready => 11,
            Self::AwaitingHuman => 10,
            Self::WaitingWorkers => 9,
            Self::PausedUser => 8,
            Self::PausedQuota => 7,
            Self::Blocked => 6,
            Self::Scheduled => 5,
            Self::Idle => 4,
            Self::Failed => 3,
            Self::Cancelled => 2,
            Self::Completed => 1,
        }
    }
}

/// Origin of a quota snapshot matching `QuotaSnapshot['source']` in `src/shared/protocol.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "kebab-case")]
pub enum QuotaSource {
    Cli,
    ConfigCache,
    Stream,
    Unknown,
}

/// A single rolling quota window matching `QuotaWindow` in `src/shared/protocol.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    pub id: String,
    pub label: String,
    pub percent: f64,
    pub resets_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
}

/// A sampled quota reading for one worker matching `QuotaSnapshot` in `src/shared/protocol.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct QuotaSnapshot {
    pub worker_id: String,
    pub windows: Vec<QuotaWindow>,
    pub sampled_at: i64,
    pub source: QuotaSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_silent: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn daemon_endpoint_matches_camel_case_json() {
        let ep = DaemonEndpoint {
            pid: 4242,
            port: 51234,
            token: "secret-token".to_string(),
            version: "0.3.18".to_string(),
            started_at: 1_766_700_000_000,
        };
        let encoded = serde_json::to_value(&ep).unwrap();
        assert_eq!(
            encoded,
            json!({
                "pid": 4242,
                "port": 51234,
                "token": "secret-token",
                "version": "0.3.18",
                "startedAt": 1_766_700_000_000_i64
            })
        );
        let decoded: DaemonEndpoint = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, ep);
    }

    #[test]
    fn rpc_request_round_trips_with_and_without_params() {
        let req_with = RpcRequest {
            id: RpcId::Number(1),
            method: "task.list".to_string(),
            params: Some(json!({ "projectId": "p1" })),
        };
        let v = serde_json::to_value(&req_with).unwrap();
        assert_eq!(v["id"], 1);
        assert_eq!(v["method"], "task.list");
        assert_eq!(serde_json::from_value::<RpcRequest>(v).unwrap(), req_with);

        let req_without: RpcRequest =
            serde_json::from_value(json!({ "id": "abc", "method": "health" })).unwrap();
        assert_eq!(req_without.id, RpcId::String("abc".to_string()));
        assert!(req_without.params.is_none());
        let encoded = serde_json::to_value(&req_without).unwrap();
        assert!(encoded.get("params").is_none());
    }

    #[test]
    fn rpc_response_matches_daemon_envelope() {
        let ok = RpcResponse::ok(RpcId::Number(7), json!({ "alive": true }));
        let ok_json = serde_json::to_value(&ok).unwrap();
        assert_eq!(
            ok_json,
            json!({ "id": 7, "ok": true, "result": { "alive": true } })
        );
        let ok_decoded: RpcResponse = serde_json::from_value(ok_json).unwrap();
        assert!(ok_decoded.is_ok());
        assert_eq!(ok_decoded.id(), &RpcId::Number(7));

        let err = RpcResponse::err(RpcId::Number(8), "unknown method 'foo'", None);
        let err_json = serde_json::to_value(&err).unwrap();
        assert_eq!(
            err_json,
            json!({ "id": 8, "ok": false, "error": { "message": "unknown method 'foo'" } })
        );
        let err_decoded: RpcResponse = serde_json::from_value(err_json).unwrap();
        assert!(!err_decoded.is_ok());

        let err_with_code: RpcResponse = serde_json::from_value(json!({
            "id": 9,
            "ok": false,
            "error": { "message": "denied", "code": "E_FORBIDDEN" }
        }))
        .unwrap();
        match err_with_code {
            RpcResponse::Err(r) => assert_eq!(r.error.code.as_deref(), Some("E_FORBIDDEN")),
            RpcResponse::Ok(_) => panic!("expected error response"),
        }
    }

    #[test]
    fn quota_snapshot_round_trips() {
        let snap = QuotaSnapshot {
            worker_id: "w1".to_string(),
            windows: vec![QuotaWindow {
                id: "5h".to_string(),
                label: "5h".to_string(),
                percent: 42.5,
                resets_at: Some(1_766_710_000_000),
                group: Some("gemini".to_string()),
                duration_ms: Some(5 * 60 * 60 * 1000),
            }],
            sampled_at: 1_766_700_000_000,
            source: QuotaSource::ConfigCache,
            error: None,
            vendor_silent: Some(false),
        };
        let encoded = serde_json::to_value(&snap).unwrap();
        assert_eq!(encoded["workerId"], "w1");
        assert_eq!(encoded["source"], "config-cache");
        assert_eq!(encoded["vendorSilent"], false);
        assert!(encoded.get("error").is_none());
        assert_eq!(encoded["windows"][0]["resetsAt"], 1_766_710_000_000_i64);
        assert_eq!(encoded["windows"][0]["durationMs"], 18_000_000_i64);
        assert_eq!(
            serde_json::from_value::<QuotaSnapshot>(encoded).unwrap(),
            snap
        );
    }

    #[test]
    fn task_status_and_objective_match_ts() {
        assert_eq!(
            serde_json::to_value(TaskStatus::LandingQueued).unwrap(),
            json!("landing_queued")
        );
        assert_eq!(
            serde_json::to_value(TaskStatus::AwaitingHuman).unwrap(),
            json!("awaiting_human")
        );
        assert!(TaskStatus::Completed.is_terminal());
        assert!(TaskStatus::Cancelled.is_terminal());
        assert!(TaskStatus::Failed.is_terminal());
        assert!(!TaskStatus::Running.is_terminal());
        assert!(!TaskStatus::LandingQueued.is_terminal());

        let balanced = ObjectivePreset::Balanced.weights();
        assert!((balanced.cost + balanced.velocity + balanced.quality - 1.0).abs() < 1e-9);
    }

    #[test]
    fn task_status_sort_rank_orders_semantically() {
        let descending = [
            TaskStatus::Running,
            TaskStatus::Assigned,
            TaskStatus::LandingQueued,
            TaskStatus::Cancelling,
            TaskStatus::Ready,
            TaskStatus::AwaitingHuman,
            TaskStatus::WaitingWorkers,
            TaskStatus::PausedUser,
            TaskStatus::PausedQuota,
            TaskStatus::Blocked,
            TaskStatus::Scheduled,
            TaskStatus::Idle,
            TaskStatus::Failed,
            TaskStatus::Cancelled,
            TaskStatus::Completed,
        ];
        for (idx, status) in descending.iter().enumerate() {
            let expected = (descending.len() - idx) as u8;
            assert_eq!(status.sort_rank(), expected, "unexpected rank for {status:?}");
            assert!(status.sort_rank() > 0);
        }
        let mut ranks: Vec<u8> = descending.iter().map(|s| s.sort_rank()).collect();
        let raw_ranks = ranks.clone();
        ranks.sort_unstable();
        ranks.dedup();
        assert_eq!(ranks.len(), descending.len());
        assert!(raw_ranks.windows(2).all(|w| w[0] > w[1]));
    }
}
