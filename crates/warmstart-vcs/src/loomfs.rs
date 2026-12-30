//! Opt-in LoomFS workspace-pool backend (Mode A pool root and Mode B per-slot `<slot>/ws`).
//!
//! Zero new FFI, WinFsp, or LoomFS crate dependencies — shells out to `loomfs-cli --json`
//! and parses its `{"version": 1, "ok": bool, "payload": ..., "error": ...}` envelopes.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use warmstart_os::fspath::{normalize_lexical_path, same_path};
use warmstart_os::{hide_window, spawn_env, which};

use crate::{git, Result, VcsError};

/// LoomFS integration mode configured under `workspaces.loomfs.mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoomFsMode {
    /// Mode A: single LoomFS mount at `workspaces.root` with isolated `ws1..wsN/<dir>` passthrough rules.
    #[default]
    Pool,
    /// Mode B: per-slot `<pool_dir>/ws<N>` container mount with `<slot>/ws` Git zero-checkout.
    Slot,
}

impl LoomFsMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pool => "pool",
            Self::Slot => "slot",
        }
    }
}

fn default_passthrough_dirs() -> Vec<String> {
    vec!["target".to_string()]
}

/// Optional `workspaces.loomfs` configuration block from `.warmstart/project.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoomFsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub mode: LoomFsMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default = "default_passthrough_dirs")]
    pub passthrough_dirs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readonly_globs: Vec<String>,
    #[serde(default)]
    pub fsmonitor: bool,
}

impl Default for LoomFsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: LoomFsMode::Pool,
            cli_path: None,
            endpoint: None,
            passthrough_dirs: default_passthrough_dirs(),
            readonly_globs: Vec::new(),
            fsmonitor: false,
        }
    }
}

impl LoomFsConfig {
    /// Parse `config["workspaces"]["loomfs"]` if present.
    pub fn from_project_config(config: &Value) -> Option<Self> {
        let raw = config.get("workspaces")?.get("loomfs")?;
        if raw.is_null() {
            return None;
        }
        serde_json::from_value(raw.clone()).ok()
    }

    /// Return the configured `LoomFsConfig` when `workspaces.loomfs.enabled == true`.
    pub fn enabled_from_project_config(config: &Value) -> Option<Self> {
        Self::from_project_config(config).filter(|c| c.enabled)
    }

    /// Validate and normalize fields before persisting or invoking `loomfs-cli`.
    pub fn validate(&self) -> Result<Self> {
        let cli_path = normalize_opt_str(self.cli_path.as_deref());
        let endpoint = normalize_opt_str(self.endpoint.as_deref());

        let mut passthrough_dirs = Vec::with_capacity(self.passthrough_dirs.len());
        for raw in &self.passthrough_dirs {
            let norm = normalize_relative_dir(raw)?;
            if !passthrough_dirs.iter().any(|existing| existing == &norm) {
                passthrough_dirs.push(norm);
            }
        }
        if passthrough_dirs.is_empty() {
            passthrough_dirs = default_passthrough_dirs();
        }

        let mut readonly_globs = Vec::with_capacity(self.readonly_globs.len());
        for raw in &self.readonly_globs {
            let trimmed = raw.trim().replace('\\', "/");
            if !trimmed.is_empty() && !readonly_globs.iter().any(|existing| existing == &trimmed) {
                readonly_globs.push(trimmed);
            }
        }

        Ok(Self {
            enabled: self.enabled,
            mode: self.mode,
            cli_path,
            endpoint,
            passthrough_dirs,
            readonly_globs,
            fsmonitor: self.fsmonitor,
        })
    }

    /// Workspace pool subdirectory inside each slot (`Some("ws")` in Mode B, `None` in Mode A).
    pub fn slot_subdir(&self) -> Option<&'static str> {
        match self.mode {
            LoomFsMode::Pool => None,
            LoomFsMode::Slot => Some("ws"),
        }
    }
}

