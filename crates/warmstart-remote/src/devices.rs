//! Paired device registry, hashed token storage, constant-time bearer verification,
//! revocation (hard delete per `t353`), and device-scoped push subscriptions.
//!
//! Ported from `src/daemon/remote/devices.ts` and `src/daemon/remote/push.ts`.

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use warmstart_db::Db;

use crate::crypto::{constant_time_eq_str, random_hex_token_32, sha256_hex};
use crate::{Result, RemoteError};

/// Which authorization policy a paired credential receives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteDeviceKind {
    Phone,
    Desktop,
}

impl RemoteDeviceKind {
    /// Anything that is not literally `"desktop"` is a phone — the narrower policy is the safe
    /// reading of a value this build did not write.
    pub fn from_stored(value: &str) -> Self {
        if value == "desktop" {
            Self::Desktop
        } else {
            Self::Phone
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Phone => "phone",
            Self::Desktop => "desktop",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDevice {
    pub id: String,
    pub label: String,
    pub kind: RemoteDeviceKind,
    pub created_at: i64,
    pub last_seen_at: Option<i64>,
    pub last_address: Option<String>,
    pub revoked_at: Option<i64>,
}

/// Newly minted device credential. `Debug` explicitly redacts `token` so it never leaks in logs.
#[derive(Clone, PartialEq, Eq)]
pub struct MintedDevice {
    pub device: RemoteDevice,
    pub token: String,
}

impl fmt::Debug for MintedDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MintedDevice")
            .field("device", &self.device)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushSubscription {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
}

/// Hash a bearer token with SHA-256 (lowercase hex). Raw tokens are never stored at rest.
pub fn hash_token(token: &str) -> String {
    sha256_hex(token.as_bytes())
}

/// Verify a presented bearer token against a stored hex hash using constant-time equality.
pub fn verify_token_hash(stored_hash: &str, presented_token: &str) -> bool {
    if presented_token.is_empty() || stored_hash.is_empty() {
        return false;
    }
    let candidate = hash_token(presented_token);
    constant_time_eq_str(stored_hash, &candidate)
}

/// List active (non-tombstoned) paired devices ordered by creation time.
pub fn list_remote_devices(db: &Db) -> Result<Vec<RemoteDevice>> {
    let devices = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select id, label, kind, created_at, last_seen_at, last_address, revoked_at
               from remote_devices
              where revoked_at is null
              order by created_at asc",
        )?;
        let mut rows = stmt.query(())?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let kind_str: String = row.get(2)?;
            out.push(RemoteDevice {
                id: row.get(0)?,
                label: row.get(1)?,
                kind: RemoteDeviceKind::from_stored(&kind_str),
                created_at: row.get(3)?,
                last_seen_at: row.get(4)?,
                last_address: row.get(5)?,
                revoked_at: row.get(6)?,
            });
        }
        Ok(out)
    })?;
    Ok(devices)
}

/// Mint a new paired device, storing only its SHA-256 token hash in SQLite.
pub fn mint_device(
    db: &Db,
    label: &str,
    kind: RemoteDeviceKind,
    now_ms: i64,
) -> Result<MintedDevice> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return Err(RemoteError::InvalidInput(
            "device label must not be empty".into(),
        ));
    }
    let id = Uuid::new_v4().to_string();
    let token = random_hex_token_32();
    let token_hash = hash_token(&token);

    db.write(|tx| {
        tx.execute(
            "insert into remote_devices (id, label, kind, token_hash, created_at)
             values (?, ?, ?, ?, ?)",
            (&id, trimmed, kind.as_str(), &token_hash, now_ms),
        )?;
        Ok(())
    })?;

    Ok(MintedDevice {
        device: RemoteDevice {
            id,
            label: trimmed.to_string(),
            kind,
            created_at: now_ms,
            last_seen_at: None,
            last_address: None,
            revoked_at: None,
        },
        token,
    })
}

