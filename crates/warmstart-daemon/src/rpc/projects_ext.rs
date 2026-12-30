//! Extended `project.*`, `looseend.*`, `scratchpad.*`, and `attachment.*` RPC handlers (Wave 6 — 33 methods).
//!
//! All path comparisons use [`warmstart_os::same_path`] / [`warmstart_os::within_path`].
//! No direct `rusqlite` dependency is used; database access goes through `state.db.read`/`write`.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_db::{NewProject, Project, Task};
use warmstart_os::{canonical_path, probe_cow_support, same_path, which, within_path};
use warmstart_vcs::{
    commits_only_on, git, landed_ref, pool_workspace_name, slot_workspace_name,
    trunk_workspace_name, GitBackend, JjBackend, LoomFsClient, LoomFsConfig, LoomFsMode,
    VcsBackend,
};
use warmstart_workflow::landing::{
    dismiss_loose_end, filter_undismissed_loose_ends, loose_end_id, LooseEnd, LooseEndKind,
};
use warmstart_workflow::lifecycle::{append_task_message, create_task, TaskCreateInput};

use super::projects::{detect_vcs, load_project_config, project_to_json};
use super::tasks::task_to_json;
use super::{err_str, opt_bool, opt_i64, opt_str, opt_u64, req_str, RpcState};
use crate::performance::now_ms;

const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
const POOL_SIZE_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const ORIENTATION_DOCS: [&str; 3] = ["README.md", "AGENTS.md", "HANDOFF.md"];
const CONTRIBUTING_PATHS: [&str; 4] = [
    "CONTRIBUTING.md",
    ".github/CONTRIBUTING.md",
    "docs/CONTRIBUTING.md",
    "contributing.md",
];
const IGNORABLE_PROJECT_ENTRIES: [&str; 4] = [".git", ".DS_Store", "Thumbs.db", "desktop.ini"];

#[derive(Clone)]
struct CachedPoolSizes {
    at: Instant,
    sizes: Vec<Value>,
}

fn pool_size_cache() -> &'static Mutex<HashMap<String, CachedPoolSizes>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedPoolSizes>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        // ---- project.* (19)
        "project.reorder" => rpc_project_reorder(state, params),
        "project.relocate" => rpc_project_relocate(state, params),
        "project.inspect" => rpc_project_inspect(state, params),
        "project.workspaceRoot" => rpc_project_workspace_root(state, params),
        "project.docTemplates" => rpc_project_doc_templates(params),
        "project.create" => rpc_project_create(state, params),
        "project.cloneReadiness" => rpc_project_clone_readiness(state),
        "project.clone" => rpc_project_clone(params),
        "project.makeForkHome" => rpc_project_make_fork_home(state, params),
        "project.syncUpstream" => rpc_project_sync_upstream(state, params),
        "project.listArchived" => rpc_project_list_archived(state),
        "project.writeConfig" => rpc_project_write_config(state, params),
        "project.flow" => rpc_project_flow(state, params),
        "project.poolSizes" => rpc_project_pool_sizes(state, params),
        "project.poolStorage" => rpc_project_pool_storage(state, params),
        "project.activity" => rpc_project_activity(state, params),
        "project.proposeChecks" => rpc_project_propose_checks(state, params),
        "project.setChecks" => rpc_project_set_checks(state, params),
        "project.setPostLanding" => rpc_project_set_post_landing(state, params),
        "project.pruneWorktrees" => rpc_project_prune_worktrees(state, params),
        // ---- looseend.* (8)
        "looseend.list" => rpc_looseend_list(state),
        "looseend.dismiss" => rpc_looseend_dismiss(state, params),
        "looseend.reclaim" => rpc_looseend_reclaim(state, params),
        "looseend.delegateAll" => rpc_looseend_delegate_all(state, params),
        "looseend.retire" => rpc_looseend_retire(state, params),
        "looseend.cleanup" => rpc_looseend_cleanup(state, params),
        "looseend.delete" => rpc_looseend_delete(state, params),
        "looseend.checkMerged" => rpc_looseend_check_merged(state),
        // ---- scratchpad.* (3)
        "scratchpad.get" => rpc_scratchpad_get(state, params),
        "scratchpad.save" => rpc_scratchpad_save(state, params),
        "scratchpad.setPath" => rpc_scratchpad_set_path(state, params),
        // ---- attachment.* (3)
        "attachment.create" => rpc_attachment_create(state, params),
        "attachment.folder" => rpc_attachment_folder(state, params),
        "attachment.read" => rpc_attachment_read(state, params),
        other => Err(format!("unknown extended project method '{other}'")),
    }
}

// ===========================================================================
// Pure-Rust SHA-256 (FIPS 180-4) and Base64 helpers (no new crates)
// ===========================================================================

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64) * 8;
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in padded.as_chunks::<64>().0 {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    fn val(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let filtered: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if filtered.is_empty() {
        return Ok(Vec::new());
    }
    if !filtered.len().is_multiple_of(4) {
        return Err("invalid base64 length".to_string());
    }
    let mut out = Vec::with_capacity(filtered.len() / 4 * 3);
    for (ci, chunk) in filtered.as_chunks::<4>().0.iter().enumerate() {
        let is_last = ci + 1 == filtered.len() / 4;
        let a = val(chunk[0]).ok_or_else(|| "invalid base64 character".to_string())?;
        let b = val(chunk[1]).ok_or_else(|| "invalid base64 character".to_string())?;
        let pad_c = chunk[2] == b'=';
        let pad_d = chunk[3] == b'=';
        if (pad_c || pad_d) && !is_last {
            return Err("invalid base64 padding".to_string());
        }
        if pad_c && !pad_d {
            return Err("invalid base64 padding".to_string());
        }
        let c = if pad_c {
            0
        } else {
            val(chunk[2]).ok_or_else(|| "invalid base64 character".to_string())?
        };
        let d = if pad_d {
            0
        } else {
            val(chunk[3]).ok_or_else(|| "invalid base64 character".to_string())?
        };
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xff) as u8);
        if !pad_c {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if !pad_d {
            out.push((n & 0xff) as u8);
        }
    }
    Ok(out)
}

// ===========================================================================
// Shared project / git helpers
// ===========================================================================

fn require_project(state: &RpcState, id: &str) -> Result<Project, String> {
    state
        .db
        .get_project(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("project '{id}' not found"))
}

fn list_projects_by_sql(state: &RpcState, sql: &str) -> Result<Vec<Project>, String> {
    let ids: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(row.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .map_err(err_str)?;

    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(p) = state.db.get_project(&id).map_err(err_str)? {
            out.push(p);
        }
    }
    Ok(out)
}

fn list_active_projects(state: &RpcState) -> Result<Vec<Project>, String> {
    list_projects_by_sql(
        state,
        "select id from projects where deleted_at is null and archived_at is null order by sort_order asc, created_at asc",
    )
}

fn list_non_deleted_projects(state: &RpcState) -> Result<Vec<Project>, String> {
    list_projects_by_sql(
        state,
        "select id from projects where deleted_at is null order by sort_order asc, created_at asc",
    )
}

fn parse_config_json(project: &Project) -> Value {
    let val: Value = serde_json::from_str(&project.config_json).unwrap_or_else(|_| json!({}));
    if val.is_object() {
        val
    } else {
        json!({})
    }
}

fn project_pool_size(project: &Project) -> usize {
    let cfg = parse_config_json(project);
    cfg.get("poolSize")
        .and_then(Value::as_u64)
        .or_else(|| {
            cfg.get("workspaces")
                .and_then(|w| w.get("poolSize"))
                .and_then(Value::as_u64)
        })
        .unwrap_or(2) as usize
}

fn project_default_workspace_mode(project: &Project) -> String {
    let cfg = parse_config_json(project);
    cfg.get("workspaceMode")
        .and_then(Value::as_str)
        .or_else(|| {
            cfg.get("workspaces")
                .and_then(|w| w.get("mode"))
                .and_then(Value::as_str)
        })
        .filter(|s| *s == "trunk" || *s == "worktree")
        .unwrap_or("worktree")
        .to_string()
}

pub(crate) fn project_workspace_root(project: &Project) -> PathBuf {
    let cfg = parse_config_json(project);
    let configured = cfg
        .get("workspaces")
        .and_then(|w| w.get("root"))
        .and_then(Value::as_str)
        .or_else(|| cfg.get("workspaceRoot").and_then(Value::as_str));
    if let Some(rel_or_abs) = configured.filter(|s| !s.trim().is_empty()) {
        let p = Path::new(rel_or_abs);
        let joined = if p.is_absolute() {
            p.to_path_buf()
        } else {
            Path::new(&project.root).join(p)
        };
        return canonical_path(&joined);
    }
    canonical_path(default_workspace_root_for(Path::new(&project.root)))
}

fn default_workspace_root_for(root: &Path) -> PathBuf {
    PathBuf::from(format!("{}_workspaces", root.to_string_lossy()))
}

fn project_landing_target(project: &Project) -> String {
    let cfg = parse_config_json(project);
    if let Some(t) = cfg
        .get("landing")
        .and_then(|l| l.get("target"))
        .and_then(Value::as_str)
        .or_else(|| cfg.get("landingTarget").and_then(Value::as_str))
        .filter(|s| !s.trim().is_empty())
    {
        return t.to_string();
    }
    let root = Path::new(&project.root);
    if root.join(".git").exists() {
        if let Some(b) = run_git_text(root, &["rev-parse", "--abbrev-ref", "HEAD"]) {
            if !b.is_empty() && b != "HEAD" {
                return b;
            }
        }
        if let Some(b) = run_git_text(root, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]) {
            if let Some(stripped) = b.strip_prefix("origin/") {
                if !stripped.is_empty() {
                    return stripped.to_string();
                }
            }
        }
    }
    "main".to_string()
}

fn project_upstream_remote(project: &Project) -> String {
    let cfg = parse_config_json(project);
    cfg.get("landing")
        .and_then(|l| l.get("upstreamRemote"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("upstream")
        .to_string()
}

fn project_config_file_path(project: &Project) -> PathBuf {
    if let Some(ref existing) = project.config_path {
        if !existing.trim().is_empty() {
            return PathBuf::from(existing);
        }
    }
    Path::new(&project.root)
        .join(".warmstart")
        .join("project.json")
}

fn write_json_atomic(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(err_str)?;
    }
    let mut text = serde_json::to_string_pretty(value).map_err(err_str)?;
    text.push('\n');
    write_bytes_atomic(path, text.as_bytes())
}

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(err_str)?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp-{}",
        path.extension()
            .and_then(OsStr::to_str)
            .unwrap_or("dat"),
        Uuid::new_v4().simple()
    ));
    fs::write(&tmp, bytes).map_err(err_str)?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.to_string());
    }
    Ok(())
}

fn run_git_text(cwd: &Path, args: &[impl AsRef<OsStr>]) -> Option<String> {
    let out = git(cwd, args).ok()?;
    Some(String::from_utf8_lossy(&out).trim().to_string())
}

fn run_git_lines(cwd: &Path, args: &[impl AsRef<OsStr>]) -> Vec<String> {
    let Ok(out) = git(cwd, args) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn is_empty_project_dir(root: &Path) -> bool {
    let Ok(rd) = fs::read_dir(root) else {
        return true;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !IGNORABLE_PROJECT_ENTRIES
            .iter()
            .any(|ignored| ignored.eq_ignore_ascii_case(&name))
        {
            return false;
        }
    }
    true
}

fn detect_stack(root: &Path) -> Vec<String> {
    let mut stack = Vec::new();
    let pkg_path = root.join("package.json");
    if pkg_path.is_file() {
        stack.push("node".to_string());
        if let Ok(raw) = fs::read_to_string(&pkg_path) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                let has_dep = |name: &str| {
                    v.get("dependencies").and_then(|d| d.get(name)).is_some()
                        || v.get("devDependencies")
                            .and_then(|d| d.get(name))
                            .is_some()
                };
                if has_dep("typescript") || root.join("tsconfig.json").is_file() {
                    stack.push("typescript".to_string());
                }
                if has_dep("react") {
                    stack.push("react".to_string());
                }
                if has_dep("electron") {
                    stack.push("electron".to_string());
                }
                if has_dep("vite") {
                    stack.push("vite".to_string());
                }
            }
        }
    }
    if root.join("Cargo.toml").is_file() {
        stack.push("rust".to_string());
    }
    if root.join("pyproject.toml").is_file() || root.join("requirements.txt").is_file() {
        stack.push("python".to_string());
    }
    if root.join("go.mod").is_file() {
        stack.push("go".to_string());
    }
    stack
}

fn propose_checks_for_root(root: &Path) -> Vec<String> {
    let mut checks = Vec::new();
    let pkg_path = root.join("package.json");
    if pkg_path.is_file() {
        let pm = if root.join("pnpm-lock.yaml").is_file() {
            "pnpm"
        } else if root.join("yarn.lock").is_file() {
            "yarn"
        } else if root.join("bun.lockb").is_file() || root.join("bun.lock").is_file() {
            "bun"
        } else {
            "npm"
        };
        if let Ok(raw) = fs::read_to_string(&pkg_path) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(scripts) = v.get("scripts").and_then(Value::as_object) {
                    for script in ["typecheck", "lint", "test", "build"] {
                        if scripts.contains_key(script) {
                            let cmd = if pm == "npm" {
                                format!("npm run {script}")
                            } else {
                                format!("{pm} {script}")
                            };
                            checks.push(cmd);
                        }
                    }
                }
            }
        }
    }
    if root.join("Cargo.toml").is_file() {
        checks.push("cargo test".to_string());
    }
    if root.join("pyproject.toml").is_file() {
        checks.push("pytest".to_string());
    }
    if root.join("go.mod").is_file() {
        checks.push("go test ./...".to_string());
    }
    checks
}

fn suggest_project_name(root: &Path, config: Option<&Value>) -> String {
    if let Some(name) = config
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return name.to_string();
    }
    let pkg_path = root.join("package.json");
    if pkg_path.is_file() {
        if let Ok(raw) = fs::read_to_string(&pkg_path) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(name) = v
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return name.to_string();
                }
            }
        }
    }
    root.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| root.to_string_lossy().into_owned())
}