/// Parse and validate a `workspaces.loomfs` JSON value (`Value::Null` or `enabled: false` returns `Ok(None)`).
pub fn parse_and_validate_loomfs_value(raw: &Value) -> Result<Option<LoomFsConfig>> {
    if raw.is_null() {
        return Ok(None);
    }
    let obj = raw
        .as_object()
        .ok_or_else(|| VcsError::Message("loomfs must be an object or null".into()))?;

    if let Some(enabled) = obj.get("enabled") {
        if !enabled.is_boolean() {
            return Err(VcsError::Message("loomfs.enabled must be a boolean".into()));
        }
    }
    let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(false);

    let mode = match obj.get("mode") {
        None | Some(Value::Null) => LoomFsMode::Pool,
        Some(Value::String(s)) => match s.trim() {
            "pool" => LoomFsMode::Pool,
            "slot" => LoomFsMode::Slot,
            other => {
                return Err(VcsError::Message(format!(
                    "loomfs.mode must be 'pool' or 'slot', got '{other}'"
                )));
            }
        },
        Some(_) => {
            return Err(VcsError::Message(
                "loomfs.mode must be 'pool' or 'slot'".into(),
            ));
        }
    };

    let cli_path = match obj.get("cliPath") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(VcsError::Message(
                "loomfs.cliPath must be a string or null".into(),
            ));
        }
    };

    let endpoint = match obj.get("endpoint") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(VcsError::Message(
                "loomfs.endpoint must be a string or null".into(),
            ));
        }
    };

    let passthrough_dirs = match obj.get("passthroughDirs") {
        None | Some(Value::Null) => default_passthrough_dirs(),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    VcsError::Message("loomfs.passthroughDirs must contain only strings".into())
                })?;
                out.push(s.to_string());
            }
            out
        }
        Some(_) => {
            return Err(VcsError::Message(
                "loomfs.passthroughDirs must be an array of strings".into(),
            ));
        }
    };

    let readonly_globs = match obj.get("readonlyGlobs") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    VcsError::Message("loomfs.readonlyGlobs must contain only strings".into())
                })?;
                out.push(s.to_string());
            }
            out
        }
        Some(_) => {
            return Err(VcsError::Message(
                "loomfs.readonlyGlobs must be an array of strings".into(),
            ));
        }
    };

    let fsmonitor = match obj.get("fsmonitor") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(VcsError::Message(
                "loomfs.fsmonitor must be a boolean".into(),
            ));
        }
    };

    let cfg = LoomFsConfig {
        enabled,
        mode,
        cli_path,
        endpoint,
        passthrough_dirs,
        readonly_globs,
        fsmonitor,
    }
    .validate()?;

    if !cfg.enabled {
        Ok(None)
    } else {
        Ok(Some(cfg))
    }
}

/// Parsed summary of `loomfs-cli doctor --json`.
#[derive(Debug, Clone)]
pub struct LoomFsDoctor {
    pub mount_mode: Option<String>,
    pub active_mounts: Option<u64>,
    pub raw: Value,
}

/// Parsed workspace record returned by `loomfs-cli workspace list|create --json`.
#[derive(Debug, Clone)]
pub struct LoomFsWorkspace {
    pub workspace_id: String,
    pub name: Option<String>,
    pub mounted: bool,
    pub mount_state: String,
    pub mount_path: Option<PathBuf>,
}

/// Options passed to `loomfs-cli workspace mount`.
#[derive(Debug, Clone, Default)]
pub struct LoomFsMountOptions {
    pub bootstrap_empty: bool,
    pub passthrough_dirs: Vec<String>,
    pub readonly_globs: Vec<String>,
    pub owner_pid: Option<u32>,
    pub max_bytes: Option<u64>,
    pub max_files: Option<u64>,
}

/// Wrapper around `loomfs-cli [--endpoint ...] ... --json`.
#[derive(Debug, Clone)]
pub struct LoomFsClient {
    binary: PathBuf,
    endpoint: Option<String>,
}

impl LoomFsClient {
    /// Resolve `loomfs-cli` and IPC endpoint from `cfg`, environment (`LOOMFS_CLI`, `LOOMFS_ENDPOINT`),
    /// or `PATH`.
    pub fn from_config(cfg: &LoomFsConfig) -> Result<Self> {
        let binary = resolve_cli_binary(cfg.cli_path.as_deref())?;
        let endpoint = normalize_opt_str(cfg.endpoint.as_deref())
            .or_else(|| normalize_opt_str(std::env::var("LOOMFS_ENDPOINT").ok().as_deref()));
        Ok(Self { binary, endpoint })
    }

    /// Construct a client targeting an explicit binary path and optional IPC endpoint (useful for tests).
    pub fn from_binary(binary: PathBuf, endpoint: Option<String>) -> Self {
        Self {
            binary,
            endpoint: normalize_opt_str(endpoint.as_deref()),
        }
    }

    pub fn binary(&self) -> &Path {
        &self.binary
    }

    pub fn endpoint(&self) -> Option<&str> {
        self.endpoint.as_deref()
    }

    /// Execute `loomfs-cli [--endpoint <ep>] <args...> --json` and return the envelope `payload`.
    pub fn run_json(&self, args: &[String]) -> Result<Value> {
        let mut cmd = Command::new(&self.binary);
        if let Some(ep) = &self.endpoint {
            cmd.args(["--endpoint", ep]);
        }
        cmd.args(args);
        cmd.arg("--json");
        cmd.env_clear()
            .envs(spawn_env())
            .stdin(Stdio::null());
        hide_window(&mut cmd);

        let output = cmd.output().map_err(|e| {
            VcsError::Message(format!(
                "failed to execute loomfs-cli '{}': {e}",
                self.binary.display()
            ))
        })?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let raw = if stdout.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };

        if raw.is_empty() {
            return Err(VcsError::Message(format!(
                "loomfs-cli {} returned empty output (status {})",
                args.join(" "),
                output.status
            )));
        }

