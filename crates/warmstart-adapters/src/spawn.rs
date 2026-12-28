//! Spawn requests, spawn plans, and the context a plan is built in.
//!
//! Mirrors `SpawnRequest` / `SpawnPlan` in `src/daemon/adapters/types.ts` (v0.3.18).
//!
//! ⛔ Every plan's environment starts from the scrubbed [`warmstart_os::spawn_env`], never from a
//! copy of the process environment, and is scrubbed again before adapter overrides are applied —
//! so a `CLAUDE*` / `ANTHROPIC_*` key cannot reach a child CLI even if a caller hands in a leaky base.
//!
//! ⚠️ Building a plan is pure: it resolves the binary through the injected [`PlanContext`] and does
//! no other I/O. Directories a plan needs are listed in [`SpawnPlan::prepare_dirs`] for the caller
//! to create, and grant directories (worktree git metadata, linked roots) are computed by the caller
//! and handed in on [`SpawnRequest`], because they need the filesystem and this crate does not.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use warmstart_os::Launchable;

use crate::capabilities::Transport;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind {
    Image,
    File,
    Folder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub kind: AttachmentKind,
    /// Absolute path on disk.
    pub file: PathBuf,
}

/// An image to send inline down a stream envelope (only for `imageInput: inline`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineImage {
    pub media_type: String,
    pub bytes: Vec<u8>,
}

/// A custom planner + executor pair (only for `customOrchestrator`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrchestratorPreset {
    pub planner_model: String,
    pub planner_effort: Option<String>,
    pub executor_model: String,
    pub executor_effort: Option<String>,
}

/// What the scheduler asks an adapter to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    /// Warmstart's handle for the session. Only a fact about the process where `mintsSessionId`.
    pub session_id: String,
    pub isolation_root: PathBuf,
    pub cwd: PathBuf,
    pub transport: Transport,
    pub model: Option<String>,
    /// ⛔ Set only when the adapter declares `selectableEffort`.
    pub effort: Option<String>,
    pub orchestrator_preset: Option<OrchestratorPreset>,
    pub permission_mode: Option<String>,
    pub mcp_config: Option<PathBuf>,
    /// The approval tool name to hand a CLI that takes `--permission-prompt-tool`.
    pub approve_tool: Option<String>,
    /// MCP servers resolved from `mcp_config`, for CLIs that take them as per-invocation overrides.
    pub mcp_servers: Vec<McpServerSpec>,
    /// A one-shot flow (login, doctor) supplies its own argv and ignores session options.
    pub argv: Option<Vec<String>>,
    /// Standalone one-shot compaction against `resume_from` (`compactTransport: print`).
    pub compact: bool,
    pub resume_from: Option<String>,
    pub fork_from: Option<String>,
    pub attachments: Vec<Attachment>,
    /// Operator-granted directories outside `cwd`, already resolved and filtered by the daemon.
    pub grant_dirs: Vec<PathBuf>,
    /// Workspace mechanics the caller computed: a worktree's git metadata, linked writable roots.
    pub workspace_grants: Vec<PathBuf>,
    /// ⛔ Set only when the adapter declares `streamsPartialOutput` and the operator asked.
    pub partial_messages: bool,
    /// Optional vendor auto-compact ceiling in tokens (only read if `autocompactCeiling`).
    pub autocompact_ceiling_tokens: Option<u64>,
    /// Optional vendor auto-compact ceiling as a percentage (50..=95) (only read if `autocompactCeiling`).
    pub autocompact_ceiling_pct: Option<u8>,
}

