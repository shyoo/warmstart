//! `remote.*` state manager coordinating config, project scoping, device registry,
//! pairing codes, and listener status/recheck hooks.
//!
//! Ported from `src/daemon/api/remote.ts`.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use warmstart_db::Db;

use crate::config::{
    load_remote_config, remote_projects, set_bind, set_desktops_enabled, set_enabled,
    set_remote_project, RemoteBind, RemoteConfig, RemoteListenerInfo, TailscaleStatus,
};
use crate::devices::{list_remote_devices, revoke_device, MintedDevice, RemoteDevice, RemoteDeviceKind};
use crate::pairing::{desktop_pairing_link, pairing_url, PairingStore};
use crate::{Result, RemoteError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteProjectStatus {
    pub id: String,
    pub name: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteStatus {
    /// Paired phones may connect.
    pub enabled: bool,
    /// Paired desktops may connect.
    pub desktops_enabled: bool,
    pub bind: RemoteBind,
    pub port: u16,
    pub listening: bool,
    pub secure: bool,
    pub urls: Vec<String>,
    pub tailscale: Option<TailscaleStatus>,
    pub projects: Vec<RemoteProjectStatus>,
    pub devices: Vec<RemoteDevice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingCodeResponse {
    pub code: String,
    pub expires_at: i64,
    pub kind: RemoteDeviceKind,
    pub url: String,
}

/// Optional callback invoked by [`RemoteStateManager::recheck`] to re-probe Tailscale / listener state.
pub type RecheckHook = Arc<dyn Fn(&RemoteConfig) -> RemoteListenerInfo + Send + Sync>;

/// Coordinates all `remote.*` administrative operations against SQLite and live listener state.
pub struct RemoteStateManager {
    db: Arc<Db>,
    pairing: PairingStore,
    listener_info: Mutex<RemoteListenerInfo>,
    recheck_hook: Mutex<Option<RecheckHook>>,
}

impl RemoteStateManager {
    pub fn new(db: Arc<Db>) -> Self {
        Self {
            db,
            pairing: PairingStore::new(),
            listener_info: Mutex::new(RemoteListenerInfo::default()),
            recheck_hook: Mutex::new(None),
        }
    }

    pub fn with_pairing_ttl(db: Arc<Db>, ttl_ms: i64) -> Self {
        Self {
            db,
            pairing: PairingStore::with_ttl(ttl_ms),
            listener_info: Mutex::new(RemoteListenerInfo::default()),
            recheck_hook: Mutex::new(None),
        }
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    pub fn config(&self) -> Result<RemoteConfig> {
        load_remote_config(&self.db)
    }

    pub fn set_listener_info(&self, info: RemoteListenerInfo) {
        let mut guard = match self.listener_info.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = info;
    }

    pub fn listener_info(&self) -> RemoteListenerInfo {
        let guard = match self.listener_info.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clone()
    }

    pub fn set_recheck_hook(&self, hook: RecheckHook) {
        let mut guard = match self.recheck_hook.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = Some(hook);
    }

    /// Snapshot matching `remote.status` in `src/daemon/api/remote.ts`.
    pub fn status(&self) -> Result<RemoteStatus> {
        let config = load_remote_config(&self.db)?;
        let info = self.listener_info();
        let enabled_projects = remote_projects(&self.db)?;
        let project_rows = self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "select id, name from projects
                  where deleted_at is null and archived_at is null
                  order by sort_order asc, created_at asc",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
            }
            Ok(out)
        })?;
        let projects = project_rows
            .into_iter()
            .map(|(id, name)| RemoteProjectStatus {
                enabled: enabled_projects.contains(&id),
                id,
                name,
            })
            .collect();
        let devices = list_remote_devices(&self.db)?;

        Ok(RemoteStatus {
            enabled: config.enabled,
            desktops_enabled: config.desktops_enabled,
            bind: config.bind,
            port: config.port,
            listening: info.listening,
            secure: info.secure,
            urls: info.urls,
            tailscale: info.tailscale,
            projects,
            devices,
        })
    }

    /// `remote.setEnabled`
    pub fn set_enabled(&self, enabled: bool, now_ms: i64) -> Result<RemoteStatus> {
        set_enabled(&self.db, enabled, now_ms)?;
        self.status()
    }

    /// `remote.setDesktopsEnabled`
    pub fn set_desktops_enabled(&self, enabled: bool, now_ms: i64) -> Result<RemoteStatus> {
        set_desktops_enabled(&self.db, enabled, now_ms)?;
        self.status()
    }

    /// `remote.setBind`
    pub fn set_bind(&self, bind: RemoteBind, port: Option<u16>, now_ms: i64) -> Result<RemoteStatus> {
        set_bind(&self.db, bind, port, now_ms)?;
        self.status()
    }

    /// `remote.setProject`
    pub fn set_project(&self, project_id: &str, enabled: bool, now_ms: i64) -> Result<RemoteStatus> {
        if self.db.get_project(project_id)?.is_none() {
            return Err(RemoteError::NotFound(format!("project {project_id}")));
        }
        set_remote_project(&self.db, project_id, enabled, now_ms)?;
        self.status()
    }

    /// `remote.pairingCode`
    ///
    /// Desktop codes are refused unless `desktopsEnabled` is on AND a TLS (`https://`) URL is live.
    pub fn pairing_code(&self, kind: RemoteDeviceKind, now_ms: i64) -> Result<PairingCodeResponse> {
        let current = self.status()?;
        if kind == RemoteDeviceKind::Desktop {
            if !current.desktops_enabled {
                return Err(RemoteError::Forbidden(
                    "Turn on Allow paired desktops first.".into(),
                ));
            }
            let secure_url = if current.secure {
                current.urls.iter().find(|u| u.starts_with("https://"))
            } else {
                None
            };
            let Some(origin) = secure_url else {
                return Err(RemoteError::Forbidden(
                    "A desktop pairs over the Tailscale HTTPS address, and this computer has none yet."
                        .into(),
                ));
            };
            let issued = self.pairing.issue(now_ms, RemoteDeviceKind::Desktop);
            return Ok(PairingCodeResponse {
                url: desktop_pairing_link(origin, &issued.code),
                code: issued.code,
                expires_at: issued.expires_at,
                kind: issued.kind,
            });
        }

        let issued = self.pairing.issue(now_ms, RemoteDeviceKind::Phone);
        let fallback_base = format!("http://localhost:{}", current.port);
        let base = current
            .urls
            .first()
            .map(String::as_str)
            .unwrap_or(&fallback_base);
        Ok(PairingCodeResponse {
            url: pairing_url(base, &issued.code),
            code: issued.code,
            expires_at: issued.expires_at,
            kind: issued.kind,
        })
    }

    /// `remote.revokeDevice` — deletes the device row (including token hash) and its push subscriptions.
    pub fn revoke_device(&self, id: &str) -> Result<bool> {
        revoke_device(&self.db, id)
    }

    /// `remote.recheck` — runs the installed probe hook (if any) and returns refreshed status.
    pub fn recheck(&self) -> Result<RemoteStatus> {
        let config = load_remote_config(&self.db)?;
        let hook = {
            let guard = match self.recheck_hook.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.clone()
        };
        if let Some(f) = hook {
            let next_info = f(&config);
            self.set_listener_info(next_info);
        }
        self.status()
    }

    /// Redeem a live pairing code into a newly minted device credential.
    pub fn redeem_pairing_code(
        &self,
        code: &str,
        label: &str,
        address: &str,
        now_ms: i64,
        kind: RemoteDeviceKind,
    ) -> Result<Option<MintedDevice>> {
        self.pairing
            .redeem(&self.db, code, label, address, now_ms, kind)
    }
}