        match parse_envelope(raw) {
            Ok(payload) if output.status.success() => Ok(payload),
            Ok(_) => Err(VcsError::Message(format!(
                "loomfs-cli {} exited with {}",
                args.join(" "),
                output.status
            ))),
            Err(err) => Err(err),
        }
    }

    pub fn doctor(&self) -> Result<LoomFsDoctor> {
        let raw = self.run_json(&["doctor".to_string()])?;
        let mount_mode = raw
            .get("mount_mode")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let active_mounts = raw
            .get("counts")
            .and_then(|c| c.get("active_mounts"))
            .and_then(Value::as_u64);
        Ok(LoomFsDoctor {
            mount_mode,
            active_mounts,
            raw,
        })
    }

    pub fn list_workspaces(&self) -> Result<Vec<LoomFsWorkspace>> {
        let payload = self.run_json(&["workspace".to_string(), "list".to_string()])?;
        let mut out = Vec::new();
        if let Some(arr) = payload.get("workspaces").and_then(Value::as_array) {
            for item in arr {
                if let Ok(ws) = parse_workspace(item) {
                    out.push(ws);
                }
            }
        }
        Ok(out)
    }

    pub fn create_workspace(&self, name: &str) -> Result<LoomFsWorkspace> {
        let payload = self.run_json(&[
            "workspace".to_string(),
            "create".to_string(),
            "--name".to_string(),
            name.to_string(),
        ])?;
        parse_workspace(&payload)
    }

    pub fn mount_workspace(
        &self,
        workspace_id: &str,
        mount_path: &Path,
        opts: &LoomFsMountOptions,
    ) -> Result<Value> {
        let normalized_mount_path = normalize_lexical_path(mount_path);
        let mut args = vec![
            "workspace".to_string(),
            "mount".to_string(),
            workspace_id.to_string(),
            normalized_mount_path.to_string_lossy().into_owned(),
        ];
        if opts.bootstrap_empty {
            args.push("--bootstrap-empty".to_string());
        }
        for dir in &opts.passthrough_dirs {
            args.push("--passthrough-dir".to_string());
            args.push(dir.clone());
        }
        for glob in &opts.readonly_globs {
            args.push("--readonly-glob".to_string());
            args.push(glob.clone());
        }
        if let Some(pid) = opts.owner_pid {
            args.push("--owner-pid".to_string());
            args.push(pid.to_string());
        }
        if let Some(mb) = opts.max_bytes {
            args.push("--max-bytes".to_string());
            args.push(mb.to_string());
        }
        if let Some(mf) = opts.max_files {
            args.push("--max-files".to_string());
            args.push(mf.to_string());
        }
        self.run_json(&args)
    }

    pub fn list_snapshots(&self) -> Result<Vec<String>> {
        let payload = self.run_json(&["snapshot".to_string(), "list".to_string()])?;
        let mut names = Vec::new();
        if let Some(arr) = payload.get("snapshots").and_then(Value::as_array) {
            for item in arr {
                if let Some(id) = item.get("id").and_then(Value::as_str) {
                    names.push(id.to_string());
                }
                if let Some(name) = item.get("name").and_then(Value::as_str) {
                    names.push(name.to_string());
                }
            }
        }
        Ok(names)
    }

    pub fn create_snapshot(
        &self,
        source_dir: &Path,
        name: &str,
        excludes: &[String],
    ) -> Result<Value> {
        let mut args = vec![
            "snapshot".to_string(),
            "create".to_string(),
            source_dir.to_string_lossy().into_owned(),
            "--name".to_string(),
            name.to_string(),
        ];
        for ex in excludes {
            args.push("--exclude".to_string());
            args.push(ex.clone());
        }
        self.run_json(&args)
    }

    pub fn attach_snapshot(
        &self,
        workspace_id_or_name: &str,
        snapshot_id: &str,
        subdir: Option<&str>,
    ) -> Result<Value> {
        let mut args = vec![
            "workspace".to_string(),
            "attach-snapshot".to_string(),
            workspace_id_or_name.to_string(),
            snapshot_id.to_string(),
        ];
        if let Some(sub) = subdir.filter(|s| !s.trim().is_empty()) {
            args.push("--subdir".to_string());
            args.push(sub.to_string());
        }
        self.run_json(&args)
    }

    pub fn reset_workspace(&self, workspace_id_or_name: &str, scope: &str) -> Result<Value> {
        self.run_json(&[
            "workspace".to_string(),
            "reset".to_string(),
            workspace_id_or_name.to_string(),
            "--scope".to_string(),
            scope.to_string(),
        ])
    }

    pub fn unmount_workspace(&self, workspace_id_or_name: &str) -> Result<Value> {
        self.run_json(&[
            "workspace".to_string(),
            "unmount".to_string(),
            workspace_id_or_name.to_string(),
        ])
    }

    pub fn stats(&self, workspace_id_or_name: Option<&str>) -> Result<Value> {
        let mut args = vec!["stats".to_string()];
        if let Some(ws) = workspace_id_or_name.filter(|s| !s.trim().is_empty()) {
            args.push(ws.to_string());
        }
        self.run_json(&args)
    }

    /// Build the direct zero-wrapper `core.fsmonitor` v2 command string for Git inside `<slot>/ws`.
    pub fn fsmonitor_command(&self, workspace_id_or_name: &str, prefix: &str) -> String {
        let posix_cli = self.binary.to_string_lossy().replace('\\', "/");
        let cli_q = posix_single_quote(&posix_cli);
        let mut cmd = cli_q;
        if let Some(ep) = self.endpoint.as_deref() {
            cmd.push_str(" --endpoint ");
            cmd.push_str(&posix_single_quote(ep));
        }
        cmd.push_str(&format!(" fsmonitor {workspace_id_or_name} --prefix {prefix}"));
        cmd
    }
}