impl SpawnRequest {
    pub fn new(
        session_id: impl Into<String>,
        isolation_root: impl Into<PathBuf>,
        cwd: impl Into<PathBuf>,
        transport: Transport,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            isolation_root: isolation_root.into(),
            cwd: cwd.into(),
            transport,
            model: None,
            effort: None,
            orchestrator_preset: None,
            permission_mode: None,
            mcp_config: None,
            approve_tool: None,
            mcp_servers: Vec::new(),
            argv: None,
            compact: false,
            resume_from: None,
            fork_from: None,
            attachments: Vec::new(),
            grant_dirs: Vec::new(),
            workspace_grants: Vec::new(),
            partial_messages: false,
            autocompact_ceiling_tokens: None,
            autocompact_ceiling_pct: None,
        }
    }

    /// Operator grants plus the directories holding attachments, de-duplicated in order.
    pub fn granted_dirs(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        let attachment_dirs = self.attachments.iter().filter_map(|a| match a.kind {
            AttachmentKind::Folder => Some(a.file.clone()),
            _ => a.file.parent().map(Path::to_path_buf),
        });
        for dir in self.grant_dirs.iter().cloned().chain(attachment_dirs) {
            push_unique(&mut out, dir);
        }
        out
    }

    pub fn image_files(&self) -> impl Iterator<Item = &PathBuf> {
        self.attachments
            .iter()
            .filter(|a| a.kind == AttachmentKind::Image)
            .map(|a| &a.file)
    }
}

/// One MCP server, as read out of a session's MCP config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerSpec {
    pub name: String,
    pub command: Option<String>,
    /// `None` when the config carried no `args` array (nothing is emitted for it then).
    pub args: Option<Vec<String>>,
    pub env: BTreeMap<String, String>,
}

/// Read the `mcpServers` table out of a session's MCP config JSON (as `mcpconfig.ts` writes it).
///
/// ⚠️ Malformed input yields an empty list rather than an error: a session without Warmstart's
/// tools still runs, and the caller logs why.
pub fn parse_mcp_config(raw: &str) -> Vec<McpServerSpec> {
    let Ok(serde_json::Value::Object(root)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let Some(servers) = root.get("mcpServers").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    servers
        .iter()
        .filter_map(|(name, spec)| {
            let spec = spec.as_object()?;
            Some(McpServerSpec {
                name: name.clone(),
                command: spec.get("command").and_then(serde_json::Value::as_str).map(Into::into),
                args: spec.get("args").and_then(serde_json::Value::as_array).map(|a| {
                    a.iter().map(|v| v.as_str().map(Into::into).unwrap_or_else(|| v.to_string())).collect()
                }),
                env: spec
                    .get("env")
                    .and_then(serde_json::Value::as_object)
                    .map(|e| {
                        e.iter()
                            .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
                            .collect()
                    })
                    .unwrap_or_default(),
            })
        })
        .collect()
}

/// What to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnPlan {
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub transport: Transport,
    /// A file whose contents become the child's stdin (Muse reads its prompt from a file).
    pub stdin_file: Option<PathBuf>,
    /// Directories the caller must create before spawning.
    pub prepare_dirs: Vec<PathBuf>,
}

/// Resolves an executable name to something spawnable.
pub type Resolver = Arc<dyn Fn(&str) -> Option<Launchable> + Send + Sync>;
/// Produces the base environment a plan starts from.
pub type BaseEnv = Arc<dyn Fn() -> BTreeMap<String, String> + Send + Sync>;

/// The host facts a plan needs, injectable so builders are testable with no CLI installed.
#[derive(Clone)]
pub struct PlanContext {
    pub resolve: Resolver,
    pub base_env: BaseEnv,
    /// Platform-dependent environment fixes (codex's OpenSSL backend on Windows).
    pub windows: bool,
}

impl PlanContext {
    /// The real host: `which` + `launchable` from `warmstart-os`, and the scrubbed `spawn_env()`.
    pub fn host() -> Self {
        Self {
            resolve: Arc::new(|name: &str| warmstart_os::which(name).map(warmstart_os::launchable)),
            base_env: Arc::new(warmstart_os::spawn_env),
            windows: cfg!(windows),
        }
    }

    /// The real host for `adapter`, checking `PATH` first and then `adapter.fallback_command_paths()`.
    pub fn host_for(adapter: &dyn crate::Adapter) -> Self {
        let fallbacks = adapter.fallback_command_paths();
        let command = adapter.info().command.clone();
        Self {
            resolve: Arc::new(move |name: &str| {
                warmstart_os::which(name)
                    .or_else(|| {
                        if name == command {
                            fallbacks.iter().find(|p| p.is_file()).cloned()
                        } else {
                            None
                        }
                    })
                    .map(warmstart_os::launchable)
            }),
            base_env: Arc::new(warmstart_os::spawn_env),
            windows: cfg!(windows),
        }
    }

