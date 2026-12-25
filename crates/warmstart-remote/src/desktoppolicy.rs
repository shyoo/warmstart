//! Paired-desktop RPC policy and protocol version negotiation.
//!
//! Ported from `src/daemon/remote/desktoppolicy.ts` and `src/shared/rpcversion.ts`.

use serde::{Deserialize, Serialize};

/// Maximum supported span between `min` and `max` protocol versions.
pub const RPC_COMPATIBILITY_SPAN: u32 = 1;
/// Header carried by paired desktop clients on every RPC request and event socket upgrade.
pub const RPC_VERSION_HEADER: &str = "x-warmstart-rpc";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcVersionRange {
    pub min: u32,
    pub max: u32,
}

/// Active RPC version range matching `RPC_VERSION` in `src/shared/rpcversion.ts`.
pub const RPC_VERSION: RpcVersionRange = RpcVersionRange { min: 1, max: 1 };

/// Return the accepted protocol version when `requested` is an ASCII integer inside `[min, max]`.
pub fn accepts_rpc_version(local: RpcVersionRange, requested: Option<&str>) -> Option<u32> {
    let raw = requested?.trim();
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let version = raw.parse::<u32>().ok()?;
    if version >= local.min && version <= local.max {
        Some(version)
    } else {
        None
    }
}

/// Return a refusal message when a paired desktop is forbidden from calling `method`,
/// or `None` when desktop parity applies.
pub fn desktop_refusal(method: &str) -> Option<String> {
    if method.starts_with("agent.") {
        return Some(format!(
            "'{method}' is an agent's MCP identity and is never reachable from another computer."
        ));
    }
    match method {
        "daemon.shutdown" | "daemon.stop" => Some(
            "Stopping the daemon from another computer is not allowed; quit Warmstart on that machine."
                .into(),
        ),
        "remote.subscribe" => Some("Push subscriptions belong to paired phones.".into()),
        _ => None,
    }
}

/// Facts checked before a valid desktop token is allowed to proceed.
#[derive(Debug, Clone, Copy)]
pub struct DesktopRequestFacts<'a> {
    pub desktops_enabled: bool,
    /// True only when the connection is terminated over TLS.
    pub encrypted: bool,
    /// Value of the `x-warmstart-rpc` header.
    pub rpc_version: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopGateResult {
    Ok { version: u32 },
    Refused { status: u16, error: String },
}

/// Enforce the desktop-only TLS + enablement + RPC version gate.
pub fn desktop_gate(facts: &DesktopRequestFacts<'_>) -> DesktopGateResult {
    if !facts.desktops_enabled {
        return DesktopGateResult::Refused {
            status: 403,
            error: "paired desktops are switched off on this computer".into(),
        };
    }
    if !facts.encrypted {
        return DesktopGateResult::Refused {
            status: 403,
            error: "a desktop connects over HTTPS only".into(),
        };
    }
    match accepts_rpc_version(RPC_VERSION, facts.rpc_version) {
        Some(version) => DesktopGateResult::Ok { version },
        None => DesktopGateResult::Refused {
            status: 426,
            error: format!(
                "this computer speaks protocol v{}–v{}",
                RPC_VERSION.min, RPC_VERSION.max
            ),
        },
    }
}