/// Parse a `loomfs-cli --json` response envelope:
/// `{"version": 1, "ok": bool, "payload": ..., "error": ...}`.
pub fn parse_envelope(raw: &str) -> Result<Value> {
    let val: Value = serde_json::from_str(raw).map_err(|e| {
        VcsError::Message(format!("invalid JSON from loomfs-cli: {e} (raw: {raw})"))
    })?;
    let obj = val
        .as_object()
        .ok_or_else(|| VcsError::Message("loomfs-cli JSON response must be an object".into()))?;
    let version = obj.get("version").and_then(Value::as_u64);
    if version != Some(1) {
        return Err(VcsError::Message(format!(
            "unsupported loomfs-cli JSON envelope version: {version:?}"
        )));
    }
    let ok = obj
        .get("ok")
        .and_then(Value::as_bool)
        .ok_or_else(|| VcsError::Message("loomfs-cli JSON envelope missing boolean 'ok'".into()))?;
    if ok {
        Ok(obj.get("payload").cloned().unwrap_or(Value::Null))
    } else {
        let err_val = obj.get("error").unwrap_or(&Value::Null);
        let code = err_val
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("error");
        let message = err_val
            .get("message")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| err_val.to_string());
        Err(VcsError::Message(format!("loomfs-cli [{code}]: {message}")))
    }
}