pub(crate) fn relative_forward_path(base: &Path, target: &Path) -> Option<String> {
    let base_parts: Vec<Component<'_>> = base.components().collect();
    let target_parts: Vec<Component<'_>> = target.components().collect();
    if base_parts.is_empty() || target_parts.is_empty() {
        return None;
    }
    // Different drive prefix on Windows => cannot express relative path.
    if matches!(base_parts[0], Component::Prefix(_))
        && matches!(target_parts[0], Component::Prefix(_))
    {
        let a = base_parts[0].as_os_str().to_string_lossy().to_ascii_lowercase();
        let b = target_parts[0].as_os_str().to_string_lossy().to_ascii_lowercase();
        if a != b {
            return None;
        }
    }
    let mut common = 0usize;
    while common < base_parts.len() && common < target_parts.len() {
        let a = base_parts[common].as_os_str().to_string_lossy();
        let b = target_parts[common].as_os_str().to_string_lossy();
        let eq = if cfg!(windows) {
            a.eq_ignore_ascii_case(&b)
        } else {
            a == b
        };
        if !eq {
            break;
        }
        common += 1;
    }
    let mut parts = Vec::new();
    for _ in common..base_parts.len() {
        parts.push("..".to_string());
    }
    for comp in &target_parts[common..] {
        parts.push(comp.as_os_str().to_string_lossy().into_owned());
    }
    if parts.is_empty() {
        Some(".".to_string())
    } else {
        Some(parts.join("/"))
    }
}

fn managed_workspace_root_for(state: &RpcState, root: &Path) -> PathBuf {
    let canonical = root.to_string_lossy();
    let norm = if cfg!(windows) {
        canonical.to_ascii_lowercase()
    } else {
        canonical.into_owned()
    };
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in norm.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let digest = format!("{hash:012x}");
    let label: String = root
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    let label = if label.is_empty() {
        "project".to_string()
    } else {
        label
    };
    state
        .data_dir
        .join("workspaces")
        .join(format!("{label}-{}", &digest[..12]))
}

fn inspect_workspace_root(
    state: &RpcState,
    root: &Path,
    requested_ws_root: Option<&str>,
    workspace_location: Option<&str>,
    exclude_project_id: Option<&str>,
) -> Result<Value, String> {
    let canonical_root = canonical_path(root);
    let default_ws = canonical_path(default_workspace_root_for(&canonical_root));
    let use_managed = workspace_location == Some("managed")
        || (workspace_location.is_none()
            && requested_ws_root.is_none_or(|s| s.trim().is_empty()));

    let candidate = if use_managed {
        canonical_path(managed_workspace_root_for(state, &canonical_root))
    } else if let Some(raw) = requested_ws_root.filter(|s| !s.trim().is_empty()) {
        let p = Path::new(raw.trim());
        if p.is_absolute() {
            canonical_path(p)
        } else {
            canonical_path(canonical_root.join(p))
        }
    } else {
        default_ws.clone()
    };

    let candidate_str = candidate.to_string_lossy().into_owned();

    // Check cross-drive on Windows.
    let same_drive = {
        let rc = canonical_root.components().next();
        let wc = candidate.components().next();
        match (rc, wc) {
            (Some(Component::Prefix(a)), Some(Component::Prefix(b))) => a
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy()),
            _ => true,
        }
    };

    let (ws_state, taken_by, usable, note) = if !same_drive {
        (
            "other-drive",
            Value::Null,
            false,
            Some("Workspace root must be on the same drive as the project root.".to_string()),
        )
    } else if within_path(&canonical_root, &candidate) {
        (
            "inside-project",
            Value::Null,
            false,
            Some("Workspace root cannot be inside the project directory.".to_string()),
        )
    } else {
        let projects = list_non_deleted_projects(state)?;
        let mut taken: Option<String> = None;
        for p in projects {
            if exclude_project_id == Some(p.id.as_str()) {
                continue;
            }
            let existing_ws = project_workspace_root(&p);
            if same_path(&existing_ws, &candidate) {
                taken = Some(p.name);
                break;
            }
        }
        if let Some(name) = taken {
            (
                "taken",
                Value::String(name.clone()),
                false,
                Some(format!("Already used as workspace root by '{name}'.")),
            )
        } else if !candidate.exists() {
            ("free", Value::Null, true, None)
        } else {
            let empty = fs::read_dir(&candidate)
                .map(|mut rd| rd.next().is_none())
                .unwrap_or(true);
            if empty {
                ("empty", Value::Null, true, None)
            } else {
                (
                    "occupied",
                    Value::Null,
                    true,
                    Some("Directory already exists and contains files.".to_string()),
                )
            }
        }
    };

    let is_default = use_managed || same_path(&candidate, &default_ws);
    let relative = if is_default || !same_drive {
        None
    } else {
        relative_forward_path(&canonical_root, &candidate)
    };

    Ok(json!({
        "path": candidate_str,
        "state": ws_state,
        "takenBy": taken_by,
        "usable": usable,
        "note": note,
        "relative": relative,
    }))
}

fn task_seq_from_branch(branch: &str) -> Option<i64> {
    let rest = branch
        .strip_prefix("warmstart/t")
        .or_else(|| branch.strip_prefix("agentyard/t"))?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<i64>().ok()
}

fn real_canonical_path(path: impl AsRef<Path>) -> PathBuf {
    fs::canonicalize(path.as_ref())
        .map(canonical_path)
        .unwrap_or_else(|_| canonical_path(path))
}

fn parse_git_worktree_list(root: &Path) -> Vec<(PathBuf, Option<String>, bool)> {
    let Ok(raw) = git(root, &["worktree", "list", "--porcelain"]) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&raw);
    let mut entries: Vec<(PathBuf, Option<String>, bool)> = Vec::new();
    let mut cur_path: Option<PathBuf> = None;
    let mut cur_branch: Option<String> = None;
    let mut cur_bare = false;

    for line in text.lines() {
        if line.trim().is_empty() {
            if let Some(p) = cur_path.take() {
                entries.push((p, cur_branch.take(), cur_bare));
            }
            cur_bare = false;
            continue;
        }
        if let Some(rest) = line.strip_prefix("worktree ") {
            cur_path = Some(real_canonical_path(rest.trim()));
        } else if let Some(rest) = line.strip_prefix("branch refs/heads/") {
            cur_branch = Some(rest.trim().to_string());
        } else if line.trim() == "bare" {
            cur_bare = true;
        }
    }
    if let Some(p) = cur_path {
        entries.push((p, cur_branch, cur_bare));
    }
    entries
}

fn held_branches_in_worktrees(root: &Path) -> HashMap<String, PathBuf> {
    let mut map = HashMap::new();
    for (path, branch, _) in parse_git_worktree_list(root) {
        if let Some(b) = branch {
            map.insert(b, path);
        }
    }
    map
}

fn directory_size_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    let Ok(rd) = fs::read_dir(path) else {
        return 0;
    };
    for entry in rd.flatten() {
        total = total.saturating_add(directory_size_bytes(&entry.path()));
    }
    total
}

fn parse_slot_index(name: &str) -> Option<usize> {
    let rest = name.strip_prefix("ws")?;
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    rest.parse::<usize>().ok()
}

fn string_array_param(params: Option<&Value>, key: &str) -> Result<Vec<String>, String> {
    let arr = params
        .and_then(|p| p.get(key))
        .and_then(Value::as_array)
        .ok_or_else(|| format!("missing array '{key}' param"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| format!("'{key}' entries must be strings"))?;
        out.push(s.to_string());
    }
    Ok(out)
}

// ===========================================================================
// project.* handlers (19)
// ===========================================================================

fn rpc_project_reorder(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let ids = string_array_param(params, "ids")?;
    let active = list_active_projects(state)?;
    let active_ids: HashSet<&str> = active.iter().map(|p| p.id.as_str()).collect();

    let mut ordered: Vec<String> = Vec::with_capacity(active.len());
    let mut seen: HashSet<String> = HashSet::new();
    for id in &ids {
        if active_ids.contains(id.as_str()) && seen.insert(id.clone()) {
            ordered.push(id.clone());
        }
    }
    for p in &active {
        if seen.insert(p.id.clone()) {
            ordered.push(p.id.clone());
        }
    }

    state
        .db
        .write(|tx| {
            for (idx, id) in ordered.iter().enumerate() {
                tx.execute(
                    "update projects set sort_order = ? where id = ?",
                    (idx as i64, id),
                )?;
            }
            Ok(())
        })
        .map_err(err_str)?;

    let updated = list_active_projects(state)?;
    let mut out = Vec::with_capacity(updated.len());
    for p in &updated {
        let j = project_to_json(p);
        state.broadcast(&json!({ "type": "project.changed", "project": j }));
        out.push(j);
    }
    Ok(Value::Array(out))
}

fn rpc_project_relocate(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let raw_root = req_str(params, "root")?;
    let mut project = require_project(state, id)?;

    let canonical = canonical_path(raw_root);
    if !canonical.exists() || !canonical.is_dir() {
        return Err(format!(
            "directory does not exist: '{}'",
            canonical.to_string_lossy()
        ));
    }
    let root_str = canonical.to_string_lossy().into_owned();

    let others = list_non_deleted_projects(state)?;
    for other in others {
        if other.id != project.id && same_path(&other.root, &root_str) {
            return Err(format!(
                "another project ('{}') already claims '{}'",
                other.name, other.root
            ));
        }
    }

    let (config_val, config_path) = load_project_config(&canonical);
    project.root = root_str;
    project.vcs = detect_vcs(&canonical);
    if config_path.is_some() {
        project.config_json = serde_json::to_string(&config_val).unwrap_or_else(|_| "{}".into());
        project.config_path = config_path.map(|p| p.to_string_lossy().into_owned());
    }
    state.db.update_project(&project).map_err(err_str)?;

    let out = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(out)
}