/// Authenticate a bearer token against `remote_devices` using constant-time hash comparison.
/// Returns `Ok(None)` for unknown, empty, revoked, or legacy-tombstoned devices.
pub fn verify_device(db: &Db, token: &str) -> Result<Option<RemoteDevice>> {
    if token.is_empty() {
        return Ok(None);
    }
    let candidate_hash = hash_token(token);
    let found = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select id, label, kind, token_hash, created_at, last_seen_at, last_address, revoked_at
               from remote_devices
              where token_hash = ? and revoked_at is null",
        )?;
        let mut rows = stmt.query((&candidate_hash,))?;
        if let Some(row) = rows.next()? {
            let stored_hash: String = row.get(3)?;
            let kind_str: String = row.get(2)?;
            Ok(Some((
                stored_hash,
                RemoteDevice {
                    id: row.get(0)?,
                    label: row.get(1)?,
                    kind: RemoteDeviceKind::from_stored(&kind_str),
                    created_at: row.get(4)?,
                    last_seen_at: row.get(5)?,
                    last_address: row.get(6)?,
                    revoked_at: row.get(7)?,
                },
            )))
        } else {
            Ok(None)
        }
    })?;

    match found {
        Some((stored_hash, device)) if constant_time_eq_str(&stored_hash, &candidate_hash) => {
            Ok(Some(device))
        }
        _ => Ok(None),
    }
}

/// Record the last seen timestamp and remote address for an active device.
pub fn touch_device(db: &Db, id: &str, address: &str, now_ms: i64) -> Result<bool> {
    let updated = db.write(|tx| {
        Ok(tx.execute(
            "update remote_devices set last_seen_at = ?, last_address = ?
              where id = ? and revoked_at is null",
            (now_ms, address, id),
        )?)
    })?;
    Ok(updated > 0)
}

/// Revoke a device by hard-deleting its row (including `token_hash`) and dropping all of its
/// push subscriptions inside one transaction (per `t353`).
pub fn revoke_device(db: &Db, id: &str) -> Result<bool> {
    let deleted = db.write(|tx| {
        tx.execute(
            "delete from remote_push_subscriptions where device_id = ?",
            (id,),
        )?;
        Ok(tx.execute("delete from remote_devices where id = ?", (id,))?)
    })?;
    Ok(deleted > 0)
}

/// Save or reassign a Web Push subscription to `device_id`.
pub fn subscribe_push(
    db: &Db,
    device_id: &str,
    sub: &PushSubscription,
    now_ms: i64,
) -> Result<()> {
    if sub.endpoint.trim().is_empty() {
        return Err(RemoteError::InvalidInput(
            "push subscription endpoint must not be empty".into(),
        ));
    }
    db.write(|tx| {
        tx.execute(
            "insert into remote_push_subscriptions (endpoint, device_id, p256dh, auth, created_at)
             values (?, ?, ?, ?, ?)
             on conflict(endpoint) do update set
                device_id = excluded.device_id,
                p256dh = excluded.p256dh,
                auth = excluded.auth",
            (&sub.endpoint, device_id, &sub.p256dh, &sub.auth, now_ms),
        )?;
        Ok(())
    })?;
    Ok(())
}

/// Remove a push subscription by endpoint.
pub fn unsubscribe_push(db: &Db, endpoint: &str) -> Result<bool> {
    let deleted = db.write(|tx| {
        Ok(tx.execute(
            "delete from remote_push_subscriptions where endpoint = ?",
            (endpoint,),
        )?)
    })?;
    Ok(deleted > 0)
}

/// List all push subscriptions as `(device_id, PushSubscription)`.
pub fn list_push_subscriptions(db: &Db) -> Result<Vec<(String, PushSubscription)>> {
    let subs = db.read(|conn| {
        let mut stmt = conn.prepare(
            "select device_id, endpoint, p256dh, auth from remote_push_subscriptions",
        )?;
        let mut rows = stmt.query(())?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push((
                row.get::<_, String>(0)?,
                PushSubscription {
                    endpoint: row.get(1)?,
                    p256dh: row.get(2)?,
                    auth: row.get(3)?,
                },
            ));
        }
        Ok(out)
    })?;
    Ok(subs)
}
