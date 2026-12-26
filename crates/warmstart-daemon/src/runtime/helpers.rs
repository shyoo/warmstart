//! Wave 10 native helper resolution, per-session MCP config writing, and `warmstart-agent` shim injection.
//!
//! Mirrors `src/daemon/rustbin.ts`, `src/daemon/mcpconfig.ts`, and `src/daemon/agentcli.ts` (v0.3.18):
//! - Zero hard-coded machine paths; all path comparisons use `warmstart_os::same_path`.
//! - `WARMSTART_TIER` in written MCP config files comes strictly from [`McpTier`], never inherited
//!   from `opts.env`, and `ELECTRON_RUN_AS_NODE` is never written.
//! - Native `warmstart-agent` shims are fixed pure-ASCII text with no machine paths and no
//!   `ELECTRON_RUN_AS_NODE`; `.ps1` passes arguments verbatim via CreateProcess and forwards piped
//!   stdin via `$MyInvocation.ExpectingInput` (t1610).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::json;
use warmstart_os::{canonical_path, same_path};

/// Registered MCP server name (must match `--permission-prompt-tool mcp__warmstart__approve`).
pub const MCP_SERVER_NAME: &str = "warmstart";

/// Command and shim basename exposed to MCP-less agent shells.
pub const AGENT_CLI_COMMAND: &str = "warmstart-agent";

/// Fixed-text shims invoking the native Rust `warmstart-agent` binary without Node or
/// `ELECTRON_RUN_AS_NODE`.
const NATIVE_CMD_SHIM: &str = "@echo off\r\nsetlocal\r\n\"%WARMSTART_AGENT_BIN%\" %*\r\n";

const NATIVE_PS1_SHIM: &str = "if ($MyInvocation.ExpectingInput) {\r\n  $input | & $env:WARMSTART_AGENT_BIN @args\r\n} else {\r\n  & $env:WARMSTART_AGENT_BIN @args\r\n}\r\nexit $LASTEXITCODE\r\n";

const NATIVE_SH_SHIM: &str = "#!/bin/sh\nexec \"$WARMSTART_AGENT_BIN\" \"$@\"\n";

/// MCP tool-tier boundary written into a session's MCP configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTier {
    Worker,
    Controller,
}

impl McpTier {
    /// Canonical lowercase tier name written to `WARMSTART_TIER`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Controller => "controller",
        }
    }
}

/// Environment and layout inputs for locating native `warmstart-agent` / `warmstart-mcp` binaries.
#[derive(Debug, Clone, Default)]
pub struct HelperResolveOptions {
    pub env: BTreeMap<String, String>,
    pub exe_path: Option<PathBuf>,
    pub app_root: Option<PathBuf>,
    pub resources_path: Option<PathBuf>,
}

impl HelperResolveOptions {
    /// Capture options from the running daemon process without hard-coding any machine path.
    pub fn from_process() -> Self {
        let env: BTreeMap<String, String> = std::env::vars().collect();
        let exe_path = std::env::current_exe().ok();
        let (app_root, resources_path) = exe_path
            .as_deref()
            .and_then(Path::parent)
            .map(infer_layout_from_exe_dir)
            .unwrap_or((None, None));
        Self {
            env,
            exe_path,
            app_root,
            resources_path,
        }
    }
}

/// Infer `(app_root, resources_path)` strictly from well-known relative executable layouts.
fn infer_layout_from_exe_dir(exe_dir: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let dir_name = exe_dir.file_name().and_then(|n| n.to_str());
    let parent = exe_dir.parent();
    let parent_name = parent.and_then(Path::file_name).and_then(|n| n.to_str());
    let grandparent = parent.and_then(Path::parent);
    let grandparent_name = grandparent
        .and_then(Path::file_name)
        .and_then(|n| n.to_str());

    let app_root = match (grandparent_name, parent_name, dir_name) {
        // `<root>/target/{debug,release}/deps`
        (Some("target"), Some("debug") | Some("release"), Some("deps")) => {
            grandparent.and_then(Path::parent).map(Path::to_path_buf)
        }
        // `<root>/target/{debug,release}`
        (_, Some("target"), Some("debug") | Some("release")) => grandparent.map(Path::to_path_buf),
        // `<root>/resources/bin`
        (_, Some("resources"), Some("bin")) => grandparent.map(Path::to_path_buf),
        // `<root>/bin`
        (_, _, Some("bin")) => parent.map(Path::to_path_buf),
        _ => None,
    };

    let resources_path = if matches!((parent_name, dir_name), (Some("resources"), Some("bin"))) {
        parent.filter(|p| p.is_dir()).map(Path::to_path_buf)
    } else {
        let sibling_resources = exe_dir.join("resources");
        sibling_resources.is_dir().then_some(sibling_resources)
    };

    (app_root, resources_path)
}