fn rpc_project_inspect(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let raw_root = req_str(params, "root")?;
    let requested_ws = opt_str(params, "workspaceRoot");
    let ws_loc = opt_str(params, "workspaceLocation");

    let canonical = canonical_path(raw_root);
    let root_str = canonical.to_string_lossy().into_owned();
    let exists = canonical.exists();
    let is_dir = canonical.is_dir();
    let empty = if is_dir {
        is_empty_project_dir(&canonical)
    } else {
        true
    };
    let vcs = if is_dir {
        detect_vcs(&canonical)
    } else {
        "none".to_string()
    };
    let jj_blocked = if which("jj").is_none() {
        Some("'jj' executable is not installed on PATH".to_string())
    } else {
        None
    };

    let already_added = list_non_deleted_projects(state)?
        .into_iter()
        .find(|p| same_path(&p.root, &root_str))
        .map(|p| json!({ "id": p.id, "name": p.name }))
        .unwrap_or(Value::Null);

    let (config_val, config_path) = if is_dir {
        load_project_config(&canonical)
    } else {
        (json!({}), None)
    };
    let has_config = config_path.is_some();
    let config_out = if has_config {
        config_val.clone()
    } else {
        Value::Null
    };

    let suggested_name = suggest_project_name(&canonical, has_config.then_some(&config_val));
    let docs = json!({
        "README.md": is_dir && canonical.join("README.md").is_file(),
        "AGENTS.md": is_dir && canonical.join("AGENTS.md").is_file(),
        "HANDOFF.md": is_dir && canonical.join("HANDOFF.md").is_file(),
    });
    let contributing = if is_dir {
        CONTRIBUTING_PATHS
            .iter()
            .find(|rel| canonical.join(rel).is_file())
            .map(|s| Value::String((*s).to_string()))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let stack = if is_dir {
        detect_stack(&canonical)
    } else {
        Vec::new()
    };
    let proposed_checks = if is_dir {
        propose_checks_for_root(&canonical)
    } else {
        Vec::new()
    };
    let workspace = inspect_workspace_root(state, &canonical, requested_ws, ws_loc, None)?;

    Ok(json!({
        "root": root_str,
        "exists": exists,
        "isDirectory": is_dir,
        "empty": empty,
        "vcs": vcs,
        "jjBlocked": jj_blocked,
        "alreadyAdded": already_added,
        "suggestedName": suggested_name,
        "hasConfig": has_config,
        "config": config_out,
        "docs": docs,
        "contributing": contributing,
        "stack": stack,
        "proposedChecks": proposed_checks,
        "workspace": workspace,
    }))
}

fn rpc_project_workspace_root(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let raw_root = req_str(params, "root")?;
    let requested_ws = opt_str(params, "workspaceRoot");
    let ws_loc = opt_str(params, "workspaceLocation");
    inspect_workspace_root(state, Path::new(raw_root), requested_ws, ws_loc, None)
}

fn rpc_project_doc_templates(params: Option<&Value>) -> Result<Value, String> {
    let raw_root = req_str(params, "root")?;
    let root = canonical_path(raw_root);
    let name = opt_str(params, "name")
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| suggest_project_name(&root, None));
    let landing_target = opt_str(params, "landingTarget").unwrap_or("main");
    let checks: Vec<String> = params
        .and_then(|p| p.get("checks"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let checks_block = if checks.is_empty() {
        "- (none configured yet)".to_string()
    } else {
        checks
            .iter()
            .map(|c| format!("- `{c}`"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let mut docs = Vec::new();
    for doc_name in ORIENTATION_DOCS {
        if root.join(doc_name).is_file() {
            continue;
        }
        let content = match doc_name {
            "README.md" => format!(
                "# {name}\n\nProject overview.\n\n## Checks\n\n{checks_block}\n"
            ),
            "AGENTS.md" => format!(
                "# {name} — Agent Guide\n\n## Checks\n\nRun these and make them pass before you report done:\n\n{checks_block}\n\n## When you commit\n\n- Work on a branch, never directly on `{landing_target}`.\n- One coherent commit per task where it is safe to squash; explain *why*, not *what*.\n"
            ),
            "HANDOFF.md" => format!(
                "# {name} — Handoff\n\nCurrent state: initial setup.\n"
            ),
            _ => continue,
        };
        docs.push(json!({ "name": doc_name, "content": content }));
    }

    Ok(json!({ "docs": docs }))
}

fn rpc_project_create(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let raw_root = req_str(params, "root")?;
    let canonical = canonical_path(raw_root);
    let root_str = canonical.to_string_lossy().into_owned();
    let create_dir = opt_bool(params, "createDirectory").unwrap_or(false);
    let git_init = opt_bool(params, "gitInit").unwrap_or(false);
    let init_vcs = opt_str(params, "initVcs");
    let scaffolding_git = opt_str(params, "scaffoldingGit").unwrap_or("commit");
    let ws_root_req = opt_str(params, "workspaceRoot");
    let ws_loc = opt_str(params, "workspaceLocation");

    let mut warnings: Vec<String> = Vec::new();
    let mut docs_written: Vec<String> = Vec::new();

    if !canonical.exists() {
        if create_dir {
            fs::create_dir_all(&canonical).map_err(err_str)?;
        } else {
            return Err(format!("directory does not exist: '{root_str}'"));
        }
    } else if !canonical.is_dir() {
        return Err(format!("path is not a directory: '{root_str}'"));
    }

    // Check duplicate registration.
    for existing in list_non_deleted_projects(state)? {
        if same_path(&existing.root, &root_str) {
            return Err(format!(
                "project already exists at '{}' ({})",
                existing.root, existing.id
            ));
        }
    }

    // Validate workspace root before mutating anything.
    let ws_report = inspect_workspace_root(state, &canonical, ws_root_req, ws_loc, None)?;
    if !ws_report
        .get("usable")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let note = ws_report
            .get("note")
            .and_then(Value::as_str)
            .unwrap_or("workspace root is not usable");
        return Err(note.to_string());
    }

    // Optional VCS init.
    let desired_vcs = match init_vcs {
        Some(v) => v,
        None if git_init => "git",
        None => "",
    };
    let target_branch = params
        .and_then(|p| p.get("policy"))
        .and_then(|pol| pol.get("landingTarget").or_else(|| pol.get("landing").and_then(|l| l.get("target"))))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("main");

    if (desired_vcs == "git" || desired_vcs == "jj") && !canonical.join(".git").exists() {
        if let Err(err) = git(&canonical, &["init", "-b", target_branch]) {
            warnings.push(format!("git init failed: {err}"));
        }
    }
    if desired_vcs == "jj" && !canonical.join(".jj").exists() {
        if which("jj").is_none() {
            warnings.push("jj executable not found on PATH; initialized git only".to_string());
        } else {
            if let Ok(excluded) = warmstart_vcs::prepare_windows_junction_excludes(&canonical) {
                if !excluded.is_empty() {
                    warnings.push(format!(
                        "Excluded {} Windows directory junction(s) ({}) in .git/info/exclude so jj can snapshot the working copy.",
                        excluded.len(),
                        excluded.join(", ")
                    ));
                }
            }
            let mut cmd = std::process::Command::new("jj");
            cmd.args(["--no-pager", "git", "init", "--colocate", "."])
                .current_dir(&canonical);
            warmstart_os::hide_window(&mut cmd);
            match cmd.output() {
                Ok(out) if out.status.success() => {}
                Ok(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let detail = super::projects::format_migration_error(stderr.trim(), "jj");
                    warnings.push(format!("jj git init --colocate exited {}: {detail}", out.status));
                }
                Err(e) => warnings.push(format!("jj git init failed: {e}")),
            }
        }
    }

    // Build config object merging any existing file, policy patch, checks, and custom workspace root.
    let (mut config_val, existing_cfg_path) = load_project_config(&canonical);
    if !config_val.is_object() {
        config_val = json!({});
    }
    let use_managed = ws_loc == Some("managed")
        || (ws_loc.is_none() && ws_root_req.is_none_or(|s| s.trim().is_empty()));
    if use_managed {
        let obj = config_val.as_object_mut().expect("object");
        let ws_entry = obj.entry("workspaces").or_insert_with(|| json!({}));
        if !ws_entry.is_object() {
            *ws_entry = json!({});
        }
        let ws_obj = ws_entry.as_object_mut().expect("object");
        ws_obj.insert("location".to_string(), Value::String("managed".to_string()));
        ws_obj.remove("root");
    } else if let Some(ws_rel) = ws_report.get("relative").and_then(Value::as_str) {
        let obj = config_val.as_object_mut().expect("object");
        let ws_entry = obj.entry("workspaces").or_insert_with(|| json!({}));
        if !ws_entry.is_object() {
            *ws_entry = json!({});
        }
        let ws_obj = ws_entry.as_object_mut().expect("object");
        ws_obj.remove("location");
        ws_obj.insert("root".to_string(), Value::String(ws_rel.to_string()));
    }
    if let Some(Value::Object(policy_map)) = params.and_then(|p| p.get("policy")) {
        super::projects::apply_project_policy_patch(&canonical, &mut config_val, policy_map)?;
    }
    if let Some(checks_val) = params.and_then(|p| p.get("checks")) {
        let checks = super::projects::sanitize_string_list(checks_val, "checks")?;
        let obj = config_val.as_object_mut().expect("object");
        obj.insert("check".to_string(), json!(checks));
        obj.remove("checks");
    }

    let name = opt_str(params, "name")
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| suggest_project_name(&canonical, Some(&config_val)));

    let config_path = existing_cfg_path.unwrap_or_else(|| canonical.join(".warmstart").join("project.json"));
    let mut written_config_path: Option<String> = None;
    match write_json_atomic(&config_path, &config_val) {
        Ok(()) => written_config_path = Some(config_path.to_string_lossy().into_owned()),
        Err(e) => warnings.push(format!("failed to write project config: {e}")),
    }

    // Write starter docs (unless scaffoldingGit == 'local').
    if scaffolding_git != "local" {
        if let Some(docs_arr) = params.and_then(|p| p.get("docs")).and_then(Value::as_array) {
            for doc in docs_arr {
                let Some(doc_name) = doc.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if !ORIENTATION_DOCS.contains(&doc_name) {
                    warnings.push(format!("ignored unsupported doc template '{doc_name}'"));
                    continue;
                }
                let content = doc.get("content").and_then(Value::as_str).unwrap_or("");
                let dest = canonical.join(doc_name);
                match write_bytes_atomic(&dest, content.as_bytes()) {
                    Ok(()) => docs_written.push(doc_name.to_string()),
                    Err(e) => warnings.push(format!("failed to write {doc_name}: {e}")),
                }
            }
        }
    }

    // Apply scaffoldingGit mode for git repositories.
    if canonical.join(".git").exists() {
        match scaffolding_git {
            "ignore" => {
                let gi_path = canonical.join(".gitignore");
                let mut existing = fs::read_to_string(&gi_path).unwrap_or_default();
                let entry = ".warmstart/project.json";
                if !existing.lines().any(|l| l.trim() == entry) {
                    if !existing.is_empty() && !existing.ends_with('\n') {
                        existing.push('\n');
                    }
                    existing.push_str(entry);
                    existing.push('\n');
                    if let Err(e) = write_bytes_atomic(&gi_path, existing.as_bytes()) {
                        warnings.push(format!("failed to update .gitignore: {e}"));
                    }
                }
            }
            "local" => {
                let exclude_path = canonical.join(".git").join("info").join("exclude");
                let mut existing = fs::read_to_string(&exclude_path).unwrap_or_default();
                let entry = ".warmstart/";
                if !existing.lines().any(|l| l.trim() == entry) {
                    if !existing.is_empty() && !existing.ends_with('\n') {
                        existing.push('\n');
                    }
                    existing.push_str(entry);
                    existing.push('\n');
                    if let Err(e) = write_bytes_atomic(&exclude_path, existing.as_bytes()) {
                        warnings.push(format!("failed to update .git/info/exclude: {e}"));
                    }
                }
            }
            _ => {
                // "commit" — do not force a commit if git user identity is absent; just stage if possible.
            }
        }
    }

    let id = Uuid::new_v4().to_string();
    let vcs = detect_vcs(&canonical);
    let mut project = state
        .db
        .insert_project(&NewProject {
            id,
            name,
            root: root_str,
            vcs,
            created_at: now_ms(),
        })
        .map_err(err_str)?;

    project.config_json = serde_json::to_string(&config_val).unwrap_or_else(|_| "{}".into());
    project.config_path = written_config_path.clone();
    state.db.update_project(&project).map_err(err_str)?;

    let proj_json = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": proj_json }));

    Ok(json!({
        "project": proj_json,
        "configPath": written_config_path,
        "docsWritten": docs_written,
        "warnings": warnings,
    }))
}

fn rpc_project_clone_readiness(state: &RpcState) -> Result<Value, String> {
    let has_git = which("git").is_some();
    let has_gh = which("gh").is_some();
    let fork_blocked = if !has_gh {
        Some("'gh' CLI is not installed on PATH".to_string())
    } else {
        None
    };

    // Most common parent directory among active projects.
    let mut counts: HashMap<String, usize> = HashMap::new();
    for p in list_active_projects(state)? {
        if let Some(parent) = Path::new(&p.root).parent() {
            let key = parent.to_string_lossy().into_owned();
            *counts.entry(key).or_insert(0) += 1;
        }
    }
    let suggested_parent = counts
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(dir, _)| Value::String(dir))
        .unwrap_or(Value::Null);

    Ok(json!({
        "git": has_git,
        "forkBlocked": fork_blocked,
        "suggestedParent": suggested_parent,
    }))
}

fn rpc_project_clone(params: Option<&Value>) -> Result<Value, String> {
    let source = req_str(params, "source")?.trim();
    let raw_root = req_str(params, "root")?.trim();
    let want_fork = opt_bool(params, "fork").unwrap_or(false);

    if source.is_empty() {
        return Err("clone source cannot be empty".to_string());
    }
    let dest = canonical_path(raw_root);
    if dest.exists() {
        if !dest.is_dir() {
            return Err(format!(
                "clone destination '{}' is not a directory",
                dest.to_string_lossy()
            ));
        }
        let empty = fs::read_dir(&dest)
            .map(|mut rd| rd.next().is_none())
            .unwrap_or(false);
        if !empty {
            return Err(format!(
                "clone destination '{}' is not empty",
                dest.to_string_lossy()
            ));
        }
    }

    let parent = dest
        .parent()
        .ok_or_else(|| "clone destination has no parent directory".to_string())?;
    fs::create_dir_all(parent).map_err(err_str)?;

    let mut warnings = Vec::new();
    let dest_str = dest.to_string_lossy().into_owned();
    git(parent, &["clone", source, &dest_str]).map_err(|e| format!("git clone failed: {e}"))?;

    let default_branch = run_git_text(&dest, &["rev-parse", "--abbrev-ref", "HEAD"])
        .filter(|s| !s.is_empty() && s != "HEAD");

    let mut upstream_remote: Option<String> = None;
    let mut upstream: Option<String> = None;
    let mut fork: Option<String> = None;

    if want_fork {
        if which("gh").is_none() {
            warnings.push("'gh' CLI is not installed; cloned without creating a fork.".to_string());
        } else {
            let status = std::process::Command::new("gh")
                .args(["repo", "fork", "--remote=true", "--remote-name=origin"])
                .current_dir(&dest)
                .output();
            match status {
                Ok(out) if out.status.success() => {
                    upstream_remote = Some("upstream".to_string());
                    upstream = extract_github_slug(source);
                    if let Some(origin_url) = run_git_text(&dest, &["remote", "get-url", "origin"]) {
                        fork = extract_github_slug(&origin_url);
                    }
                }
                Ok(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    warnings.push(format!("gh repo fork failed: {stderr}"));
                }
                Err(e) => warnings.push(format!("gh repo fork failed: {e}")),
            }
        }
    }

    Ok(json!({
        "root": dest_str,
        "defaultBranch": default_branch,
        "upstreamRemote": upstream_remote,
        "upstream": upstream,
        "fork": fork,
        "warnings": warnings,
    }))
}

fn extract_github_slug(url_or_slug: &str) -> Option<String> {
    let s = url_or_slug.trim().trim_end_matches('/').trim_end_matches(".git");
    if let Some(rest) = s.strip_prefix("https://github.com/") {
        let mut parts = rest.split('/');
        return Some(format!("{}/{}", parts.next()?, parts.next()?));
    }
    if let Some(rest) = s.strip_prefix("git@github.com:") {
        let mut parts = rest.split('/');
        return Some(format!("{}/{}", parts.next()?, parts.next()?));
    }
    let parts: Vec<&str> = s.split('/').collect();
    if parts.len() == 2 && !parts[0].is_empty() && !parts[1].is_empty() {
        return Some(format!("{}/{}", parts[0], parts[1]));
    }
    None
}

fn rpc_project_make_fork_home(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut project = require_project(state, id)?;
    let root = Path::new(&project.root);
    if !root.join(".git").exists() {
        return Err("project is not a git repository".to_string());
    }

    let remotes = run_git_lines(root, &["remote"]);
    let has_origin = remotes.iter().any(|r| r == "origin");
    let has_upstream = remotes.iter().any(|r| r == "upstream");
    if !has_origin {
        return Err("repository has no 'origin' remote".to_string());
    }
    if !has_upstream {
        return Err("repository has no 'upstream' remote to swap with 'origin'".to_string());
    }

    let origin_url = run_git_text(root, &["remote", "get-url", "origin"])
        .ok_or_else(|| "could not read origin URL".to_string())?;
    let upstream_url = run_git_text(root, &["remote", "get-url", "upstream"])
        .ok_or_else(|| "could not read upstream URL".to_string())?;

    let mut warnings = Vec::new();
    let temp_name = format!("ws-swap-{}", Uuid::new_v4().simple());
    git(root, &["remote", "rename", "origin", &temp_name]).map_err(err_str)?;
    if let Err(e) = git(root, &["remote", "rename", "upstream", "origin"]) {
        let _ = git(root, &["remote", "rename", &temp_name, "origin"]);
        return Err(format!("failed to rename upstream to origin: {e}"));
    }
    if let Err(e) = git(root, &["remote", "rename", &temp_name, "upstream"]) {
        let _ = git(root, &["remote", "rename", "origin", "upstream"]);
        let _ = git(root, &["remote", "rename", &temp_name, "origin"]);
        return Err(format!("failed to rename origin to upstream: {e}"));
    }

    let target = project_landing_target(&project);
    if let Err(e) = git(root, &["fetch", "upstream", &target]) {
        warnings.push(format!("fetch upstream failed: {e}"));
    }

    let mut cfg = parse_config_json(&project);
    let landing = cfg
        .as_object_mut()
        .expect("object")
        .entry("landing")
        .or_insert_with(|| json!({}));
    if !landing.is_object() {
        *landing = json!({});
    }
    landing
        .as_object_mut()
        .expect("object")
        .insert("upstreamRemote".to_string(), Value::String("upstream".to_string()));
    project.config_json = serde_json::to_string(&cfg).map_err(err_str)?;
    state.db.update_project(&project).map_err(err_str)?;

    let proj_json = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": proj_json }));

    let fork_label = extract_github_slug(&upstream_url).unwrap_or(upstream_url);
    let upstream_label = extract_github_slug(&origin_url).unwrap_or(origin_url);

    Ok(json!({
        "project": proj_json,
        "fork": fork_label,
        "upstream": upstream_label,
        "warnings": warnings,
    }))
}

fn rpc_project_sync_upstream(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let project = require_project(state, id)?;
    let root = Path::new(&project.root);
    if !root.join(".git").exists() {
        return Err("project is not a git repository".to_string());
    }

    let upstream_remote = project_upstream_remote(&project);
    let target = project_landing_target(&project);
    let remotes = run_git_lines(root, &["remote"]);
    if !remotes.iter().any(|r| r == &upstream_remote) {
        return Err(format!("remote '{upstream_remote}' is not configured"));
    }

    git(root, &["fetch", &upstream_remote, &target])
        .map_err(|e| format!("git fetch {upstream_remote} {target} failed: {e}"))?;

    let from_ref = format!("{upstream_remote}/{target}");
    let range = format!("{target}..{from_ref}");
    let incoming = run_git_text(root, &["rev-list", "--count", &range])
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);

    let mut fast_forward = true;
    let mut pushed = false;

    if incoming > 0 {
        let current_branch = run_git_text(root, &["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_default();
        if current_branch != target {
            return Err(format!(
                "trunk is on '{current_branch}', expected '{target}' to sync upstream"
            ));
        }
        let dirty = run_git_text(root, &["status", "--porcelain"]).unwrap_or_default();
        if !dirty.is_empty() {
            return Err("trunk has uncommitted changes; commit or stash before syncing".to_string());
        }

        if git(root, &["merge", "--ff-only", &from_ref]).is_err() {
            fast_forward = false;
            git(root, &["merge", "--no-edit", &from_ref])
                .map_err(|e| format!("merge from {from_ref} failed: {e}"))?;
        }

        let finish_policy = parse_config_json(&project)
            .get("finishPolicy")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if finish_policy == "commit-and-push"
            && remotes.iter().any(|r| r == "origin")
            && git(root, &["push", "origin", &target]).is_ok()
        {
            pushed = true;
        }
    }

    let head = run_git_text(root, &["rev-parse", &target]).unwrap_or_default();

    Ok(json!({
        "from": from_ref,
        "into": target,
        "incoming": incoming,
        "head": head,
        "fastForward": fast_forward,
        "pushed": pushed,
    }))
}

fn rpc_project_list_archived(state: &RpcState) -> Result<Value, String> {
    let archived = list_projects_by_sql(
        state,
        "select id from projects where deleted_at is null and archived_at is not null order by archived_at desc, sort_order asc",
    )?;
    Ok(Value::Array(archived.iter().map(project_to_json).collect()))
}

fn rpc_project_write_config(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut project = require_project(state, id)?;
    let cfg = parse_config_json(&project);
    let path = project_config_file_path(&project);
    write_json_atomic(&path, &cfg)?;
    let path_str = path.to_string_lossy().into_owned();
    project.config_path = Some(path_str.clone());
    state.db.update_project(&project).map_err(err_str)?;
    let proj_json = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": proj_json }));
    Ok(json!({ "path": path_str }))
}

fn latest_task_for_session(state: &RpcState, session_id: &str) -> Option<String> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select task_id from runs
                  where session_id = ? and task_id is not null
                  order by (ended_at is null) desc, started_at desc
                  limit 1",
            )?;
            let mut rows = stmt.query((session_id,))?;
            match rows.next()? {
                Some(row) => Ok(row.get::<_, Option<String>>(0)?),
                None => Ok(None),
            }
        })
        .ok()
        .flatten()
}

