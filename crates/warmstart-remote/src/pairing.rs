//! Short-lived single-use pairing codes, kind isolation, rate limiting, and pairing links.
//!
//! Ported from `src/daemon/remote/pairing.ts`, `src/daemon/api/remote.ts`,
//! and `src/shared/rpcversion.ts`.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use warmstart_db::Db;

use crate::crypto::{constant_time_eq_str, random_bytes_16};
use crate::devices::{mint_device, MintedDevice, RemoteDeviceKind};
use crate::Result;

/// Crockford-like unambiguous alphabet (32 symbols = 5 bits per character).
pub const PAIRING_ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// Pairing code length (8 characters).
pub const PAIRING_CODE_LEN: usize = 8;
/// Default pairing code lifetime (120 seconds).
pub const PAIRING_TTL_MS: i64 = 120_000;
/// Maximum failed pairing attempts allowed per client address inside [`RATE_LIMIT_WINDOW_MS`].
pub const RATE_LIMIT_MAX_FAILURES: usize = 5;
/// Sliding window for pairing failure rate limiting (60 seconds).
pub const RATE_LIMIT_WINDOW_MS: i64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssuedPairingCode {
    pub code: String,
    pub expires_at: i64,
    pub kind: RemoteDeviceKind,
}

#[derive(Debug, Clone)]
struct PendingCode {
    code: String,
    expires_at: i64,
    used: bool,
}

/// Thread-safe store holding at most one live pairing code per [`RemoteDeviceKind`].
///
/// The kind belongs to the code issued by the host: presenting a phone code as a desktop pairing
/// (or the reverse) fails **without** spending the live code.
pub struct PairingStore {
    ttl_ms: i64,
    pending: Mutex<HashMap<RemoteDeviceKind, PendingCode>>,
}

impl Default for PairingStore {
    fn default() -> Self {
        Self::new()
    }
}

impl PairingStore {
    pub fn new() -> Self {
        Self::with_ttl(PAIRING_TTL_MS)
    }

    pub fn with_ttl(ttl_ms: i64) -> Self {
        Self {
            ttl_ms,
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// Issue a fresh single-use pairing code for `kind`, replacing any prior pending code of that kind.
    pub fn issue(&self, now_ms: i64, kind: RemoteDeviceKind) -> IssuedPairingCode {
        let bytes = random_bytes_16();
        let mut code = String::with_capacity(PAIRING_CODE_LEN);
        for &b in &bytes[..PAIRING_CODE_LEN] {
            // 32 symbols evenly divide 256 so masking introduces zero modulo bias.
            code.push(PAIRING_ALPHABET[(b & 0x1f) as usize] as char);
        }
        let expires_at = now_ms + self.ttl_ms;
        if let Ok(mut guard) = self.pending.lock() {
            guard.insert(
                kind,
                PendingCode {
                    code: code.clone(),
                    expires_at,
                    used: false,
                },
            );
        }
        IssuedPairingCode {
            code,
            expires_at,
            kind,
        }
    }

    /// Redeem a pairing code into a freshly minted device credential.
    ///
    /// Returns `Ok(None)` when missing, expired, already spent, wrong kind, or mismatched.
    /// Wrong-kind attempts never consume the other kind's live code.
    pub fn redeem(
        &self,
        db: &Db,
        code: &str,
        label: &str,
        _address: &str,
        now_ms: i64,
        kind: RemoteDeviceKind,
    ) -> Result<Option<MintedDevice>> {
        let normalized = code.trim().to_ascii_uppercase();
        if normalized.is_empty() {
            return Ok(None);
        }

        let matched = {
            let mut guard = match self.pending.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            let Some(entry) = guard.get_mut(&kind) else {
                return Ok(None);
            };
            if entry.used || entry.expires_at < now_ms {
                return Ok(None);
            }
            if !constant_time_eq_str(&entry.code, &normalized) {
                return Ok(None);
            }
            entry.used = true;
            true
        };

        if !matched {
            return Ok(None);
        }
        Ok(Some(mint_device(db, label, kind, now_ms)?))
    }
}

/// Bounded per-address failure rate limiter for `/remote/pair`.
pub struct PairingRateLimiter {
    max_failures: usize,
    window_ms: i64,
    failures: Mutex<HashMap<String, Vec<i64>>>,
}

impl Default for PairingRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl PairingRateLimiter {
    pub fn new() -> Self {
        Self::with_limits(RATE_LIMIT_MAX_FAILURES, RATE_LIMIT_WINDOW_MS)
    }

    pub fn with_limits(max_failures: usize, window_ms: i64) -> Self {
        Self {
            max_failures,
            window_ms,
            failures: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_limited(&self, address: &str, now_ms: i64) -> bool {
        let guard = match self.failures.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.get(address).is_some_and(|times| {
            times
                .iter()
                .filter(|&&t| now_ms - t < self.window_ms)
                .count()
                >= self.max_failures
        })
    }

    pub fn record_failure(&self, address: &str, now_ms: i64) {
        let mut guard = match self.failures.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let list = guard.entry(address.to_string()).or_default();
        list.retain(|&t| now_ms - t < self.window_ms);
        list.push(now_ms);
        // Prune addresses whose failure windows have fully expired so memory stays bounded.
        guard.retain(|_, times| times.iter().any(|&t| now_ms - t < self.window_ms));
    }
}

/// The QR destination for phone pairing: public shell plus one-time code, never an API route.
pub fn pairing_url(base: &str, code: &str) -> String {
    format!("{}/#/pair?code={}", base.trim_end_matches('/'), code)
}

/// The link shown for pairing another desktop (distinct route from phone pairing).
pub fn desktop_pairing_link(origin: &str, code: &str) -> String {
    format!(
        "{}/#/desktop-pair?code={}",
        origin.trim_end_matches('/'),
        code
    )
}