fn override_env_key(name: &str) -> Option<&'static str> {
    match name {
        "warmstart-agent" => Some("WARMSTART_AGENT_BIN"),
        "warmstart-mcp" => Some("WARMSTART_MCP_BIN"),
        _ => None,
    }
}

fn lookup_env_value<'a>(env: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    if let Some(val) = env.get(key) {
        return Some(val.as_str());
    }
    if cfg!(windows) {
        return env
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str());
    }
    None
}

fn is_regular_file(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}

fn helper_binary_filename(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// Resolve an optional native Rust helper binary (`"warmstart-agent"` or `"warmstart-mcp"`).
///
/// Checks explicit `WARMSTART_AGENT_BIN` / `WARMSTART_MCP_BIN` override first: if set and non-empty,
/// returns `Some(abs)` only when it points to an existing regular file, and `None` otherwise
/// without falling back to search paths. Otherwise searches in order:
/// `exe_dir/<bin>`, `exe_dir/bin/<bin>`, `resources_path/bin/<bin>`, `resources_path/<bin>`,
/// `app_root/resources/bin/<bin>`, `app_root/bin/<bin>`, `app_root/target/release/<bin>`,
/// `app_root/target/debug/<bin>`.
pub fn resolve_rust_helper_bin(name: &str, opts: &HelperResolveOptions) -> Option<PathBuf> {
    let override_key = override_env_key(name)?;

    if let Some(raw_override) = lookup_env_value(&opts.env, override_key) {
        let trimmed = raw_override.trim();
        if !trimmed.is_empty() {
            let abs = canonical_path(trimmed);
            return is_regular_file(&abs).then_some(abs);
        }
    }

    let filename = helper_binary_filename(name);
    let mut candidates = Vec::with_capacity(8);

    if let Some(exe_dir) = opts.exe_path.as_deref().and_then(Path::parent) {
        candidates.push(exe_dir.join(&filename));
        candidates.push(exe_dir.join("bin").join(&filename));
    }
    if let Some(resources_dir) = opts.resources_path.as_deref() {
        candidates.push(resources_dir.join("bin").join(&filename));
        candidates.push(resources_dir.join(&filename));
    }
    if let Some(app_root) = opts.app_root.as_deref() {
        candidates.push(app_root.join("resources").join("bin").join(&filename));
        candidates.push(app_root.join("bin").join(&filename));
        candidates.push(app_root.join("target").join("release").join(&filename));
        candidates.push(app_root.join("target").join("debug").join(&filename));
    }

    let mut seen: Vec<PathBuf> = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let normalized = canonical_path(&candidate);
        if seen.iter().any(|existing| same_path(existing, &normalized)) {
            continue;
        }
        seen.push(normalized.clone());
        if is_regular_file(&normalized) {
            return Some(normalized);
        }
    }

    None
}