fn is_terminal_task_status(status: &str) -> bool {
    matches!(status, "completed" | "cancelled" | "failed")
}

fn is_session_ended_state(state: &str) -> bool {
    matches!(
        state,
        "closed" | "exited" | "failed" | "stopped" | "abandoned"
    )
}

struct FlowSessionRow {
    id: String,
    worker_id: String,
    adapter_id: String,
    state: String,
    closed_at: Option<i64>,
}

fn load_session_row(state: &RpcState, session_id: &str) -> Option<FlowSessionRow> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, worker_id, adapter_id, state, closed_at
                   from sessions
                  where id = ?
                  limit 1",
            )?;
            let mut rows = stmt.query((session_id,))?;
            match rows.next()? {
                Some(row) => Ok(Some(FlowSessionRow {
                    id: row.get(0)?,
                    worker_id: row.get(1)?,
                    adapter_id: row.get(2)?,
                    state: row.get(3)?,
                    closed_at: row.get(4)?,
                })),
                None => Ok(None),
            }
        })
        .ok()
        .flatten()
}

fn latest_worker_for_task(state: &RpcState, task_id: &str) -> Option<String> {
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select worker_id from runs
                  where task_id = ? and worker_id is not null
                  order by (ended_at is null) desc, started_at desc, rowid desc
                  limit 1",
            )?;
            let mut rows = stmt.query((task_id,))?;
            match rows.next()? {
                Some(row) => Ok(Some(row.get::<_, String>(0)?)),
                None => Ok(None),
            }
        })
        .ok()
        .flatten()
}

struct ResolvedFlowHolder {
    holding: &'static str,
    task: Task,
    session_id: Option<String>,
    worker_id: Option<String>,
    adapter_id: Option<String>,
}

fn is_task_landing_for_flow(
    state: &RpcState,
    land_holders: &HashSet<String>,
    task_id: &str,
) -> bool {
    state.runtime_tracker.is_task_landing(task_id) || land_holders.contains(task_id)
}

fn resolve_flow_holder(
    state: &RpcState,
    land_holders: &HashSet<String>,
    holder: &str,
) -> Option<ResolvedFlowHolder> {
    if let Some(tid) = holder.strip_prefix("reland:") {
        let task = state
            .db
            .get_task(tid)
            .ok()
            .flatten()
            .filter(|t| !is_terminal_task_status(&t.status))?;
        return Some(ResolvedFlowHolder {
            holding: "landing",
            task,
            session_id: None,
            worker_id: None,
            adapter_id: None,
        });
    }

    if let Some(task) = state.db.get_task(holder).ok().flatten() {
        if is_terminal_task_status(&task.status) {
            return None;
        }
        let holding = if is_task_landing_for_flow(state, land_holders, &task.id) {
            "landing"
        } else {
            "task"
        };
        return Some(ResolvedFlowHolder {
            holding,
            task,
            session_id: None,
            worker_id: None,
            adapter_id: None,
        });
    }

    let sess = load_session_row(state, holder)?;
    let tid = latest_task_for_session(state, &sess.id)?;
    let task = state
        .db
        .get_task(&tid)
        .ok()
        .flatten()
        .filter(|t| !is_terminal_task_status(&t.status))?;
    let ended = sess.closed_at.is_some() || is_session_ended_state(&sess.state);
    let holding = if is_task_landing_for_flow(state, land_holders, &task.id) {
        "landing"
    } else if ended {
        "releasing"
    } else {
        "session"
    };
    Some(ResolvedFlowHolder {
        holding,
        task,
        session_id: Some(sess.id),
        worker_id: Some(sess.worker_id),
        adapter_id: Some(sess.adapter_id),
    })
}

fn holding_rank(holding: &str) -> i64 {
    match holding {
        "session" => 4,
        "landing" => 3,
        "releasing" => 2,
        "task" => 1,
        _ => 0,
    }
}

fn flow_short_label(path: &Path, fallback: &str) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