/// Reject an existing unmounted directory, file, or symlink/reparse point without modifying it.
pub fn ensure_mount_target_absent(target: &Path, label: &str) -> Result<()> {
    match fs::symlink_metadata(target) {
        Ok(_) => Err(VcsError::Message(format!(
            "{label} '{}' already exists as an unmounted path; refusing to overwrite or delete it",
            target.display()
        ))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Validate `doctor.mount_mode` for Warmstart (`WorktreePool::require_member` calls `fs::canonicalize`,
/// which fails on Windows `user-directory` mounts).
pub fn validate_doctor_mount_mode(mount_mode: Option<&str>, is_windows: bool) -> Result<()> {
    if is_windows && mount_mode == Some("user-directory") {
        return Err(VcsError::Message(
            "LoomFS daemon mount_mode is 'user-directory'. Warmstart requires 'mountmgr-helper' or elevated 'mountmgr' mode on Windows because WorktreePool::require_member calls std::fs::canonicalize.".into(),
        ));
    }
    Ok(())
}

/// Ensure a Mode A LoomFS pool mount is ready at `pool_dir` with isolated `ws1..wsN/<dir>` passthrough rules.
///
/// - Checks `doctor --json` (rejects `user-directory` on Windows).
/// - Reuses an already-ready mount at `pool_dir`.
/// - Fails closed if `pool_dir` already exists as an unmounted path (never deletes user files).
/// - Otherwise creates/mounts the workspace with `--bootstrap-empty` and passthrough/readonly rules.
pub fn ensure_pool_mount(
    client: &LoomFsClient,
    workspace_name: &str,
    pool_dir: &Path,
    pool_size: usize,
    cfg: &LoomFsConfig,
) -> Result<LoomFsWorkspace> {
    let cfg = cfg.validate()?;
    let pool_dir = normalize_lexical_path(pool_dir);
    let pool_dir = pool_dir.as_path();
    let doctor = client.doctor()?;
    validate_doctor_mount_mode(doctor.mount_mode.as_deref(), cfg!(windows))?;

    let existing = client.list_workspaces()?;
    if let Some(ws) = existing.iter().find(|ws| {
        ws.mount_path
            .as_deref()
            .is_some_and(|p| same_path(p, pool_dir))
    }) {
        if ws.mounted {
            return Ok(ws.clone());
        }
        return Err(VcsError::Message(format!(
            "LoomFS workspace '{}' is registered at '{}' in state '{}'; recover or unmount it first",
            ws.workspace_id,
            pool_dir.display(),
            ws.mount_state
        )));
    }

    let named = existing
        .iter()
        .find(|ws| ws.name.as_deref() == Some(workspace_name) || ws.workspace_id == workspace_name);
    if let Some(ws) = named {
        if ws.mounted {
            if let Some(mp) = ws.mount_path.as_deref() {
                if same_path(mp, pool_dir) {
                    return Ok(ws.clone());
                }
                return Err(VcsError::Message(format!(
                    "LoomFS workspace '{}' is already mounted at '{}', not '{}'",
                    workspace_name,
                    mp.display(),
                    pool_dir.display()
                )));
            }
        }
    }

    ensure_mount_target_absent(pool_dir, "LoomFS pool mount path")?;
    if let Some(parent) = pool_dir.parent() {
        fs::create_dir_all(parent)?;
    }

    let ws = match named {
        Some(existing_ws) => existing_ws.clone(),
        None => client.create_workspace(workspace_name)?,
    };

    let mut passthrough_dirs = Vec::with_capacity(pool_size.saturating_mul(cfg.passthrough_dirs.len()));
    for i in 1..=pool_size {
        for dir in &cfg.passthrough_dirs {
            passthrough_dirs.push(format!("ws{i}/{dir}"));
        }
    }

    client.mount_workspace(
        &ws.workspace_id,
        pool_dir,
        &LoomFsMountOptions {
            bootstrap_empty: true,
            passthrough_dirs,
            readonly_globs: cfg.readonly_globs.clone(),
            owner_pid: Some(std::process::id()),
            ..Default::default()
        },
    )?;

    Ok(LoomFsWorkspace {
        workspace_id: ws.workspace_id,
        name: ws.name,
        mounted: true,
        mount_state: "ready".to_string(),
        mount_path: Some(pool_dir.to_path_buf()),
    })
}

/// Mode B helper: ensure a per-slot container mount is ready at `slot_dir` with `ws/<dir>` passthrough
/// and protected `ws/.git/config` + `ws/.githooks/**` readonly globs.
pub fn ensure_slot_mount(
    client: &LoomFsClient,
    slot_name: &str,
    slot_dir: &Path,
    cfg: &LoomFsConfig,
) -> Result<LoomFsWorkspace> {
    let cfg = cfg.validate()?;
    let slot_dir = normalize_lexical_path(slot_dir);
    let slot_dir = slot_dir.as_path();
    let doctor = client.doctor()?;
    validate_doctor_mount_mode(doctor.mount_mode.as_deref(), cfg!(windows))?;

    let existing = client.list_workspaces()?;
    if let Some(ws) = existing.iter().find(|ws| {
        ws.mount_path
            .as_deref()
            .is_some_and(|p| same_path(p, slot_dir))
    }) {
        if ws.mounted {
            return Ok(ws.clone());
        }
        return Err(VcsError::Message(format!(
            "LoomFS slot workspace '{}' is registered at '{}' in state '{}'; recover or unmount it first",
            ws.workspace_id,
            slot_dir.display(),
            ws.mount_state
        )));
    }

    let named = existing
        .iter()
        .find(|ws| ws.name.as_deref() == Some(slot_name) || ws.workspace_id == slot_name);
    if let Some(ws) = named {
        if ws.mounted {
            if let Some(mp) = ws.mount_path.as_deref() {
                if same_path(mp, slot_dir) {
                    return Ok(ws.clone());
                }
                return Err(VcsError::Message(format!(
                    "LoomFS slot workspace '{}' is already mounted at '{}', not '{}'",
                    slot_name,
                    mp.display(),
                    slot_dir.display()
                )));
            }
        }
    }

    ensure_mount_target_absent(slot_dir, "LoomFS slot mount path")?;
    if let Some(parent) = slot_dir.parent() {
        fs::create_dir_all(parent)?;
    }

    let ws = match named {
        Some(existing_ws) => existing_ws.clone(),
        None => client.create_workspace(slot_name)?,
    };

    let passthrough_dirs: Vec<String> = cfg
        .passthrough_dirs
        .iter()
        .map(|d| format!("ws/{d}"))
        .collect();

    let mut readonly_globs = vec![
        "ws/.git/config".to_string(),
        "ws/.githooks/**".to_string(),
    ];
    for g in &cfg.readonly_globs {
        if !readonly_globs.iter().any(|existing| existing == g) {
            readonly_globs.push(g.clone());
        }
    }

    client.mount_workspace(
        &ws.workspace_id,
        slot_dir,
        &LoomFsMountOptions {
            bootstrap_empty: true,
            passthrough_dirs,
            readonly_globs,
            owner_pid: Some(std::process::id()),
            ..Default::default()
        },
    )?;

    Ok(LoomFsWorkspace {
        workspace_id: ws.workspace_id,
        name: ws.name,
        mounted: true,
        mount_state: "ready".to_string(),
        mount_path: Some(slot_dir.to_path_buf()),
    })
}

/// Mode B helper: attach a base snapshot under `subdir` (e.g. `Some("ws")`).
pub fn attach_base_snapshot(
    client: &LoomFsClient,
    slot_name: &str,
    snapshot_name: &str,
    subdir: Option<&str>,
) -> Result<Value> {
    client.attach_snapshot(slot_name, snapshot_name, subdir)
}

/// Mode B helper: ensure a base snapshot exists for `rev` in `repo_root` and return its name.
pub fn ensure_base_snapshot(
    client: &LoomFsClient,
    repo_root: &Path,
    rev: &str,
) -> Result<String> {
    let short_sha_bytes = git(repo_root, &["rev-parse", "--short", rev])?;
    let short_sha = String::from_utf8_lossy(&short_sha_bytes).trim().to_string();
    let snap_name = format!("base-{short_sha}");
    if client.list_snapshots()?.iter().any(|s| s == &snap_name) {
        return Ok(snap_name);
    }
    let excludes = vec![
        ".git".to_string(),
        ".jj".to_string(),
        "target".to_string(),
        "node_modules".to_string(),
    ];
    client.create_snapshot(repo_root, &snap_name, &excludes)?;
    Ok(snap_name)
}

/// Mode B helper: reset a mounted slot workspace (`--scope workspace` by default) and refresh Git's index.
pub fn recycle_slot(
    client: &LoomFsClient,
    slot_name: &str,
    slot_dir: Option<&Path>,
    scope: &str,
) -> Result<Value> {
    let res = client.reset_workspace(slot_name, scope)?;
    if let Some(dir) = slot_dir {
        let ws_path = dir.join("ws");
        if ws_path.join(".git").exists() {
            let _ = git(&ws_path, &["update-index", "--refresh"]);
        }
    }
    Ok(res)
}

/// Derive a deterministic Mode A LoomFS workspace name for a project.
pub fn pool_workspace_name(project_id: &str) -> String {
    let short: String = project_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(24)
        .collect();
    if short.is_empty() {
        "warmstart-pool".to_string()
    } else {
        format!("warmstart-pool-{short}")
    }
}

/// Derive a deterministic Mode B LoomFS workspace name for a project slot.
pub fn slot_workspace_name(project_id: &str, slot_index: usize) -> String {
    let short: String = project_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(20)
        .collect();
    if short.is_empty() {
        format!("warmstart-slot-ws{slot_index}")
    } else {
        format!("warmstart-{short}-ws{slot_index}")
    }
}

fn resolve_cli_binary(configured: Option<&str>) -> Result<PathBuf> {
    if let Some(explicit) = normalize_opt_str(configured) {
        let p = PathBuf::from(&explicit);
        if p.is_file() {
            return Ok(p);
        }
        return which(&explicit).ok_or_else(|| {
            VcsError::Message(format!("configured loomfs-cli '{explicit}' was not found"))
        });
    }
    if let Some(env_path) = normalize_opt_str(std::env::var("LOOMFS_CLI").ok().as_deref()) {
        let p = PathBuf::from(&env_path);
        if p.is_file() {
            return Ok(p);
        }
        return which(&env_path).ok_or_else(|| {
            VcsError::Message(format!("LOOMFS_CLI '{env_path}' was not found"))
        });
    }
    if cfg!(windows) {
        which("loomfs-cli.exe").or_else(|| which("loomfs-cli"))
    } else {
        which("loomfs-cli")
    }
    .ok_or_else(|| {
        VcsError::Message(
            "loomfs-cli executable not found (set workspaces.loomfs.cliPath, LOOMFS_CLI, or add loomfs-cli to PATH)".into(),
        )
    })
}

fn normalize_opt_str(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn normalize_relative_dir(raw: &str) -> Result<String> {
    let normalized = raw.trim().replace('\\', "/");
    let trimmed = normalized.trim_matches('/');
    if trimmed.is_empty() {
        return Err(VcsError::Message(
            "loomfs passthroughDir must not be empty".into(),
        ));
    }
    if normalized.starts_with('/') || Path::new(raw.trim()).is_absolute() {
        return Err(VcsError::Message(format!(
            "loomfs passthroughDir must be relative: '{raw}'"
        )));
    }
    for seg in trimmed.split('/') {
        if seg == ".." || seg == "." || seg.is_empty() {
            return Err(VcsError::Message(format!(
                "loomfs passthroughDir contains invalid segment: '{raw}'"
            )));
        }
    }
    Ok(trimmed.to_string())
}

fn parse_workspace(item: &Value) -> Result<LoomFsWorkspace> {
    let workspace_id = item
        .get("workspace_id")
        .and_then(Value::as_str)
        .ok_or_else(|| VcsError::Message("loomfs workspace entry missing 'workspace_id'".into()))?
        .to_string();
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let mount_state = item
        .get("mount_state")
        .and_then(Value::as_str)
        .unwrap_or("unmounted")
        .to_string();
    let mounted = item
        .get("mounted")
        .and_then(Value::as_bool)
        .unwrap_or(mount_state == "ready");
    let mount_path = item
        .get("mount_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    Ok(LoomFsWorkspace {
        workspace_id,
        name,
        mounted,
        mount_state,
        mount_path,
    })
}

fn posix_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_envelope_handles_ok_and_error() {
        let ok = parse_envelope(r#"{"version":1,"ok":true,"payload":{"mount_mode":"mountmgr-helper"}}"#)
            .expect("ok envelope");
        assert_eq!(ok["mount_mode"], "mountmgr-helper");

        let err = parse_envelope(
            r#"{"version":1,"ok":false,"error":{"code":"not_found","message":"missing workspace"}}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("not_found"));
        assert!(err.to_string().contains("missing workspace"));

        let bad_ver = parse_envelope(r#"{"version":2,"ok":true,"payload":{}}"#).unwrap_err();
        assert!(bad_ver.to_string().contains("version"));

        let bad_json = parse_envelope("not json").unwrap_err();
        assert!(bad_json.to_string().contains("invalid JSON"));
    }

    #[test]
    fn validate_loomfs_config_defaults_and_rejects_bad_paths() {
        let disabled = parse_and_validate_loomfs_value(&serde_json::json!({
            "enabled": false,
            "mode": "pool"
        }))
        .unwrap();
        assert!(disabled.is_none());

        let enabled = parse_and_validate_loomfs_value(&serde_json::json!({
            "enabled": true,
            "mode": "slot",
            "passthroughDirs": ["target\\", "target/debug/incremental"],
            "readonlyGlobs": [" ws/.git/config ", ""],
            "fsmonitor": true,
            "cliPath": "  C:\\bin\\loomfs-cli.exe  "
        }))
        .unwrap()
        .expect("enabled config");
        assert_eq!(enabled.mode, LoomFsMode::Slot);
        assert_eq!(enabled.passthrough_dirs, vec!["target", "target/debug/incremental"]);
        assert_eq!(enabled.readonly_globs, vec!["ws/.git/config"]);
        assert!(enabled.fsmonitor);
        assert_eq!(enabled.cli_path.as_deref(), Some("C:\\bin\\loomfs-cli.exe"));
        assert_eq!(enabled.slot_subdir(), Some("ws"));

        assert!(parse_and_validate_loomfs_value(&serde_json::json!({
            "enabled": true,
            "mode": "invalid"
        }))
        .is_err());
        assert!(parse_and_validate_loomfs_value(&serde_json::json!({
            "enabled": true,
            "passthroughDirs": ["../escape"]
        }))
        .is_err());
    }

    #[test]
    fn ensure_mount_target_absent_fails_closed_on_existing_dir_or_file() {
        let base = std::env::temp_dir().join(format!(
            "warmstart-loomfs-absent-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let missing = base.join("missing");
        assert!(ensure_mount_target_absent(&missing, "pool").is_ok());

        let dir = base.join("existing-dir");
        fs::create_dir_all(&dir).unwrap();
        let sentinel = dir.join("keep.txt");
        fs::write(&sentinel, b"important").unwrap();
        let err = ensure_mount_target_absent(&dir, "pool").unwrap_err();
        assert!(err.to_string().contains("unmounted path"));
        assert!(sentinel.is_file(), "existing files must never be deleted");

        let file = base.join("existing-file");
        fs::write(&file, b"data").unwrap();
        assert!(ensure_mount_target_absent(&file, "pool").is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn windows_rejects_user_directory_mount_mode() {
        assert!(validate_doctor_mount_mode(Some("user-directory"), true).is_err());
        assert!(validate_doctor_mount_mode(Some("mountmgr-helper"), true).is_ok());
        assert!(validate_doctor_mount_mode(Some("mountmgr"), true).is_ok());
        assert!(validate_doctor_mount_mode(Some("user-directory"), false).is_ok());
    }

    #[test]
    fn fsmonitor_command_quotes_spaces_and_backslashes() {
        let client = LoomFsClient::from_binary(
            PathBuf::from(r"C:\Program Files\LoomFS\loomfs-cli.exe"),
            Some(r"\\.\pipe\loomfs-daemon".to_string()),
        );
        let cmd = client.fsmonitor_command("slot-1", "ws");
        assert_eq!(
            cmd,
            "'C:/Program Files/LoomFS/loomfs-cli.exe' --endpoint '\\\\.\\pipe\\loomfs-daemon' fsmonitor slot-1 --prefix ws"
        );
    }

    fn write_fake_loomfs_cli(dir: &Path, log_path: &Path) -> PathBuf {
        #[cfg(windows)]
        {
            let script = dir.join("fake-loomfs-cli.cmd");
            let log = log_path.to_string_lossy();
            let body = format!(
                "@echo off\r\n\
                 if \"%~1\"==\"doctor\" (\r\n\
                   echo {{\"version\":1,\"ok\":true,\"payload\":{{\"mount_mode\":\"mountmgr-helper\",\"counts\":{{\"active_mounts\":0}}}}}}\r\n\
                   exit /b 0\r\n\
                 )\r\n\
                 if \"%~1\"==\"workspace\" if \"%~2\"==\"list\" (\r\n\
                   echo {{\"version\":1,\"ok\":true,\"payload\":{{\"workspaces\":[]}}}}\r\n\
                   exit /b 0\r\n\
                 )\r\n\
                 if \"%~1\"==\"workspace\" if \"%~2\"==\"create\" (\r\n\
                   echo {{\"version\":1,\"ok\":true,\"payload\":{{\"workspace_id\":\"ws-fake\",\"name\":\"%~4\",\"mounted\":false,\"mount_state\":\"unmounted\"}}}}\r\n\
                   exit /b 0\r\n\
                 )\r\n\
                 if \"%~1\"==\"workspace\" if \"%~2\"==\"mount\" (\r\n\
                   echo MOUNT_PATH=%~4>>\"{log}\"\r\n\
                   echo {{\"version\":1,\"ok\":true,\"payload\":{{\"workspace_id\":\"%~3\",\"mount_state\":\"ready\"}}}}\r\n\
                   exit /b 0\r\n\
                 )\r\n\
                 echo {{\"version\":1,\"ok\":false,\"error\":{{\"code\":\"unexpected\",\"message\":\"unexpected args\"}}}}\r\n\
                 exit /b 1\r\n"
            );
            fs::write(&script, body).unwrap();
            script
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = dir.join("fake-loomfs-cli");
            let log = log_path.to_string_lossy();
            let body = format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"doctor\" ]; then\n\
                   echo '{{\"version\":1,\"ok\":true,\"payload\":{{\"mount_mode\":\"mountmgr\",\"counts\":{{\"active_mounts\":0}}}}}}'\n\
                   exit 0\n\
                 fi\n\
                 if [ \"$1\" = \"workspace\" ] && [ \"$2\" = \"list\" ]; then\n\
                   echo '{{\"version\":1,\"ok\":true,\"payload\":{{\"workspaces\":[]}}}}'\n\
                   exit 0\n\
                 fi\n\
                 if [ \"$1\" = \"workspace\" ] && [ \"$2\" = \"create\" ]; then\n\
                   echo '{{\"version\":1,\"ok\":true,\"payload\":{{\"workspace_id\":\"ws-fake\",\"name\":\"pool\",\"mounted\":false,\"mount_state\":\"unmounted\"}}}}'\n\
                   exit 0\n\
                 fi\n\
                 if [ \"$1\" = \"workspace\" ] && [ \"$2\" = \"mount\" ]; then\n\
                   printf 'MOUNT_PATH=%s\\n' \"$4\" >> '{log}'\n\
                   echo '{{\"version\":1,\"ok\":true,\"payload\":{{\"workspace_id\":\"ws-fake\",\"mount_state\":\"ready\"}}}}'\n\
                   exit 0\n\
                 fi\n\
                 echo '{{\"version\":1,\"ok\":false,\"error\":{{\"code\":\"unexpected\",\"message\":\"unexpected args\"}}}}'\n\
                 exit 1\n"
            );
            fs::write(&script, body).unwrap();
            let mut perms = fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script, perms).unwrap();
            script
        }
    }

    #[test]
    fn mount_workspace_and_ensure_pool_mount_normalize_relative_paths() {
        let base = std::env::temp_dir().join(format!(
            "warmstart-loomfs-norm-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let project_root = base.join("warmstart");
        fs::create_dir_all(&project_root).unwrap();
        let log_path = base.join("args.log");
        let fake_cli = write_fake_loomfs_cli(&base, &log_path);
        let client = LoomFsClient::from_binary(fake_cli, None);

        let raw_pool_dir = PathBuf::from(format!(
            "{}/./sub/../../warmstart_loomfs_workspaces",
            project_root.to_string_lossy()
        ));
        let expected_pool_dir = normalize_lexical_path(&raw_pool_dir);
        let expected_str = expected_pool_dir.to_string_lossy().into_owned();
        assert!(!expected_str.contains(".."), "expected normalized path: {expected_str}");
        if cfg!(windows) {
            assert!(!expected_str.contains('/'), "expected backslashes: {expected_str}");
        }

        // Direct mount_workspace call.
        client
            .mount_workspace("ws-direct", &raw_pool_dir, &LoomFsMountOptions::default())
            .expect("mount_workspace succeeds");

        // ensure_pool_mount call (also checks returned mount_path is normalized).
        let cfg = LoomFsConfig {
            enabled: true,
            mode: LoomFsMode::Pool,
            ..Default::default()
        };
        let ws = ensure_pool_mount(&client, "pool-test", &raw_pool_dir, 2, &cfg)
            .expect("ensure_pool_mount succeeds");
        assert_eq!(ws.mount_path.as_deref(), Some(expected_pool_dir.as_path()));
        // Bogus intermediate `sub` directory must never have been created.
        assert!(!project_root.join("sub").exists());

        let logged = fs::read_to_string(&log_path).expect("read args.log");
        let mount_paths: Vec<&str> = logged
            .lines()
            .filter_map(|line| line.strip_prefix("MOUNT_PATH="))
            .collect();
        assert_eq!(mount_paths.len(), 2, "expected 2 mount calls: {logged}");
        for forwarded_mount_path in mount_paths {
            assert_eq!(
                forwarded_mount_path, expected_str,
                "expected normalized mount path '{expected_str}', got '{forwarded_mount_path}'"
            );
            assert!(
                !forwarded_mount_path.contains(".."),
                "unnormalized '..' leaked into mount path: '{forwarded_mount_path}'"
            );
            if cfg!(windows) {
                assert!(
                    !forwarded_mount_path.contains('/'),
                    "forward slash leaked into mount path on Windows: '{forwarded_mount_path}'"
                );
            }
        }

        let _ = fs::remove_dir_all(&base);
    }
}