/// Write `<dataDir>/mcp/<sessionId>.json` for the resolved native `warmstart-mcp` binary.
///
/// Returns `Ok(None)` cleanly when `warmstart-mcp` is absent. `WARMSTART_TIER` comes exclusively
/// from `tier` (never inherited from `opts.env`) and `ELECTRON_RUN_AS_NODE` is never written.
pub fn write_mcp_config(
    data_dir: &Path,
    session_id: &str,
    tier: McpTier,
    opts: &HelperResolveOptions,
) -> Result<Option<PathBuf>, String> {
    if session_id.trim().is_empty() {
        return Err("MCP config session_id must not be empty".to_string());
    }
    let Some(mcp_bin) = resolve_rust_helper_bin("warmstart-mcp", opts) else {
        return Ok(None);
    };

    let mcp_dir = data_dir.join("mcp");
    fs::create_dir_all(&mcp_dir)
        .map_err(|e| format!("failed to create MCP config directory {}: {e}", mcp_dir.display()))?;

    let config_path = mcp_dir.join(format!("{session_id}.json"));
    let payload = json!({
        "mcpServers": {
            MCP_SERVER_NAME: {
                "command": mcp_bin.to_string_lossy(),
                "args": [],
                "env": {
                    "WARMSTART_SESSION_ID": session_id,
                    "WARMSTART_TIER": tier.as_str(),
                    "WARMSTART_DATA_DIR": data_dir.to_string_lossy(),
                }
            }
        }
    });
    let serialized = serde_json::to_string_pretty(&payload)
        .map_err(|e| format!("failed to serialize MCP config: {e}"))?;
    fs::write(&config_path, serialized)
        .map_err(|e| format!("failed to write MCP config {}: {e}", config_path.display()))?;

    Ok(Some(config_path))
}

/// Remove `<dataDir>/mcp/<sessionId>.json` on session teardown. Missing files are ignored.
pub fn remove_mcp_config(data_dir: &Path, session_id: &str) {
    let config_path = data_dir.join("mcp").join(format!("{session_id}.json"));
    let _ = fs::remove_file(config_path);
}

fn write_if_changed(path: &Path, content: &str, executable: bool) -> Result<(), String> {
    let needs_write = match fs::read(path) {
        Ok(existing) => existing != content.as_bytes(),
        Err(_) => true,
    };
    if needs_write {
        fs::write(path, content)
            .map_err(|e| format!("failed to write shim {}: {e}", path.display()))?;
    }
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(path, perms)
            .map_err(|e| format!("failed to chmod shim {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    Ok(())
}

/// Install native `warmstart-agent` shims under `<dataDir>/bin` and inject per-session helper
/// variables into `env`.
///
/// Returns `Ok(false)` cleanly without modifying `env` or writing files when `warmstart-agent` is
/// absent. Preserves the existing casing of `PATH`/`Path` (never creating duplicate keys) and
/// strips any `ELECTRON_RUN_AS_NODE` entry case-insensitively.
pub fn prepare_agent_cli_env(
    data_dir: &Path,
    token: &str,
    agent_url: &str,
    env: &mut BTreeMap<String, String>,
    opts: &HelperResolveOptions,
) -> Result<bool, String> {
    let Some(agent_bin) = resolve_rust_helper_bin(AGENT_CLI_COMMAND, opts) else {
        return Ok(false);
    };

    let bin_dir = data_dir.join("bin");
    fs::create_dir_all(&bin_dir)
        .map_err(|e| format!("failed to create agent bin directory {}: {e}", bin_dir.display()))?;

    write_if_changed(
        &bin_dir.join(format!("{AGENT_CLI_COMMAND}.cmd")),
        NATIVE_CMD_SHIM,
        false,
    )?;
    write_if_changed(
        &bin_dir.join(format!("{AGENT_CLI_COMMAND}.ps1")),
        NATIVE_PS1_SHIM,
        false,
    )?;
    write_if_changed(&bin_dir.join(AGENT_CLI_COMMAND), NATIVE_SH_SHIM, true)?;

    env.retain(|k, _| !k.eq_ignore_ascii_case("ELECTRON_RUN_AS_NODE"));

    // Preserve the existing PATH key spelling (e.g. `Path` on Windows) rather than duplicating it.
    let path_key = env
        .keys()
        .find(|k| k.eq_ignore_ascii_case("PATH"))
        .cloned()
        .unwrap_or_else(|| "PATH".to_string());
    let sep = if cfg!(windows) { ";" } else { ":" };
    let bin_str = bin_dir.to_string_lossy();
    let new_path = match env.get(&path_key).map(String::as_str) {
        Some(existing) if !existing.is_empty() => format!("{bin_str}{sep}{existing}"),
        _ => bin_str.into_owned(),
    };
    env.insert(path_key, new_path);

    env.insert(
        "WARMSTART_AGENT_BIN".to_string(),
        agent_bin.to_string_lossy().into_owned(),
    );
    env.insert("WARMSTART_AGENT_TOKEN".to_string(), token.to_string());
    env.insert("WARMSTART_AGENT_URL".to_string(), agent_url.to_string());

    Ok(true)
}