fn rpc_project_flow(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = req_str(params, "projectId")?;
    let project = require_project(state, project_id)?;
    let root = Path::new(&project.root);
    let root_real = real_canonical_path(root);
    let resource_id = format!("workspace:{}", project.id);
    let trunk_resource_id = format!("trunk:{}", project.id);
    let land_resource_id = format!("land:{}", project.id);

    // Read-only lookup of configured pool members and active claims (newest first).
    let pool_members: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select members_json from resources where id = ?")?;
            let mut rows = stmt.query((&resource_id,))?;
            match rows.next()? {
                Some(row) => {
                    let s: String = row.get(0)?;
                    Ok(serde_json::from_str::<Vec<String>>(&s).unwrap_or_default())
                }
                None => Ok(Vec::new()),
            }
        })
        .map_err(err_str)?;

    let claims: Vec<(Option<String>, String, i64)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select member, holder, acquired_at from resource_claims
                  where resource_id = ? and released_at is null
                  order by acquired_at desc, rowid desc",
            )?;
            let mut rows = stmt.query((&resource_id,))?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ));
            }
            Ok(out)
        })
        .map_err(err_str)?;

    let trunk_claims: Vec<(String, i64)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select holder, acquired_at from resource_claims
                  where resource_id = ? and released_at is null
                  order by acquired_at desc, rowid desc",
            )?;
            let mut rows = stmt.query((&trunk_resource_id,))?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push((row.get::<_, String>(0)?, row.get::<_, i64>(1)?));
            }
            Ok(out)
        })
        .map_err(err_str)?;

    let land_holders: HashSet<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select holder from resource_claims
                  where resource_id = ? and released_at is null",
            )?;
            let mut rows = stmt.query((&land_resource_id,))?;
            let mut set = HashSet::new();
            while let Some(row) = rows.next()? {
                set.insert(row.get::<_, String>(0)?);
            }
            Ok(set)
        })
        .map_err(err_str)?;

    let live_sessions: Vec<(String, String, String, String)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, worker_id, adapter_id, cwd from sessions
                  where project_id = ? and closed_at is null and purpose = 'work'
                    and state not in ('closed', 'exited', 'failed', 'stopped', 'abandoned')
                  order by started_at desc, rowid desc",
            )?;
            let mut rows = stmt.query((&project.id,))?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ));
            }
            Ok(out)
        })
        .map_err(err_str)?;

    let ws_root = project_workspace_root(&project);
    let mut rows: Vec<Value> = Vec::new();

    // Always include trunk row for git and colocated jj projects.
    if project.vcs == "git" || project.vcs == "jj" {
        let trunk_branch = run_git_text(root, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let trunk_sess = live_sessions
            .iter()
            .find(|(_, _, _, cwd)| same_path(real_canonical_path(cwd), &root_real));

        let mut resolved: Option<ResolvedFlowHolder> = None;
        let mut claimed_at: Option<i64> = None;

        for (holder, at) in &trunk_claims {
            if let Some(hit) = resolve_flow_holder(state, &land_holders, holder) {
                resolved = Some(hit);
                claimed_at = Some(*at);
                break;
            }
        }

        // Fallback 1: in-memory trunk lease held by an active task or landing.
        if resolved.is_none() {
            if let Some(tid) = state.runtime_tracker.trunk_holder(&project.id) {
                if let Some(task) = state
                    .db
                    .get_task(&tid)
                    .ok()
                    .flatten()
                    .filter(|t| !is_terminal_task_status(&t.status))
                {
                    let holding = if is_task_landing_for_flow(state, &land_holders, &task.id) {
                        "landing"
                    } else {
                        "task"
                    };
                    resolved = Some(ResolvedFlowHolder {
                        holding,
                        task,
                        session_id: None,
                        worker_id: None,
                        adapter_id: None,
                    });
                }
            }
        }

        // Fallback 2: live session sitting directly on the trunk root.
        if resolved.is_none() {
            if let Some((sid, wid, aid, _)) = trunk_sess {
                if let Some(tid) = latest_task_for_session(state, sid) {
                    if let Some(task) = state
                        .db
                        .get_task(&tid)
                        .ok()
                        .flatten()
                        .filter(|t| !is_terminal_task_status(&t.status))
                    {
                        let holding = if is_task_landing_for_flow(state, &land_holders, &task.id) {
                            "landing"
                        } else {
                            "session"
                        };
                        resolved = Some(ResolvedFlowHolder {
                            holding,
                            task,
                            session_id: Some(sid.clone()),
                            worker_id: Some(wid.clone()),
                            adapter_id: Some(aid.clone()),
                        });
                    }
                }
            }
        }

        let task = resolved.as_ref().map(|r| &r.task);
        let worker_id = resolved
            .as_ref()
            .and_then(|r| r.worker_id.clone())
            .or_else(|| trunk_sess.map(|(_, wid, _, _)| wid.clone()))
            .or_else(|| task.and_then(|t| latest_worker_for_task(state, &t.id)))
            .or_else(|| task.and_then(|t| t.assignee.clone()).filter(|a| a != "human"));
        let worker_obj = worker_id
            .as_deref()
            .and_then(|wid| state.db.get_worker(wid).ok().flatten());
        let adapter_id = resolved
            .as_ref()
            .and_then(|r| r.adapter_id.clone())
            .or_else(|| trunk_sess.map(|(_, _, aid, _)| aid.clone()))
            .or_else(|| worker_obj.as_ref().map(|w| w.adapter_id.clone()));
        let worker_label = worker_obj.map(|w| w.label);
        let session_id = resolved
            .as_ref()
            .and_then(|r| r.session_id.clone())
            .or_else(|| trunk_sess.map(|(sid, _, _, _)| sid.clone()));

        rows.push(json!({
            "path": project.root,
            "label": project_landing_target(&project),
            "kind": "trunk",
            "defaultMode": project_default_workspace_mode(&project),
            "inPool": true,
            "holding": resolved.as_ref().map(|r| r.holding),
            "taskId": task.map(|t| t.id.clone()),
            "taskSeq": task.map(|t| t.seq),
            "taskTitle": task.map(|t| t.title_summary.as_deref().unwrap_or(&t.title).to_string()),
            "taskStatus": task.map(|t| t.status.clone()),
            "workerId": worker_id,
            "workerLabel": worker_label,
            "adapterId": adapter_id,
            "sessionId": session_id,
            "branch": trunk_branch,
            "claimedAt": claimed_at,
        }));
    }

    let mut ordered_members: Vec<(String, PathBuf, bool)> = Vec::new();
    let push_unique = |list: &mut Vec<(String, PathBuf, bool)>, raw: &str, in_pool: bool| {
        let candidate = ws_root.join(raw);
        let cand_real = real_canonical_path(&candidate);
        if !list
            .iter()
            .any(|(_, existing, _)| same_path(real_canonical_path(existing), &cand_real))
        {
            list.push((raw.to_string(), candidate, in_pool));
        }
    };
    for m in &pool_members {
        push_unique(&mut ordered_members, m, true);
    }
    for (m_opt, _, _) in &claims {
        if let Some(m) = m_opt {
            push_unique(&mut ordered_members, m, false);
        }
    }

    for (member, member_path, in_pool) in ordered_members {
        let member_path_str = member_path.to_string_lossy().into_owned();
        let member_real = real_canonical_path(&member_path);
        let sess = live_sessions
            .iter()
            .find(|(_, _, _, cwd)| same_path(real_canonical_path(cwd), &member_real));

        // Walk all open claims on this member newest-first, skipping stale/terminal claims so a
        // leftover claim from a previous closed session never hides a live claim or session.
        let mut resolved: Option<ResolvedFlowHolder> = None;
        let mut claimed_at: Option<i64> = None;
        for (m_opt, holder, at) in &claims {
            let matches = m_opt.as_deref().is_some_and(|raw| {
                let cp = ws_root.join(raw);
                same_path(real_canonical_path(&cp), &member_real)
            });
            if !matches {
                continue;
            }
            if let Some(hit) = resolve_flow_holder(state, &land_holders, holder) {
                resolved = Some(hit);
                claimed_at = Some(*at);
                break;
            }
        }

        // Fallback: live work session sitting in this worktree even if claims were missing or stale.
        if resolved.is_none() {
            if let Some((sid, wid, aid, _)) = sess {
                if let Some(tid) = latest_task_for_session(state, sid) {
                    if let Some(task) = state
                        .db
                        .get_task(&tid)
                        .ok()
                        .flatten()
                        .filter(|t| !is_terminal_task_status(&t.status))
                    {
                        let holding = if is_task_landing_for_flow(state, &land_holders, &task.id) {
                            "landing"
                        } else {
                            "session"
                        };
                        resolved = Some(ResolvedFlowHolder {
                            holding,
                            task,
                            session_id: Some(sid.clone()),
                            worker_id: Some(wid.clone()),
                            adapter_id: Some(aid.clone()),
                        });
                    }
                }
            }
        }

        let task = resolved.as_ref().map(|r| &r.task);
        let branch = if member_path.exists() {
            run_git_text(&member_path, &["rev-parse", "--abbrev-ref", "HEAD"])
                .or_else(|| task.and_then(|t| t.branch.clone()))
        } else {
            task.and_then(|t| t.branch.clone())
        };

        let worker_id = resolved
            .as_ref()
            .and_then(|r| r.worker_id.clone())
            .or_else(|| sess.map(|(_, wid, _, _)| wid.clone()))
            .or_else(|| task.and_then(|t| latest_worker_for_task(state, &t.id)))
            .or_else(|| task.and_then(|t| t.assignee.clone()).filter(|a| a != "human"));
        let worker_obj = worker_id
            .as_deref()
            .and_then(|wid| state.db.get_worker(wid).ok().flatten());
        let adapter_id = resolved
            .as_ref()
            .and_then(|r| r.adapter_id.clone())
            .or_else(|| sess.map(|(_, _, aid, _)| aid.clone()))
            .or_else(|| worker_obj.as_ref().map(|w| w.adapter_id.clone()));
        let worker_label = worker_obj.map(|w| w.label);
        let session_id = resolved
            .as_ref()
            .and_then(|r| r.session_id.clone())
            .or_else(|| sess.map(|(sid, _, _, _)| sid.clone()));

        rows.push(json!({
            "path": member_path_str,
            "label": flow_short_label(&member_path, &member),
            "kind": "worktree",
            "inPool": in_pool,
            "holding": resolved.as_ref().map(|r| r.holding),
            "taskId": task.map(|t| t.id.clone()),
            "taskSeq": task.map(|t| t.seq),
            "taskTitle": task.map(|t| t.title_summary.as_deref().unwrap_or(&t.title).to_string()),
            "taskStatus": task.map(|t| t.status.clone()),
            "workerId": worker_id,
            "workerLabel": worker_label,
            "adapterId": adapter_id,
            "sessionId": session_id,
            "branch": branch,
            "claimedAt": claimed_at,
        }));
    }

    // Single-task deduplication across trunk and worktrees: keep the most authoritative binding
    // (`session` > `landing` > `releasing` > `task`, then newer `claimedAt`) and clear losers.
    let mut best_for_task: HashMap<String, (usize, i128)> = HashMap::new();
    let mut losers: Vec<usize> = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        let Some(tid) = row.get("taskId").and_then(Value::as_str) else {
            continue;
        };
        let rank = row
            .get("holding")
            .and_then(Value::as_str)
            .map(holding_rank)
            .unwrap_or(0) as i128;
        let at = row.get("claimedAt").and_then(Value::as_i64).unwrap_or(0) as i128;
        let score = rank * 100_000_000_000_000i128 + at;
        if let Some((prev_idx, prev_score)) = best_for_task.get(tid).copied() {
            if score >= prev_score {
                losers.push(prev_idx);
                best_for_task.insert(tid.to_string(), (idx, score));
            } else {
                losers.push(idx);
            }
        } else {
            best_for_task.insert(tid.to_string(), (idx, score));
        }
    }
    for idx in losers {
        if let Some(obj) = rows[idx].as_object_mut() {
            obj.insert("holding".to_string(), Value::Null);
            obj.insert("taskId".to_string(), Value::Null);
            obj.insert("taskSeq".to_string(), Value::Null);
            obj.insert("taskTitle".to_string(), Value::Null);
            obj.insert("taskStatus".to_string(), Value::Null);
        }
    }

    Ok(Value::Array(rows))
}

fn rpc_project_pool_sizes(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let project = require_project(state, id)?;

    if let Ok(guard) = pool_size_cache().lock() {
        if let Some(cached) = guard.get(&project.id) {
            if cached.at.elapsed() < POOL_SIZE_CACHE_TTL {
                return Ok(Value::Array(cached.sizes.clone()));
            }
        }
    }

    let ws_root = project_workspace_root(&project);
    let measured_at = now_ms();
    let mut sizes = Vec::new();
    if ws_root.is_dir() {
        if let Ok(rd) = fs::read_dir(&ws_root) {
            let mut entries: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            entries.sort();
            for p in entries {
                let bytes = directory_size_bytes(&p);
                sizes.push(json!({
                    "path": p.to_string_lossy().into_owned(),
                    "bytes": bytes,
                    "measuredAt": measured_at,
                }));
            }
        }
    }

    if let Ok(mut guard) = pool_size_cache().lock() {
        guard.insert(
            project.id.clone(),
            CachedPoolSizes {
                at: Instant::now(),
                sizes: sizes.clone(),
            },
        );
    }

    Ok(Value::Array(sizes))
}

fn active_registered_pool_slots(
    project: &Project,
    ws_root: &Path,
    pool_size: usize,
) -> Option<Vec<PathBuf>> {
    let root = Path::new(&project.root);
    let jj = JjBackend;
    let git_backend = GitBackend;
    let backend: &dyn VcsBackend = if project.vcs == "jj" {
        &jj
    } else if project.vcs == "git" {
        &git_backend
    } else {
        return None;
    };
    let entries = backend.list_workspaces(root).ok()?;
    let ws_root_canon = real_canonical_path(ws_root);
    let mut registered: Vec<(usize, PathBuf)> = entries
        .into_iter()
        .filter_map(|entry| {
            let parent = entry.path.parent()?;
            if !same_path(real_canonical_path(parent), &ws_root_canon) {
                return None;
            }
            let name = entry.path.file_name()?.to_str()?;
            let idx = parse_slot_index(name)?;
            if !backend.is_valid_workspace(&entry.path) {
                return None;
            }
            Some((idx, real_canonical_path(&entry.path)))
        })
        .collect();
    registered.sort_by_key(|(idx, _)| *idx);
    registered.dedup_by(|a, b| a.0 == b.0);
    Some(
        registered
            .into_iter()
            .take(pool_size)
            .map(|(_, path)| path)
            .collect(),
    )
}

fn rpc_project_pool_storage(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id").or_else(|_| req_str(params, "projectId"))?;
    let project = require_project(state, id)?;
    let ws_root = project_workspace_root(&project);
    let pool_size = project_pool_size(&project);
    let measured_at = now_ms();
    let active_slots = active_registered_pool_slots(&project, &ws_root, pool_size);
    let registered_paths: Option<Vec<PathBuf>> = {
        let root = Path::new(&project.root);
        let jj = JjBackend;
        let git_backend = GitBackend;
        let backend: Option<&dyn VcsBackend> = if project.vcs == "jj" {
            Some(&jj)
        } else if project.vcs == "git" {
            Some(&git_backend)
        } else {
            None
        };
        backend.and_then(|b| {
            b.list_workspaces(root).ok().map(|entries| {
                entries
                    .into_iter()
                    .filter(|e| b.is_valid_workspace(&e.path))
                    .map(|e| real_canonical_path(&e.path))
                    .collect()
            })
        })
    };

    let mut members = Vec::new();
    let mut extra_members = Vec::new();
    if ws_root.is_dir() {
        if let Ok(rd) = fs::read_dir(&ws_root) {
            let mut entries: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            entries.sort();
            for p in entries {
                let bytes = directory_size_bytes(&p);
                let item = json!({
                    "path": p.to_string_lossy().into_owned(),
                    "bytes": bytes,
                    "measuredAt": measured_at,
                });
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let is_extra = match (&active_slots, &registered_paths) {
                    (Some(active), Some(reg)) => {
                        let p_canon = real_canonical_path(&p);
                        parse_slot_index(&name).is_some()
                            && reg.iter().any(|rp| same_path(rp, &p_canon))
                            && !active.iter().any(|ap| same_path(ap, &p_canon))
                    }
                    _ => matches!(parse_slot_index(&name), Some(idx) if idx > pool_size),
                };
                if is_extra {
                    extra_members.push(item);
                } else {
                    members.push(item);
                }
            }
        }
    }

    let cow = probe_cow_support(&ws_root, Some(Path::new(&project.root)));
    let cow_json = serde_json::to_value(cow).map_err(err_str)?;

    let (cfg, _cfg_path) = load_project_config(Path::new(&project.root));
    let dep_cfg = cfg
        .get("workspaces")
        .and_then(|w| w.get("dependencyStore"))
        .and_then(Value::as_object);
    let dependency_store = match dep_cfg.and_then(|d| d.get("mode")).and_then(Value::as_str) {
        Some(mode) => {
            let store_dir = state
                .data_dir
                .join("dep-stores")
                .join(&project.id)
                .join(mode);
            let exists = store_dir.is_dir();
            let bytes = if exists {
                Some(directory_size_bytes(&store_dir))
            } else {
                None
            };
            let reason = if exists {
                "shared dependency store measured".to_string()
            } else {
                "configured; store not populated yet".to_string()
            };
            json!({
                "configured": true,
                "mode": mode,
                "storeDir": store_dir.to_string_lossy().into_owned(),
                "bytes": bytes,
                "measuredAt": measured_at,
                "reason": reason,
            })
        }
        None => json!({
            "configured": false,
            "mode": Value::Null,
            "storeDir": Value::Null,
            "bytes": Value::Null,
            "measuredAt": measured_at,
            "reason": "not configured",
        }),
    };

    let loomfs = build_loomfs_storage_status(&project, &ws_root, &cfg);

    Ok(json!({
        "members": members,
        "extraMembers": extra_members,
        "cow": cow_json,
        "dependencyStore": dependency_store,
        "loomfs": loomfs,
    }))
}

fn empty_loomfs_trunk_status(configured: bool, enabled: bool, reason: impl Into<String>) -> Value {
    json!({
        "configured": configured,
        "enabled": enabled,
        "mounted": false,
        "workspaceId": Value::Null,
        "mountPath": Value::Null,
        "mountState": Value::Null,
        "reason": reason.into(),
    })
}

