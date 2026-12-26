//! Remote listener configuration, bind mode validation, and SQLite persistence.
//!
//! Ported from `src/daemon/remote/config.ts`.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use warmstart_db::Db;

use crate::{Result, RemoteError};

/// Default port for the remote/mobile listener when unset in `remote_config`.
pub const DEFAULT_REMOTE_PORT: u16 = 8787;

/// Allowed bind modes for the remote listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteBind {
    Loopback,
    Lan,
    Tailscale,
    Both,
}

impl RemoteBind {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "loopback" => Ok(Self::Loopback),
            "lan" => Ok(Self::Lan),
            "tailscale" => Ok(Self::Tailscale),
            "both" => Ok(Self::Both),
            other => Err(RemoteError::InvalidInput(format!(
                "invalid remote bind mode '{other}'; expected one of loopback, lan, tailscale, both"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Loopback => "loopback",
            Self::Lan => "lan",
            Self::Tailscale => "tailscale",
            Self::Both => "both",
        }
    }

    /// Tailscale certificates are issued only for `host.tailnet.ts.net`, so bare LAN and
    /// loopback binds must never advertise TLS using a tailnet cert.
    pub fn allows_tls(self) -> bool {
        matches!(self, Self::Tailscale | Self::Both)
    }
}

impl fmt::Display for RemoteBind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RemoteBind {
    type Err = RemoteError;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteConfig {
    /// Whether paired phones may connect.
    pub enabled: bool,
    /// Whether paired desktops may connect (separate switch; TLS-only).
    pub desktops_enabled: bool,
    pub bind: RemoteBind,
    pub port: u16,
    pub tls_cert_path: Option<String>,
    pub tls_key_path: Option<String>,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            desktops_enabled: false,
            bind: RemoteBind::Tailscale,
            port: DEFAULT_REMOTE_PORT,
            tls_cert_path: None,
            tls_key_path: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TailscaleStatus {
    pub installed: bool,
    pub hostname: Option<String>,
    pub cert_available: bool,
    pub error: Option<String>,
    pub cert_error: Option<String>,
    pub cert_timed_out: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteListenerInfo {
    pub listening: bool,
    pub secure: bool,
    pub urls: Vec<String>,
    pub tailscale: Option<TailscaleStatus>,
}

/// Validate a non-zero listener port.
pub fn validate_port(port: u16) -> Result<u16> {
    if port == 0 {
        return Err(RemoteError::InvalidInput(
            "remote port must be between 1 and 65535".into(),
        ));
    }
    Ok(port)
}

/// Whether the remote listener needs to run at all (either phones or desktops enabled).
pub fn remote_listening(config: &RemoteConfig) -> bool {
    config.enabled || config.desktops_enabled
}

/// Whether a listener bound with `bind` and observed Tailscale state speaks TLS.
pub fn is_secure(bind: RemoteBind, tailscale: Option<&TailscaleStatus>) -> bool {
    bind.allows_tls() && tailscale.is_some_and(|t| t.cert_available)
}

/// Load `RemoteConfig` from `remote_config`, falling back to defaults for missing or corrupt keys.
pub fn load_remote_config(db: &Db) -> Result<RemoteConfig> {
    let entries = db.read(|conn| {
        let mut stmt = conn.prepare("select key, value from remote_config")?;
        let mut rows = stmt.query(())?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
        }
        Ok(out)
    })?;

    let mut config = RemoteConfig::default();
    for (key, raw) in entries {
        match key.as_str() {
            "enabled" => {
                if let Ok(v) = serde_json::from_str::<bool>(&raw) {
                    config.enabled = v;
                }
            }
            "desktopsEnabled" => {
                if let Ok(v) = serde_json::from_str::<bool>(&raw) {
                    config.desktops_enabled = v;
                }
            }
            "bind" => {
                if let Ok(v) = serde_json::from_str::<String>(&raw) {
                    if let Ok(bind) = RemoteBind::parse(&v) {
                        config.bind = bind;
                    }
                }
            }
            "port" => {
                if let Ok(v) = serde_json::from_str::<u16>(&raw) {
                    if v > 0 {
                        config.port = v;
                    }
                }
            }
            "tlsCertPath" => {
                if let Ok(v) = serde_json::from_str::<Option<String>>(&raw) {
                    config.tls_cert_path = v;
                }
            }
            "tlsKeyPath" => {
                if let Ok(v) = serde_json::from_str::<Option<String>>(&raw) {
                    config.tls_key_path = v;
                }
            }
            _ => {}
        }
    }
    Ok(config)
}

/// Upsert a single key in `remote_config` and return the reloaded configuration.
pub fn set_remote_config_key<T: Serialize>(
    db: &Db,
    key: &str,
    value: &T,
    now_ms: i64,
) -> Result<RemoteConfig> {
    let serialized = serde_json::to_string(value)?;
    db.write(|tx| {
        tx.execute(
            "insert into remote_config (key, value, updated_at) values (?, ?, ?)
             on conflict(key) do update set value = excluded.value, updated_at = excluded.updated_at",
            (key, &serialized, now_ms),
        )?;
        Ok(())
    })?;
    load_remote_config(db)
}

pub fn set_enabled(db: &Db, enabled: bool, now_ms: i64) -> Result<RemoteConfig> {
    set_remote_config_key(db, "enabled", &enabled, now_ms)
}

pub fn set_desktops_enabled(db: &Db, enabled: bool, now_ms: i64) -> Result<RemoteConfig> {
    set_remote_config_key(db, "desktopsEnabled", &enabled, now_ms)
}

pub fn set_bind(
    db: &Db,
    bind: RemoteBind,
    port: Option<u16>,
    now_ms: i64,
) -> Result<RemoteConfig> {
    if let Some(p) = port {
        validate_port(p)?;
    }
    let bind_json = serde_json::to_string(&bind)?;
    let port_json = match port {
        Some(p) => Some(serde_json::to_string(&p)?),
        None => None,
    };
    db.write(|tx| {
        tx.execute(
            "insert into remote_config (key, value, updated_at) values ('bind', ?, ?)
             on conflict(key) do update set value = excluded.value, updated_at = excluded.updated_at",
            (&bind_json, now_ms),
        )?;
        if let Some(ref pj) = port_json {
            tx.execute(
                "insert into remote_config (key, value, updated_at) values ('port', ?, ?)
                 on conflict(key) do update set value = excluded.value, updated_at = excluded.updated_at",
                (pj, now_ms),
            )?;
        }
        Ok(())
    })?;
    load_remote_config(db)
}

/// Return the set of project IDs exposed to paired phones.
pub fn remote_projects(db: &Db) -> Result<HashSet<String>> {
    let set = db.read(|conn| {
        let mut stmt = conn.prepare("select project_id from remote_projects where enabled = 1")?;
        let mut rows = stmt.query(())?;
        let mut out = HashSet::new();
        while let Some(row) = rows.next()? {
            out.insert(row.get::<_, String>(0)?);
        }
        Ok(out)
    })?;
    Ok(set)
}

/// Enable or disable remote exposure for a single project.
pub fn set_remote_project(db: &Db, project_id: &str, enabled: bool, now_ms: i64) -> Result<()> {
    let flag: i64 = if enabled { 1 } else { 0 };
    db.write(|tx| {
        tx.execute(
            "insert into remote_projects (project_id, enabled, updated_at) values (?, ?, ?)
             on conflict(project_id) do update set enabled = excluded.enabled, updated_at = excluded.updated_at",
            (project_id, flag, now_ms),
        )?;
        Ok(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_mode_validation() {
        assert_eq!(RemoteBind::parse("loopback").unwrap(), RemoteBind::Loopback);
        assert_eq!(RemoteBind::parse("lan").unwrap(), RemoteBind::Lan);
        assert_eq!(RemoteBind::parse("tailscale").unwrap(), RemoteBind::Tailscale);
        assert_eq!(RemoteBind::parse("BOTH").unwrap(), RemoteBind::Both);
        assert!(RemoteBind::parse("0.0.0.0").is_err());
        assert!(RemoteBind::parse("").is_err());
        assert!(validate_port(0).is_err());
        assert_eq!(validate_port(8787).unwrap(), 8787);
        assert!(!RemoteBind::Lan.allows_tls());
        assert!(!RemoteBind::Loopback.allows_tls());
        assert!(RemoteBind::Tailscale.allows_tls());
        assert!(RemoteBind::Both.allows_tls());
    }
}