    /// Resolve `name`, or fail the way `plan()` does when a binary is missing.
    pub fn launchable(&self, name: &str) -> Result<Launchable, crate::AdapterError> {
        (self.resolve)(name).ok_or_else(|| crate::AdapterError::NotOnPath(name.to_string()))
    }

    /// The base environment, scrubbed again here as belt and braces.
    pub fn scrubbed_env(&self) -> BTreeMap<String, String> {
        warmstart_os::scrub_env((self.base_env)())
    }
}

impl std::fmt::Debug for PlanContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlanContext").field("windows", &self.windows).finish_non_exhaustive()
    }
}

pub(crate) fn push_unique(out: &mut Vec<PathBuf>, dir: PathBuf) {
    if !out.iter().any(|d| warmstart_os::same_path(d, &dir)) {
        out.push(dir);
    }
}

pub(crate) fn path_arg(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Assemble a plan from a launchable and adapter args, prefix args first.
pub(crate) fn finish_plan(
    launch: Launchable,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    transport: Transport,
) -> SpawnPlan {
    let mut all = launch.prefix_args;
    all.extend(args);
    SpawnPlan {
        command: launch.command,
        args: all,
        env,
        transport,
        stdin_file: None,
        prepare_dirs: Vec::new(),
    }
}

/// Standard base64 (RFC 4648, padded). Small enough not to justify a dependency.
pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (input, want) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(input.as_bytes()), want);
        }
    }

    #[test]
    fn scrubbed_env_drops_denied_keys_from_a_leaky_base() {
        let ctx = PlanContext {
            resolve: Arc::new(|_| None),
            base_env: Arc::new(|| {
                BTreeMap::from([
                    ("CLAUDE_CODE_SSE_PORT".to_string(), "1".to_string()),
                    ("ANTHROPIC_API_KEY".to_string(), "sk".to_string()),
                    ("PATH".to_string(), "/bin".to_string()),
                ])
            }),
            windows: false,
        };
        let env = ctx.scrubbed_env();
        assert_eq!(env.len(), 1);
        assert!(env.contains_key("PATH"));
        assert!(matches!(ctx.launchable("claude"), Err(crate::AdapterError::NotOnPath(_))));
    }

    #[test]
    fn parse_mcp_config_reads_servers_and_tolerates_garbage() {
        let raw = r#"{"mcpServers":{"warmstart":{"command":"node","args":["mcp.js"],"env":{"WARMSTART_TIER":"worker","N":1}}}}"#;
        let servers = parse_mcp_config(raw);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "warmstart");
        assert_eq!(servers[0].command.as_deref(), Some("node"));
        assert_eq!(servers[0].args.as_deref(), Some(&["mcp.js".to_string()][..]));
        assert_eq!(servers[0].env.get("WARMSTART_TIER").map(String::as_str), Some("worker"));
        assert!(!servers[0].env.contains_key("N"));
        assert!(parse_mcp_config("not json").is_empty());
        assert!(parse_mcp_config("{}").is_empty());
    }

    #[test]
    fn granted_dirs_merge_grants_and_attachment_parents_without_duplicates() {
        let mut req = SpawnRequest::new("s", "/iso", "/ws", Transport::Stream);
        req.grant_dirs = vec![PathBuf::from("/site"), PathBuf::from("/att")];
        req.attachments = vec![
            Attachment { kind: AttachmentKind::Image, file: PathBuf::from("/att/a.png") },
            Attachment { kind: AttachmentKind::Folder, file: PathBuf::from("/docs") },
        ];
        assert_eq!(
            req.granted_dirs(),
            vec![PathBuf::from("/site"), PathBuf::from("/att"), PathBuf::from("/docs")]
        );
        assert_eq!(req.image_files().count(), 1);
    }
}