fn build_loomfs_storage_status(project: &Project, ws_root: &Path, cfg: &Value) -> Value {
    let Some(loomfs_cfg) = LoomFsConfig::from_project_config(cfg) else {
        return json!({
            "configured": false,
            "enabled": false,
            "mode": Value::Null,
            "daemonReachable": false,
            "mountMode": Value::Null,
            "mounted": false,
            "workspaceId": Value::Null,
            "writeStats": Value::Null,
            "casBytes": Value::Null,
            "reason": "not configured",
            "trunk": empty_loomfs_trunk_status(false, false, "not configured"),
        });
    };

    let trunk_cfg = loomfs_cfg.trunk.as_ref();
    let trunk_configured = trunk_cfg.is_some();
    let trunk_enabled = trunk_cfg.is_some_and(|t| t.enabled);

    let mode_str = loomfs_cfg.mode.as_str();
    if !loomfs_cfg.enabled {
        let trunk_reason = if trunk_configured {
            "loomfs configured but disabled"
        } else {
            "not configured"
        };
        return json!({
            "configured": true,
            "enabled": false,
            "mode": mode_str,
            "daemonReachable": false,
            "mountMode": Value::Null,
            "mounted": false,
            "workspaceId": Value::Null,
            "writeStats": Value::Null,
            "casBytes": Value::Null,
            "reason": "configured but disabled",
            "trunk": empty_loomfs_trunk_status(trunk_configured, false, trunk_reason),
        });
    }

    let client = match LoomFsClient::from_config(&loomfs_cfg) {
        Ok(c) => c,
        Err(err) => {
            let reason = err.to_string();
            return json!({
                "configured": true,
                "enabled": true,
                "mode": mode_str,
                "daemonReachable": false,
                "mountMode": Value::Null,
                "mounted": false,
                "workspaceId": Value::Null,
                "writeStats": Value::Null,
                "casBytes": Value::Null,
                "reason": reason,
                "trunk": empty_loomfs_trunk_status(trunk_configured, trunk_enabled, reason),
            });
        }
    };

    let doctor = match client.doctor() {
        Ok(d) => d,
        Err(err) => {
            let reason = format!("loomfs daemon unreachable: {err}");
            return json!({
                "configured": true,
                "enabled": true,
                "mode": mode_str,
                "daemonReachable": false,
                "mountMode": Value::Null,
                "mounted": false,
                "workspaceId": Value::Null,
                "writeStats": Value::Null,
                "casBytes": Value::Null,
                "reason": reason,
                "trunk": empty_loomfs_trunk_status(trunk_configured, trunk_enabled, reason),
            });
        }
    };

    let mount_mode = doctor.mount_mode.clone();
    let expected_name = match loomfs_cfg.mode {
        LoomFsMode::Pool => pool_workspace_name(&project.id),
        LoomFsMode::Slot => slot_workspace_name(&project.id, 1),
    };
    let slot_prefix = match loomfs_cfg.mode {
        LoomFsMode::Pool => None,
        LoomFsMode::Slot => {
            let first = slot_workspace_name(&project.id, 1);
            first.strip_suffix("ws1").map(ToOwned::to_owned)
        }
    };

    let workspaces = client.list_workspaces().ok();
    let matched = workspaces.as_deref().and_then(|list| {
        list.iter().find(|ws| {
            if let Some(mp) = ws.mount_path.as_deref() {
                if same_path(mp, ws_root) {
                    return true;
                }
                if loomfs_cfg.mode == LoomFsMode::Slot && within_path(ws_root, mp) {
                    return true;
                }
            }
            if ws.name.as_deref() == Some(expected_name.as_str()) {
                return true;
            }
            if let Some(prefix) = slot_prefix.as_deref() {
                if ws.name.as_deref().is_some_and(|n| n.starts_with(prefix)) {
                    return true;
                }
            }
            false
        })
    });

    let project_root = Path::new(&project.root);
    let expected_trunk_name = trunk_cfg
        .and_then(|t| t.workspace_name.clone())
        .unwrap_or_else(|| trunk_workspace_name(&project.id));
    let matched_trunk = workspaces.as_deref().and_then(|list| {
        list.iter().find(|ws| {
            if let Some(mp) = ws.mount_path.as_deref() {
                if same_path(mp, project_root) {
                    return true;
                }
            }
            if trunk_configured && ws.name.as_deref() == Some(expected_trunk_name.as_str()) {
                return true;
            }
            false
        })
    });
    let trunk_mounted = matched_trunk.is_some_and(|ws| ws.mounted);
    let trunk_workspace_id = matched_trunk.map(|ws| ws.workspace_id.clone());
    let trunk_mount_path = matched_trunk
        .and_then(|ws| ws.mount_path.as_ref())
        .map(|p| p.to_string_lossy().into_owned());
    let trunk_mount_state = matched_trunk.map(|ws| ws.mount_state.clone());
    let trunk_reason = if trunk_mounted {
        if trunk_enabled {
            match mount_mode.as_deref() {
                Some(mm) => format!("mounted ({mm})"),
                None => "mounted".to_string(),
            }
        } else if trunk_configured {
            "mounted; trunk config disabled".to_string()
        } else {
            "mounted; trunk not configured".to_string()
        }
    } else if !trunk_configured {
        "not configured".to_string()
    } else if !trunk_enabled {
        if trunk_workspace_id.is_some() {
            "configured but disabled; workspace registered".to_string()
        } else {
            "configured but disabled".to_string()
        }
    } else if let Some(state) = trunk_mount_state.as_deref() {
        format!("workspace registered in state '{state}'; not currently mounted")
    } else {
        "daemon reachable; trunk not mounted yet".to_string()
    };
    let trunk = json!({
        "configured": trunk_configured,
        "enabled": trunk_enabled,
        "mounted": trunk_mounted,
        "workspaceId": trunk_workspace_id,
        "mountPath": trunk_mount_path,
        "mountState": trunk_mount_state,
        "reason": trunk_reason,
    });

    let mounted = matched.is_some_and(|ws| ws.mounted);
    let workspace_id = matched.map(|ws| ws.workspace_id.clone());

    let stats = client.stats(workspace_id.as_deref()).ok();
    let cas_bytes = stats
        .as_ref()
        .and_then(|s| s.get("cas"))
        .and_then(|c| c.get("total_pack_bytes"))
        .and_then(Value::as_u64);
    let write_stats = stats.as_ref().and_then(|s| {
        s.get("workspace")
            .and_then(|w| w.get("write_stats"))
            .or_else(|| s.get("cas").and_then(|c| c.get("write_accounting")))
            .cloned()
    });

    let reason = if mounted {
        match mount_mode.as_deref() {
            Some(mm) => format!("mounted ({mode_str}, {mm})"),
            None => format!("mounted ({mode_str})"),
        }
    } else if workspace_id.is_some() {
        "workspace registered; not currently mounted".to_string()
    } else {
        "daemon reachable; workspace not mounted yet".to_string()
    };

    json!({
        "configured": true,
        "enabled": true,
        "mode": mode_str,
        "daemonReachable": true,
        "mountMode": mount_mode,
        "mounted": mounted,
        "workspaceId": workspace_id,
        "writeStats": write_stats,
        "casBytes": cas_bytes,
        "reason": reason,
        "trunk": trunk,
    })
}

fn rpc_project_activity(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = req_str(params, "projectId")?;
    let _ = require_project(state, project_id)?;
    let limit = opt_u64(params, "limit").unwrap_or(50).clamp(1, 200) as usize;
    let prices = crate::pricing::snapshot(state);

    let mut events: Vec<(i64, Value)> = Vec::new();

    let tasks: Vec<(String, i64, String, String, i64, i64)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, seq, title, status, created_at, updated_at from tasks
                 where project_id = ? and deleted_at is null",
            )?;
            let mut rows = stmt.query((project_id,))?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ));
            }
            Ok(out)
        })
        .map_err(err_str)?;

    for (tid, seq, title, status, created_at, updated_at) in &tasks {
        events.push((
            *created_at,
            json!({
                "id": format!("filed:{tid}"),
                "taskId": tid,
                "taskSeq": seq,
                "title": title,
                "kind": "filed",
                "at": created_at,
                "status": status,
            }),
        ));
        if status == "completed" {
            let price_usd = prices.price_for_task(tid).and_then(|p| p.usd);
            events.push((
                *updated_at,
                json!({
                    "id": format!("completed:{tid}"),
                    "taskId": tid,
                    "taskSeq": seq,
                    "title": title,
                    "kind": "completed",
                    "at": updated_at,
                    "status": status,
                    "priceUsd": price_usd,
                }),
            ));
        }
    }

    type RunActivityRow = (String, String, i64, String, i64, Option<i64>);
    let runs: Vec<RunActivityRow> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select r.id, r.task_id, t.seq, t.title, r.started_at, r.ended_at
                 from runs r
                 join tasks t on t.id = r.task_id
                 where t.project_id = ? and t.deleted_at is null",
            )?;
            let mut rows = stmt.query((project_id,))?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ));
            }
            Ok(out)
        })
        .map_err(err_str)?;

    for (rid, tid, seq, title, started_at, ended_at) in runs {
        events.push((
            started_at,
            json!({
                "id": format!("run_started:{rid}"),
                "taskId": tid,
                "taskSeq": seq,
                "title": title,
                "kind": "run_started",
                "at": started_at,
            }),
        ));
        if let Some(end) = ended_at {
            let price_usd = prices.run_usd(&rid);
            events.push((
                end,
                json!({
                    "id": format!("run_finished:{rid}"),
                    "taskId": tid,
                    "taskSeq": seq,
                    "title": title,
                    "kind": "run_finished",
                    "at": end,
                    "activeMs": (end - started_at).max(0),
                    "priceUsd": price_usd,
                }),
            ));
        }
    }

    events.sort_by_key(|a| std::cmp::Reverse(a.0));
    events.truncate(limit);
    Ok(Value::Array(events.into_iter().map(|(_, v)| v).collect()))
}

fn rpc_project_propose_checks(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let project = require_project(state, id)?;
    let checks = propose_checks_for_root(Path::new(&project.root));
    Ok(json!({ "checks": checks }))
}

fn rpc_project_set_checks(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let checks = string_array_param(params, "checks")?
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    let mut project = require_project(state, id)?;
    let (mut cfg, _) = super::projects::load_effective_project_config(&project);
    let obj = cfg.as_object_mut().expect("object");
    obj.insert("check".to_string(), json!(checks));
    obj.remove("checks");
    super::projects::write_project_config_atomic(&mut project, &cfg)?;
    state.db.update_project(&project).map_err(err_str)?;
    let out = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(out)
}

fn rpc_project_set_post_landing(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let commands = string_array_param(params, "commands")?
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    let mut project = require_project(state, id)?;
    let (mut cfg, _) = super::projects::load_effective_project_config(&project);
    cfg.as_object_mut()
        .expect("object")
        .insert("postLanding".to_string(), json!(commands));
    super::projects::write_project_config_atomic(&mut project, &cfg)?;
    state.db.update_project(&project).map_err(err_str)?;
    let out = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(out)
}

fn rpc_project_prune_worktrees(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let extras_only = opt_bool(params, "extrasOnly").unwrap_or(false);
    let project = require_project(state, id)?;
    let root = Path::new(&project.root);
    let ws_root = project_workspace_root(&project);
    let pool_size = project_pool_size(&project);
    let resource_id = format!("workspace:{}", project.id);

    let open_claim_members: HashSet<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select member from resource_claims
                 where resource_id = ? and released_at is null and member is not null",
            )?;
            let mut rows = stmt.query((&resource_id,))?;
            let mut set = HashSet::new();
            while let Some(row) = rows.next()? {
                set.insert(row.get::<_, String>(0)?);
            }
            Ok(set)
        })
        .map_err(err_str)?;

    let live_cwds: Vec<String> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select cwd from sessions where project_id = ? and closed_at is null",
            )?;
            let mut rows = stmt.query((&project.id,))?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(row.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .map_err(err_str)?;

    let worktrees = parse_git_worktree_list(root);
    let active_slots = active_registered_pool_slots(&project, &ws_root, pool_size);
    let mut removed: Vec<String> = Vec::new();
    let mut kept: Vec<Value> = Vec::new();

    if !ws_root.is_dir() {
        return Ok(json!({ "removed": removed, "kept": kept }));
    }

    let mut entries: Vec<PathBuf> = fs::read_dir(&ws_root)
        .map_err(err_str)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    entries.sort();

    for entry in entries {
        let entry_canon = real_canonical_path(&entry);
        let entry_str = entry_canon.to_string_lossy().into_owned();
        let name = entry
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();

        if extras_only {
            let is_extra = match &active_slots {
                Some(active) => {
                    parse_slot_index(&name).is_some()
                        && !active.iter().any(|ap| same_path(ap, &entry_canon))
                }
                None => matches!(parse_slot_index(&name), Some(idx) if idx > pool_size),
            };
            if !is_extra {
                kept.push(json!({ "path": entry_str, "reason": "within configured pool size" }));
                continue;
            }
        }

        let is_registered_wt = worktrees
            .iter()
            .any(|(wt_path, _, _)| same_path(wt_path, &entry_canon));
        if !is_registered_wt {
            kept.push(json!({ "path": entry_str, "reason": "not a registered git worktree" }));
            continue;
        }
        if open_claim_members.contains(&name) {
            kept.push(json!({ "path": entry_str, "reason": "open workspace claim" }));
            continue;
        }
        if live_cwds
            .iter()
            .any(|cwd| same_path(real_canonical_path(cwd), &entry_canon))
        {
            kept.push(json!({ "path": entry_str, "reason": "live session in workspace" }));
            continue;
        }
        let dirty = run_git_text(&entry_canon, &["status", "--porcelain"]).unwrap_or_default();
        if !dirty.is_empty() {
            kept.push(json!({ "path": entry_str, "reason": "uncommitted changes" }));
            continue;
        }

        match git(root, &["worktree", "remove", &entry_str]) {
            Ok(_) => removed.push(entry_str),
            Err(e) => {
                let _ = git(root, &["worktree", "prune"]);
                kept.push(json!({ "path": entry_str, "reason": format!("git worktree remove failed: {e}") }));
            }
        }
    }

    Ok(json!({ "removed": removed, "kept": kept }))
}

// ===========================================================================
// looseend.* handlers (8)
// ===========================================================================

fn scan_all_loose_ends(state: &RpcState) -> Result<Vec<LooseEnd>, String> {
    let projects = list_active_projects(state)?;
    let backend = GitBackend;
    let mut all = Vec::new();

    for project in projects {
        if project.vcs != "git" {
            continue;
        }
        let root = Path::new(&project.root);
        if !root.join(".git").exists() {
            continue;
        }
        let target = project_landing_target(&project);
        let ws_root = project_workspace_root(&project);

        let ws_root_real = real_canonical_path(&ws_root);

        // 1. Uncommitted changes inside pooled worktrees.
        for (wt_path, branch, bare) in parse_git_worktree_list(root) {
            if bare {
                continue;
            }
            let wt_str = wt_path.to_string_lossy().into_owned();
            if !within_path(&ws_root_real, &wt_path) {
                continue;
            }
            let dirty_lines = run_git_lines(&wt_path, &["status", "--porcelain"]);
            if !dirty_lines.is_empty() {
                let kind = LooseEndKind::Uncommitted;
                let count = dirty_lines.len();
                all.push(LooseEnd {
                    id: loose_end_id(&project.id, kind, branch.as_deref(), &wt_str),
                    kind,
                    project_id: project.id.clone(),
                    project_name: project.name.clone(),
                    workspace_path: wt_str,
                    branch: branch.clone(),
                    count,
                    url: None,
                    task_seq: branch.as_deref().and_then(task_seq_from_branch),
                    summary: format!("{count} uncommitted file(s) in workspace"),
                });
            }
        }

        // 2. Stashes.
        let stashes = run_git_lines(root, &["stash", "list"]);
        if !stashes.is_empty() {
            let kind = LooseEndKind::Stash;
            let count = stashes.len();
            all.push(LooseEnd {
                id: loose_end_id(&project.id, kind, None, &project.root),
                kind,
                project_id: project.id.clone(),
                project_name: project.name.clone(),
                workspace_path: project.root.clone(),
                branch: None,
                count,
                url: None,
                task_seq: None,
                summary: format!("{count} stash entr{} in repository", if count == 1 { "y" } else { "ies" }),
            });
        }

        // 3. Merged PR deliveries whose local branch still exists.
        let merged_deliveries: Vec<(String, String, String)> = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select branch, url, head_sha from task_deliveries
                     where project_id = ? and state = 'merged' and reconciled_at is null",
                )?;
                let mut rows = stmt.query((&project.id,))?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ));
                }
                Ok(out)
            })
            .unwrap_or_default();

        let mut merged_by_branch: HashMap<String, String> = HashMap::new();
        for (br, url, _) in merged_deliveries {
            merged_by_branch.insert(br, url);
        }

        // 4. Local task branches (`warmstart/t*` or `agentyard/t*`).
        let branches = run_git_lines(root, &["for-each-ref", "--format=%(refname:short)", "refs/heads"]);
        for br in branches {
            if br == target {
                continue;
            }
            let seq = task_seq_from_branch(&br);
            let merged_url = merged_by_branch.get(&br).cloned();
            if seq.is_none() && merged_url.is_none() {
                continue;
            }
            if let Some(url) = merged_url {
                let kind = LooseEndKind::Merged;
                let ahead = commits_only_on(&backend, root, &br, &target, &[]).unwrap_or(0);
                all.push(LooseEnd {
                    id: loose_end_id(&project.id, kind, Some(&br), &project.root),
                    kind,
                    project_id: project.id.clone(),
                    project_name: project.name.clone(),
                    workspace_path: project.root.clone(),
                    branch: Some(br.clone()),
                    count: ahead,
                    url: Some(url),
                    task_seq: seq,
                    summary: format!("branch '{br}' was merged via pull request and can be cleaned up"),
                });
                continue;
            }
            let ahead = match commits_only_on(&backend, root, &br, &target, &[]) {
                Ok(n) => n,
                Err(_) => {
                    let range = format!("{target}..{br}");
                    run_git_text(root, &["rev-list", "--count", &range])
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(0)
                }
            };
            if ahead > 0 {
                let kind = LooseEndKind::Unlanded;
                all.push(LooseEnd {
                    id: loose_end_id(&project.id, kind, Some(&br), &project.root),
                    kind,
                    project_id: project.id.clone(),
                    project_name: project.name.clone(),
                    workspace_path: project.root.clone(),
                    branch: Some(br.clone()),
                    count: ahead,
                    url: None,
                    task_seq: seq,
                    summary: format!("branch '{br}' has {ahead} unlanded commit(s) ahead of '{target}'"),
                });
            } else {
                let kind = LooseEndKind::Stranded;
                all.push(LooseEnd {
                    id: loose_end_id(&project.id, kind, Some(&br), &project.root),
                    kind,
                    project_id: project.id.clone(),
                    project_name: project.name.clone(),
                    workspace_path: project.root.clone(),
                    branch: Some(br.clone()),
                    count: 0,
                    url: None,
                    task_seq: seq,
                    summary: format!("branch '{br}' has 0 unique commits and can be retired"),
                });
            }
        }
    }

    filter_undismissed_loose_ends(&state.db, all).map_err(err_str)
}

fn rpc_looseend_list(state: &RpcState) -> Result<Value, String> {
    let items = scan_all_loose_ends(state)?;
    serde_json::to_value(items).map_err(err_str)
}

fn rpc_looseend_dismiss(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    dismiss_loose_end(&state.db, id, now_ms()).map_err(err_str)?;
    Ok(json!({ "ok": true }))
}

fn rpc_looseend_reclaim(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let p = params.ok_or_else(|| "missing loose end params".to_string())?;
    let project_id = req_str(Some(p), "projectId")?;
    let summary = req_str(Some(p), "summary")?;
    let kind = opt_str(Some(p), "kind").unwrap_or("unlanded");
    let branch = opt_str(Some(p), "branch");
    let workspace_path = opt_str(Some(p), "workspacePath").unwrap_or("");
    let project = require_project(state, project_id)?;

    let title = match branch {
        Some(br) => format!("Reclaim {kind} branch {br}"),
        None => format!("Reclaim {kind} work in {}", project.name),
    };
    let now = now_ms();
    let task = create_task(
        &state.db,
        TaskCreateInput {
            title,
            project_id: Some(project.id),
            branch: branch.map(ToOwned::to_owned),
            ..Default::default()
        },
        now,
    )
    .map_err(err_str)?;

    let body = format!(
        "Loose end reclaimed for review:\n- Kind: {kind}\n- Workspace: {workspace_path}\n- Branch: {}\n- Summary: {summary}",
        branch.unwrap_or("(none)")
    );
    if let Ok(mid) = append_task_message(&state.db, &task.id, "human", &body, None, None, None, now)
    {
        super::tasks::anchor_thread_message(state, &task.id, mid);
    }

    let out = task_to_json(state, &task);
    state.broadcast(&json!({ "type": "task.changed", "task": out }));
    state.nudge_scheduler();
    Ok(out)
}

fn rpc_looseend_delegate_all(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let ids = string_array_param(params, "ids")?;
    let fresh = scan_all_loose_ends(state)?;
    let by_id: HashMap<&str, &LooseEnd> = fresh.iter().map(|e| (e.id.as_str(), e)).collect();

    let mut gone = 0usize;
    let mut grouped: HashMap<String, Vec<&LooseEnd>> = HashMap::new();
    let mut seen = HashSet::new();
    for id in &ids {
        if !seen.insert(id.clone()) {
            continue;
        }
        if let Some(item) = by_id.get(id.as_str()) {
            grouped
                .entry(item.project_id.clone())
                .or_default()
                .push(*item);
        } else {
            gone += 1;
        }
    }

    let mut filed = Vec::new();
    let mut skipped = Vec::new();
    let now = now_ms();

    let mut project_ids: Vec<String> = grouped.keys().cloned().collect();
    project_ids.sort();

    for pid in project_ids {
        let items = &grouped[&pid];
        let project_name = items[0].project_name.clone();

        // Skip projects that already have an open triage task.
        let has_open_triage: bool = state
            .db
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "select 1 from tasks
                     where project_id = ?
                       and deleted_at is null
                       and status not in ('completed', 'failed', 'cancelled')
                       and title like 'Triage loose ends:%'
                     limit 1",
                )?;
                let mut rows = stmt.query((&pid,))?;
                Ok(rows.next()?.is_some())
            })
            .unwrap_or(false);

        if has_open_triage {
            skipped.push(json!({
                "projectName": project_name,
                "reason": "already has an open loose-end triage task",
            }));
            continue;
        }

        let title = format!("Triage loose ends: {} ({})", project_name, items.len());
        let task = create_task(
            &state.db,
            TaskCreateInput {
                title,
                project_id: Some(pid.clone()),
                ..Default::default()
            },
            now,
        )
        .map_err(err_str)?;

        let mut lines = vec![format!(
            "Review and resolve these {} loose end(s) for {}:",
            items.len(),
            project_name
        )];
        for item in items {
            lines.push(format!(
                "- [{}] {} — {}",
                item.kind.as_str(),
                item.branch.as_deref().unwrap_or(&item.workspace_path),
                item.summary
            ));
        }
        if let Ok(mid) = append_task_message(
            &state.db,
            &task.id,
            "human",
            &lines.join("\n"),
            None,
            None,
            None,
            now,
        ) {
            super::tasks::anchor_thread_message(state, &task.id, mid);
        }
        let j = task_to_json(state, &task);
        state.broadcast(&json!({ "type": "task.changed", "task": j }));
        filed.push(j);
    }

    if !filed.is_empty() {
        state.nudge_scheduler();
    }

    Ok(json!({
        "filed": filed,
        "skipped": skipped,
        "gone": gone,
    }))
}

fn rpc_looseend_retire(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = req_str(params, "projectId")?;
    let branch = req_str(params, "branch")?;
    let project = require_project(state, project_id)?;
    let root = Path::new(&project.root);
    let target = project_landing_target(&project);
    let backend = GitBackend;

    if !backend.branch_exists(root, branch).unwrap_or(false) {
        return Ok(json!({
            "deleted": false,
            "reason": format!("branch '{branch}' no longer exists"),
        }));
    }
    let held = held_branches_in_worktrees(root);
    if let Some(wt) = held.get(branch) {
        return Ok(json!({
            "deleted": false,
            "reason": format!("branch '{branch}' is checked out in worktree '{}'", wt.to_string_lossy()),
        }));
    }

    let baseline = landed_ref(&backend, root, &target).unwrap_or_else(|_| target.clone());
    let ahead = commits_only_on(&backend, root, branch, &target, &[])
        .map_err(|e| format!("could not verify commits on '{branch}': {e}"))?;
    if ahead > 0 {
        return Ok(json!({
            "deleted": false,
            "reason": format!("branch '{branch}' has {ahead} commit(s) not on '{baseline}'"),
        }));
    }

    match git(root, &["branch", "-D", "--", branch]) {
        Ok(_) => Ok(json!({ "deleted": true })),
        Err(e) => Ok(json!({ "deleted": false, "reason": e.to_string() })),
    }
}

fn rpc_looseend_cleanup(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = req_str(params, "projectId")?;
    let branch = req_str(params, "branch")?;
    let project = require_project(state, project_id)?;
    let root = Path::new(&project.root);
    let backend = GitBackend;

    if !backend.branch_exists(root, branch).unwrap_or(false) {
        return Ok(json!({
            "deleted": false,
            "reason": format!("branch '{branch}' no longer exists"),
        }));
    }

    let delivery: Option<(String, String)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, head_sha from task_deliveries
                 where project_id = ? and branch = ? and state = 'merged' and reconciled_at is null
                 order by updated_at desc limit 1",
            )?;
            let mut rows = stmt.query((project_id, branch))?;
            match rows.next()? {
                Some(row) => Ok(Some((row.get(0)?, row.get(1)?))),
                None => Ok(None),
            }
        })
        .map_err(err_str)?;

    let Some((delivery_id, merged_head)) = delivery else {
        return Ok(json!({
            "deleted": false,
            "reason": format!("no merged pull request delivery recorded for '{branch}'"),
        }));
    };

    let current_head = run_git_text(root, &["rev-parse", &format!("refs/heads/{branch}")])
        .unwrap_or_default();
    if current_head != merged_head {
        return Ok(json!({
            "deleted": false,
            "reason": format!("local head ({current_head}) no longer matches merged head ({merged_head})"),
        }));
    }

    let held = held_branches_in_worktrees(root);
    if let Some(wt) = held.get(branch) {
        return Ok(json!({
            "deleted": false,
            "reason": format!("branch '{branch}' is checked out in worktree '{}'", wt.to_string_lossy()),
        }));
    }

    match git(root, &["branch", "-D", "--", branch]) {
        Ok(_) => {
            let now = now_ms();
            let _ = state.db.write(|tx| {
                tx.execute(
                    "update task_deliveries set reconciled_at = ?, updated_at = ? where id = ?",
                    (now, now, &delivery_id),
                )?;
                Ok(())
            });
            Ok(json!({ "deleted": true }))
        }
        Err(e) => Ok(json!({ "deleted": false, "reason": e.to_string() })),
    }
}

fn rpc_looseend_delete(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = req_str(params, "projectId")?;
    let branch = req_str(params, "branch")?;
    let confirmed = opt_bool(params, "confirmed").unwrap_or(false);
    let project = require_project(state, project_id)?;
    let root = Path::new(&project.root);
    let target = project_landing_target(&project);
    let backend = GitBackend;

    if !backend.branch_exists(root, branch).unwrap_or(false) {
        return Ok(json!({
            "deleted": false,
            "reason": format!("branch '{branch}' no longer exists"),
        }));
    }
    let held = held_branches_in_worktrees(root);
    if let Some(wt) = held.get(branch) {
        return Ok(json!({
            "deleted": false,
            "reason": format!("branch '{branch}' is checked out in worktree '{}'", wt.to_string_lossy()),
        }));
    }

    let ahead = commits_only_on(&backend, root, branch, &target, &[]).unwrap_or(0);
    if ahead > 0 && !confirmed {
        return Ok(json!({
            "deleted": false,
            "reason": format!(
                "branch '{branch}' has {ahead} unlanded commit(s); explicit confirmation (confirmed: true) is required to delete it"
            ),
        }));
    }

    match git(root, &["branch", "-D", "--", branch]) {
        Ok(_) => Ok(json!({ "deleted": true })),
        Err(e) => Ok(json!({ "deleted": false, "reason": e.to_string() })),
    }
}

fn rpc_looseend_check_merged(state: &RpcState) -> Result<Value, String> {
    let rows: Vec<(String, String, String, String, String)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, project_id, branch, head_sha, state from task_deliveries
                 where reconciled_at is null",
            )?;
            let mut rows = stmt.query(())?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ));
            }
            Ok(out)
        })
        .map_err(err_str)?;

    let checked = rows.len();
    let mut cleaned_up = 0usize;
    let mut kept = 0usize;
    let mut failed = 0usize;
    let backend = GitBackend;

    for (delivery_id, project_id, branch, merged_head, del_state) in rows {
        if del_state != "merged" {
            kept += 1;
            continue;
        }
        let Ok(project) = require_project(state, &project_id) else {
            failed += 1;
            continue;
        };
        let root = Path::new(&project.root);
        if !backend.branch_exists(root, &branch).unwrap_or(false) {
            kept += 1;
            continue;
        }
        let current_head = run_git_text(root, &["rev-parse", &format!("refs/heads/{branch}")])
            .unwrap_or_default();
        if current_head != merged_head || held_branches_in_worktrees(root).contains_key(&branch) {
            kept += 1;
            continue;
        }
        match git(root, &["branch", "-D", "--", &branch]) {
            Ok(_) => {
                let now = now_ms();
                let _ = state.db.write(|tx| {
                    tx.execute(
                        "update task_deliveries set reconciled_at = ?, updated_at = ? where id = ?",
                        (now, now, &delivery_id),
                    )?;
                    Ok(())
                });
                cleaned_up += 1;
            }
            Err(_) => failed += 1,
        }
    }

    Ok(json!({
        "ran": true,
        "checked": checked,
        "cleanedUp": cleaned_up,
        "kept": kept,
        "failed": failed,
    }))
}

// ===========================================================================
// scratchpad.* handlers (3)
// ===========================================================================

fn resolve_scratchpad_target(
    state: &RpcState,
    project_id: Option<&str>,
) -> Result<(PathBuf, Option<String>), String> {
    match project_id {
        None => Ok((
            state.data_dir.join("scratchpads").join("global.md"),
            None,
        )),
        Some(pid) => {
            let project = require_project(state, pid)?;
            let custom_rel: Option<String> = state
                .db
                .read(|conn| {
                    let mut stmt =
                        conn.prepare("select path from scratchpads where project_id = ?")?;
                    let mut rows = stmt.query((pid,))?;
                    match rows.next()? {
                        Some(row) => Ok(Some(row.get::<_, String>(0)?)),
                        None => Ok(None),
                    }
                })
                .map_err(err_str)?;

            if let Some(rel) = custom_rel {
                let full = canonical_path(Path::new(&project.root).join(&rel));
                if !within_path(&project.root, &full) {
                    return Err("configured scratchpad path escapes project root".to_string());
                }
                Ok((full, Some(rel)))
            } else {
                Ok((
                    state
                        .data_dir
                        .join("scratchpads")
                        .join(format!("{pid}.md")),
                    None,
                ))
            }
        }
    }
}

fn read_scratchpad_doc(
    project_id: Option<&str>,
    path: &Path,
    relative_path: Option<&str>,
) -> Result<Value, String> {
    let abs = path.to_string_lossy().into_owned();
    if !path.is_file() {
        return Ok(json!({
            "projectId": project_id,
            "path": abs,
            "relativePath": relative_path,
            "exists": false,
            "text": "",
            "eol": "\n",
            "version": "",
        }));
    }

    let raw = fs::read(path).map_err(err_str)?;
    let version = sha256_hex(&raw)[..16].to_string();
    let content = String::from_utf8_lossy(&raw).into_owned();
    let eol = if content.contains("\r\n") { "\r\n" } else { "\n" };
    let text = content.replace("\r\n", "\n");

    Ok(json!({
        "projectId": project_id,
        "path": abs,
        "relativePath": relative_path,
        "exists": true,
        "text": text,
        "eol": eol,
        "version": version,
    }))
}

fn rpc_scratchpad_get(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = opt_str(params, "projectId");
    let (path, rel) = resolve_scratchpad_target(state, project_id)?;
    read_scratchpad_doc(project_id, &path, rel.as_deref())
}

fn rpc_scratchpad_save(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = opt_str(params, "projectId");
    let text = req_str(params, "text")?;
    let base_version = req_str(params, "baseVersion")?;
    let (path, rel) = resolve_scratchpad_target(state, project_id)?;

    let current = read_scratchpad_doc(project_id, &path, rel.as_deref())?;
    let cur_version = current
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("");
    if cur_version != base_version {
        return Ok(json!({
            "saved": false,
            "doc": current,
        }));
    }

    let eol = current
        .get("eol")
        .and_then(Value::as_str)
        .unwrap_or("\n");
    let normalized = text.replace("\r\n", "\n");
    let out_text = if eol == "\r\n" {
        normalized.replace('\n', "\r\n")
    } else {
        normalized
    };
    write_bytes_atomic(&path, out_text.as_bytes())?;
    let updated = read_scratchpad_doc(project_id, &path, rel.as_deref())?;
    Ok(json!({
        "saved": true,
        "doc": updated,
    }))
}

fn rpc_scratchpad_set_path(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let project_id = req_str(params, "projectId")?;
    let project = require_project(state, project_id)?;
    let raw_path = opt_str(params, "path");

    match raw_path {
        None => {
            state
                .db
                .write(|tx| {
                    tx.execute(
                        "delete from scratchpads where project_id = ?",
                        (project_id,),
                    )?;
                    Ok(())
                })
                .map_err(err_str)?;
        }
        Some(rel_raw) => {
            let trimmed = rel_raw.trim();
            if trimmed.is_empty() {
                return Err("scratchpad path cannot be empty".to_string());
            }
            let rel_path = Path::new(trimmed);
            if rel_path.is_absolute()
                || rel_path
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
            {
                return Err("scratchpad path must stay inside the project root".to_string());
            }
            let ext = rel_path
                .extension()
                .and_then(OsStr::to_str)
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if !matches!(ext.as_str(), "md" | "markdown" | "txt") {
                return Err("scratchpad path must be a .md, .markdown, or .txt file".to_string());
            }
            let full = canonical_path(Path::new(&project.root).join(rel_path));
            if !within_path(&project.root, &full) {
                return Err("scratchpad path escapes project root".to_string());
            }
            let normalized_rel = trimmed.replace('\\', "/");
            let now = now_ms();
            state
                .db
                .write(|tx| {
                    tx.execute(
                        "insert into scratchpads (project_id, path, updated_at)
                         values (?, ?, ?)
                         on conflict(project_id) do update set
                             path = excluded.path,
                             updated_at = excluded.updated_at",
                        (project_id, &normalized_rel, now),
                    )?;
                    Ok(())
                })
                .map_err(err_str)?;
        }
    }

    let (path, rel) = resolve_scratchpad_target(state, Some(project_id))?;
    read_scratchpad_doc(Some(project_id), &path, rel.as_deref())
}

// ===========================================================================
// attachment.* handlers (3)
// ===========================================================================

fn sniff_image_type(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a] {
        return Some(("image/png", "png"));
    }
    if bytes.len() >= 3 && bytes[..3] == [0xff, 0xd8, 0xff] {
        return Some(("image/jpeg", "jpg"));
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some(("image/gif", "gif"));
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(("image/webp", "webp"));
    }
    None
}

fn validate_attachment_filename(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("attachment filename cannot be empty".to_string());
    }
    if trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err("unsafe attachment filename".to_string());
    }
    let clean: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() || clean == "." || clean == ".." {
        return Err("unsafe attachment filename".to_string());
    }
    Ok(clean)
}

struct AttachmentRow<'a> {
    id: &'a str,
    message_id: Option<i64>,
    task_id: Option<&'a str>,
    kind: &'a str,
    media_type: &'a str,
    file: &'a str,
    bytes: i64,
    width: Option<i64>,
    height: Option<i64>,
    created_at: i64,
}

fn attachment_row_to_json(row: AttachmentRow<'_>) -> Value {
    json!({
        "id": row.id,
        "messageId": row.message_id,
        "taskId": row.task_id,
        "kind": row.kind,
        "mediaType": row.media_type,
        "file": row.file,
        "bytes": row.bytes,
        "width": row.width,
        "height": row.height,
        "createdAt": row.created_at,
    })
}

fn rpc_attachment_create(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let data_b64 = req_str(params, "dataBase64")?;
    let declared_mime = req_str(params, "mediaType")?;
    let name_opt = opt_str(params, "name");
    let width = opt_i64(params, "width");
    let height = opt_i64(params, "height");

    let safe_name = match name_opt {
        Some(n) => Some(validate_attachment_filename(n)?),
        None => None,
    };

    // Quick upper-bound check before allocating huge decode buffer.
    if data_b64.len() > (MAX_ATTACHMENT_BYTES * 4) / 3 + 1024 {
        return Err(format!(
            "attachment exceeds maximum size of {} bytes",
            MAX_ATTACHMENT_BYTES
        ));
    }

    let bytes = base64_decode(data_b64)?;
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "attachment exceeds maximum size of {} bytes",
            MAX_ATTACHMENT_BYTES
        ));
    }

    // Never trust declared MIME for images — sniff magic bytes.
    let (kind, media_type, ext) = if let Some((mime, sniff_ext)) = sniff_image_type(&bytes) {
        ("image", mime.to_string(), sniff_ext.to_string())
    } else {
        let ext = safe_name
            .as_deref()
            .and_then(|n| Path::new(n).extension().and_then(OsStr::to_str))
            .map(str::to_ascii_lowercase)
            .filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or_else(|| "bin".to_string());
        let mime = if declared_mime.starts_with("image/") || declared_mime.trim().is_empty() {
            "application/octet-stream".to_string()
        } else {
            declared_mime.trim().to_string()
        };
        ("file", mime, ext)
    };

    let id = Uuid::new_v4().to_string();
    let pending_dir = state.data_dir.join("attachments").join("pending");
    fs::create_dir_all(&pending_dir).map_err(err_str)?;
    let filename = match safe_name {
        Some(n) if kind == "file" => format!("{id}-{n}"),
        _ => format!("{id}.{ext}"),
    };
    let dest = canonical_path(pending_dir.join(filename));
    let attachments_root = canonical_path(state.data_dir.join("attachments"));
    if !within_path(&attachments_root, &dest) {
        return Err("attachment destination escapes attachments directory".to_string());
    }
    write_bytes_atomic(&dest, &bytes)?;

    let file_str = dest.to_string_lossy().into_owned();
    let byte_len = bytes.len() as i64;
    let now = now_ms();

    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into attachments (id, message_id, task_id, kind, media_type, file, bytes, width, height, created_at)
                 values (?, null, null, ?, ?, ?, ?, ?, ?, ?)",
                (&id, kind, &media_type, &file_str, byte_len, width, height, now),
            )?;
            Ok(())
        })
        .map_err(err_str)?;

    Ok(attachment_row_to_json(AttachmentRow {
        id: &id,
        message_id: None,
        task_id: None,
        kind,
        media_type: &media_type,
        file: &file_str,
        bytes: byte_len,
        width,
        height,
        created_at: now,
    }))
}

fn rpc_attachment_folder(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let raw_path = req_str(params, "path")?;
    let canonical = canonical_path(raw_path);
    if !canonical.exists() || !canonical.is_dir() {
        return Err(format!(
            "folder does not exist: '{}'",
            canonical.to_string_lossy()
        ));
    }

    let id = Uuid::new_v4().to_string();
    let file_str = canonical.to_string_lossy().into_owned();
    let now = now_ms();
    let media_type = "inode/directory";

    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into attachments (id, message_id, task_id, kind, media_type, file, bytes, width, height, created_at)
                 values (?, null, null, 'folder', ?, ?, 0, null, null, ?)",
                (&id, media_type, &file_str, now),
            )?;
            Ok(())
        })
        .map_err(err_str)?;

    Ok(attachment_row_to_json(AttachmentRow {
        id: &id,
        message_id: None,
        task_id: None,
        kind: "folder",
        media_type,
        file: &file_str,
        bytes: 0,
        width: None,
        height: None,
        created_at: now,
    }))
}

fn rpc_attachment_read(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    struct OwnedAttachmentRow {
        id: String,
        message_id: Option<i64>,
        task_id: Option<String>,
        kind: String,
        media_type: String,
        file: String,
        bytes: i64,
        width: Option<i64>,
        height: Option<i64>,
        created_at: i64,
    }
    let row: Option<OwnedAttachmentRow> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id, message_id, task_id, kind, media_type, file, bytes, width, height, created_at
                 from attachments where id = ?",
            )?;
            let mut rows = stmt.query((id,))?;
            match rows.next()? {
                Some(r) => Ok(Some(OwnedAttachmentRow {
                    id: r.get(0)?,
                    message_id: r.get(1)?,
                    task_id: r.get(2)?,
                    kind: r.get(3)?,
                    media_type: r.get(4)?,
                    file: r.get(5)?,
                    bytes: r.get(6)?,
                    width: r.get(7)?,
                    height: r.get(8)?,
                    created_at: r.get(9)?,
                })),
                None => Ok(None),
            }
        })
        .map_err(err_str)?;

    let Some(r) = row else {
        return Err(format!("attachment '{id}' not found"));
    };

    let data_base64 = if r.kind == "folder" {
        String::new()
    } else {
        let attachments_root = canonical_path(state.data_dir.join("attachments"));
        let file_canon = canonical_path(&r.file);
        if !within_path(&attachments_root, &file_canon) {
            return Err("attachment file escapes attachments directory".to_string());
        }
        let bytes = fs::read(&file_canon).map_err(err_str)?;
        base64_encode(&bytes)
    };

    Ok(json!({
        "attachment": attachment_row_to_json(AttachmentRow {
            id: &r.id,
            message_id: r.message_id,
            task_id: r.task_id.as_deref(),
            kind: &r.kind,
            media_type: &r.media_type,
            file: &r.file,
            bytes: r.bytes,
            width: r.width,
            height: r.height,
            created_at: r.created_at,
        }),
        "dataBase64": data_base64,
    }))
}
