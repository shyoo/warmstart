//! Project management RPC handlers (`project.*`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_db::{NewProject, Project};
use warmstart_vcs::{
    attach_base_snapshot, ensure_base_snapshot_with_excludes, ensure_pool_mount,
    ensure_slot_mount, ensure_trunk_mount, git, parse_and_validate_loomfs_value,
    pool_workspace_name, prepare_windows_junction_excludes, slot_workspace_name,
    trunk_workspace_name, GitBackend, JjBackend, LoomFsClient, LoomFsConfig, LoomFsMode,
    VcsBackend, WorktreePool,
};

use super::{err_str, opt_bool, opt_str, req_str, RpcState};
use crate::performance::now_ms;

const JJ_MIN_VERSION: (u64, u64, u64) = (0, 46, 0);
const JJ_MAX_ROOT_LENGTH: usize = 106;
const WC_SNAPSHOT_TEMPLATE: &str = r#""{\"sha\":" ++ json(commit_id) ++ ",\"files\":[" ++ diff.files().map(|f| "{\"status\":" ++ json(f.status()) ++ ",\"path\":" ++ json(f.path()) ++ "}").join(",") ++ "]}\n""#;
const LOCAL_BOOKMARK_TEMPLATE: &str = r#"if(!remote, json(self) ++ "\n", "")"#;

pub(crate) fn dispatch(
    state: &RpcState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, String> {
    match method {
        "project.list" => rpc_project_list(state),
        "project.get" => rpc_project_get(state, params),
        "project.add" => rpc_project_add(state, params),
        "project.rename" => rpc_project_rename(state, params),
        "project.archive" => rpc_project_set_archived(state, params, true),
        "project.unarchive" => rpc_project_set_archived(state, params, false),
        "project.delete" => rpc_project_delete(state, params),
        "project.setPolicy" => rpc_project_set_policy(state, params),
        "project.reload" => rpc_project_reload(state, params),
        "project.migrateVcs" => rpc_project_migrate_vcs(state, params),
        other => Err(format!("unknown project method '{other}'")),
    }
}

fn rpc_project_list(state: &RpcState) -> Result<Value, String> {
    let ids = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select id from projects where deleted_at is null and archived_at is null order by sort_order asc, created_at asc",
            )?;
            let mut rows = Vec::new();
            let mut iter = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for item in &mut iter {
                rows.push(item?);
            }
            Ok(rows)
        })
        .map_err(err_str)?;

    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(p) = state.db.get_project(&id).map_err(err_str)? {
            out.push(project_to_json(&p));
        }
    }
    Ok(Value::Array(out))
}

fn rpc_project_get(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let p = state
        .db
        .get_project(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("project '{id}' not found"))?;
    Ok(project_to_json(&p))
}

fn rpc_project_add(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let raw_root = req_str(params, "root")?;
    let canonical = warmstart_os::canonical_path(raw_root);
    let root_str = canonical.to_string_lossy().into_owned();

    let existing_roots = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select id, root from projects where deleted_at is null")?;
            let mut rows = Vec::new();
            let mut iter =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for item in &mut iter {
                rows.push(item?);
            }
            Ok(rows)
        })
        .map_err(err_str)?;

    for (eid, eroot) in existing_roots {
        if warmstart_os::same_path(&eroot, &root_str) {
            return Err(format!("project already exists at '{eroot}' ({eid})"));
        }
    }

    let (mut config_val, config_path) = load_project_config(&canonical);
    let mut patch = serde_json::Map::new();
    if let Some(Value::Object(policy)) = params.and_then(|p| p.get("policy")) {
        for (k, v) in policy {
            patch.insert(k.clone(), v.clone());
        }
    }
    if let Some(loomfs_val) = params.and_then(|p| p.get("loomfs")) {
        patch.insert("loomfs".to_string(), loomfs_val.clone());
    }
    let has_patch = !patch.is_empty();
    let patch_pool_size = if has_patch {
        apply_project_policy_patch(&canonical, &mut config_val, &patch)?.pool_size
    } else {
        None
    };

    let config_name = config_val
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());

    let name = opt_str(params, "name")
        .filter(|s| !s.trim().is_empty())
        .or(config_name)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            canonical
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| root_str.clone())
        });

    let config_vcs = config_val
        .get("vcs")
        .and_then(Value::as_str)
        .filter(|v| matches!(*v, "git" | "jj" | "none"));
    let detected = detect_vcs(&canonical);
    let vcs = opt_str(params, "vcs")
        .map(ToOwned::to_owned)
        .or_else(|| {
            if detected == "none" {
                config_vcs.map(ToOwned::to_owned)
            } else {
                Some(detected)
            }
        })
        .unwrap_or_else(|| "none".to_string());

    let id = opt_str(params, "id")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());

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

    if has_patch {
        write_project_config_atomic(&mut project, &config_val)?;
        state.db.update_project(&project).map_err(err_str)?;
    } else if config_path.is_some() {
        project.config_json = serde_json::to_string(&config_val).unwrap_or_else(|_| "{}".into());
        project.config_path = config_path.map(|p| p.to_string_lossy().into_owned());
        state.db.update_project(&project).map_err(err_str)?;
    }

    if let Some(size) = patch_pool_size {
        sync_workspace_pool_size(state, &project, size)?;
    }

    let json_project = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": json_project }));
    Ok(json_project)
}

fn rpc_project_rename(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let name = req_str(params, "name")?.trim();
    if name.is_empty() {
        return Err("project name cannot be empty".to_string());
    }
    let mut project = state
        .db
        .get_project(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("project '{id}' not found"))?;
    project.name = name.to_string();
    state.db.update_project(&project).map_err(err_str)?;
    let out = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(out)
}

fn rpc_project_set_archived(
    state: &RpcState,
    params: Option<&Value>,
    archived: bool,
) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut project = state
        .db
        .get_project(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("project '{id}' not found"))?;
    if archived {
        let open_count: i64 = state
            .db
            .read(|conn| {
                Ok(conn.query_row(
                    "select count(*) from tasks
                      where project_id = ?
                        and deleted_at is null
                        and status not in ('completed', 'failed', 'cancelled')",
                    (id,),
                    |r| r.get(0),
                )?)
            })
            .map_err(err_str)?;
        if open_count > 0 {
            let noun = if open_count == 1 { "task" } else { "tasks" };
            return Err(format!(
                "cannot archive '{}': {open_count} unfinished {noun} (finish or cancel first)",
                project.name
            ));
        }
    }
    project.archived_at = archived.then(now_ms);
    state.db.update_project(&project).map_err(err_str)?;
    let out = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(out)
}

fn rpc_project_delete(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut project = state
        .db
        .get_project(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("project '{id}' not found"))?;
    project.deleted_at = Some(now_ms());
    state.db.update_project(&project).map_err(err_str)?;
    state.broadcast(&json!({ "type": "project.deleted", "id": id }));
    Ok(json!({ "ok": true }))
}

const FINISH_POLICY_VALUES: &[&str] = &[
    "await-human",
    "commit-only",
    "commit-and-verify",
    "commit-and-merge",
    "commit-and-push",
    "pull-request",
    "custom",
    "report-only",
    "inherit",
];

pub(crate) struct PolicyPatchOutcome {
    pub updated_fields: Vec<String>,
    pub pool_size: Option<usize>,
}

pub(crate) fn sanitize_string_list(val: &Value, field: &str) -> Result<Vec<String>, String> {
    let arr = val
        .as_array()
        .ok_or_else(|| format!("{field} must be an array of strings"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| format!("{field} must contain only strings"))?;
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    Ok(out)
}

pub(crate) fn sanitize_check_groups(val: &Value) -> Result<Option<Vec<Vec<String>>>, String> {
    if val.is_null() {
        return Ok(None);
    }
    let outer = val
        .as_array()
        .ok_or_else(|| "checkGroups must be an array of string arrays or null".to_string())?;
    let mut groups = Vec::new();
    for (idx, stage) in outer.iter().enumerate() {
        let arr = stage.as_array().ok_or_else(|| {
            format!("checkGroups[{idx}] must be an array of strings")
        })?;
        let mut cmds = Vec::new();
        for item in arr {
            let s = item.as_str().ok_or_else(|| {
                format!("checkGroups[{idx}] must contain only strings")
            })?;
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                cmds.push(trimmed.to_string());
            }
        }
        if !cmds.is_empty() {
            groups.push(cmds);
        }
    }
    if groups.is_empty() {
        Ok(None)
    } else {
        Ok(Some(groups))
    }
}

pub(crate) fn load_effective_project_config(project: &Project) -> (Value, Option<PathBuf>) {
    if let Some(ref cp) = project.config_path {
        let trimmed = cp.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            if candidate.is_file() {
                if let Ok(raw) = std::fs::read_to_string(&candidate) {
                    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                        if val.is_object() {
                            return (val, Some(candidate));
                        }
                    }
                }
            }
        }
    }
    let (disk_val, disk_path) = load_project_config(Path::new(&project.root));
    if disk_path.is_some() && disk_val.is_object() {
        return (disk_val, disk_path);
    }
    let fallback = match serde_json::from_str::<Value>(&project.config_json) {
        Ok(val) if val.is_object() => val,
        _ => json!({}),
    };
    (fallback, None)
}

pub(crate) fn write_project_config_atomic(
    project: &mut Project,
    config: &Value,
) -> Result<PathBuf, String> {
    let cfg_path = project
        .config_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&project.root).join(".warmstart").join("project.json"));

    let mut to_write = match config {
        Value::Object(map) => Value::Object(map.clone()),
        _ => json!({}),
    };
    if let Some(obj) = to_write.as_object_mut() {
        obj.entry("schema_version".to_string())
            .or_insert_with(|| json!(1));
    }

    if let Some(parent) = cfg_path.parent() {
        std::fs::create_dir_all(parent).map_err(err_str)?;
    }
    let mut text = serde_json::to_string_pretty(&to_write).map_err(err_str)?;
    text.push('\n');
    let tmp = cfg_path.with_extension(format!(
        "{}.tmp-{}",
        cfg_path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or("json"),
        Uuid::new_v4().simple()
    ));
    std::fs::write(&tmp, text.as_bytes()).map_err(err_str)?;
    if let Err(err) = std::fs::rename(&tmp, &cfg_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.to_string());
    }

    project.config_json = serde_json::to_string(&to_write).map_err(err_str)?;
    project.config_path = Some(cfg_path.to_string_lossy().into_owned());
    Ok(cfg_path)
}

fn ensure_obj<'a>(
    root: &'a mut serde_json::Map<String, Value>,
    key: &str,
) -> &'a mut serde_json::Map<String, Value> {
    let entry = root.entry(key.to_string()).or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    entry.as_object_mut().expect("object guaranteed")
}

fn remove_if_empty_obj(root: &mut serde_json::Map<String, Value>, key: &str) {
    if root
        .get(key)
        .and_then(Value::as_object)
        .is_some_and(serde_json::Map::is_empty)
    {
        root.remove(key);
    }
}

fn push_unique_field(fields: &mut Vec<String>, field: &str) {
    if !fields.iter().any(|f| f == field) {
        fields.push(field.to_string());
    }
}

pub(crate) fn apply_project_policy_patch(
    project_root: &Path,
    config: &mut Value,
    patch: &serde_json::Map<String, Value>,
) -> Result<PolicyPatchOutcome, String> {
    if !config.is_object() {
        *config = json!({});
    }
    let obj = config.as_object_mut().expect("object guaranteed");
    apply_project_policy_patch_obj(project_root, obj, patch)
}

fn apply_project_policy_patch_obj(
    project_root: &Path,
    obj: &mut serde_json::Map<String, Value>,
    patch: &serde_json::Map<String, Value>,
) -> Result<PolicyPatchOutcome, String> {
    let mut outcome = PolicyPatchOutcome {
        updated_fields: Vec::new(),
        pool_size: None,
    };

    for (k, v) in patch {
        match k.as_str() {
            "id" => continue,
            "policy" => {
                if let Some(nested) = v.as_object() {
                    let sub = apply_project_policy_patch_obj(project_root, obj, nested)?;
                    for f in sub.updated_fields {
                        push_unique_field(&mut outcome.updated_fields, &f);
                    }
                    if sub.pool_size.is_some() {
                        outcome.pool_size = sub.pool_size;
                    }
                }
            }
            "finish" | "finishPolicy" => {
                let val = v
                    .as_str()
                    .map(str::trim)
                    .filter(|s| FINISH_POLICY_VALUES.contains(s))
                    .ok_or_else(|| {
                        format!(
                            "{k} must be one of: {}",
                            FINISH_POLICY_VALUES.join(", ")
                        )
                    })?;
                let landing = ensure_obj(obj, "landing");
                landing.insert("finish".to_string(), json!(val));
                landing.remove("strategy");
                obj.remove("finishPolicy");
                push_unique_field(&mut outcome.updated_fields, "landing.finish");
            }
            "landingTarget" => {
                let val = v
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "landingTarget must be a non-empty string".to_string())?;
                ensure_obj(obj, "landing").insert("target".to_string(), json!(val));
                obj.remove("landingTarget");
                push_unique_field(&mut outcome.updated_fields, "landing.target");
            }
            "pushRemote" => {
                if v.is_null() {
                    if let Some(landing) = obj.get_mut("landing").and_then(Value::as_object_mut) {
                        landing.remove("pushRemote");
                    }
                    remove_if_empty_obj(obj, "landing");
                } else {
                    let s = v
                        .as_str()
                        .ok_or_else(|| "pushRemote must be a string or null".to_string())?
                        .trim();
                    if s.is_empty() || s == "origin" {
                        if let Some(landing) = obj.get_mut("landing").and_then(Value::as_object_mut) {
                            landing.remove("pushRemote");
                        }
                        remove_if_empty_obj(obj, "landing");
                    } else {
                        ensure_obj(obj, "landing").insert("pushRemote".to_string(), json!(s));
                    }
                }
                push_unique_field(&mut outcome.updated_fields, "landing.pushRemote");
            }
            "upstreamRemote" => {
                if v.is_null() {
                    if let Some(landing) = obj.get_mut("landing").and_then(Value::as_object_mut) {
                        landing.remove("upstreamRemote");
                    }
                    remove_if_empty_obj(obj, "landing");
                } else {
                    let s = v
                        .as_str()
                        .ok_or_else(|| "upstreamRemote must be a string or null".to_string())?
                        .trim();
                    if s == "origin" {
                        return Err("upstreamRemote cannot be 'origin'".to_string());
                    }
                    if s.is_empty() {
                        if let Some(landing) = obj.get_mut("landing").and_then(Value::as_object_mut) {
                            landing.remove("upstreamRemote");
                        }
                        remove_if_empty_obj(obj, "landing");
                    } else {
                        ensure_obj(obj, "landing").insert("upstreamRemote".to_string(), json!(s));
                    }
                }
                push_unique_field(&mut outcome.updated_fields, "landing.upstreamRemote");
            }
            "forkOnly" => {
                if v.is_null() {
                    if let Some(landing) = obj.get_mut("landing").and_then(Value::as_object_mut) {
                        landing.remove("forkOnly");
                    }
                    remove_if_empty_obj(obj, "landing");
                } else {
                    let list = sanitize_string_list(v, "forkOnly")?;
                    if list.is_empty() {
                        if let Some(landing) = obj.get_mut("landing").and_then(Value::as_object_mut) {
                            landing.remove("forkOnly");
                        }
                        remove_if_empty_obj(obj, "landing");
                    } else {
                        ensure_obj(obj, "landing").insert("forkOnly".to_string(), json!(list));
                    }
                }
                push_unique_field(&mut outcome.updated_fields, "landing.forkOnly");
            }
            "finishInstruction" => {
                if v.is_null() {
                    if let Some(landing) = obj.get_mut("landing").and_then(Value::as_object_mut) {
                        landing.remove("finishInstruction");
                    }
                    remove_if_empty_obj(obj, "landing");
                } else {
                    let s = v
                        .as_str()
                        .ok_or_else(|| "finishInstruction must be a string or null".to_string())?
                        .trim();
                    if s.is_empty() {
                        if let Some(landing) = obj.get_mut("landing").and_then(Value::as_object_mut) {
                            landing.remove("finishInstruction");
                        }
                        remove_if_empty_obj(obj, "landing");
                    } else {
                        ensure_obj(obj, "landing")
                            .insert("finishInstruction".to_string(), json!(s));
                    }
                }
                push_unique_field(&mut outcome.updated_fields, "landing.finishInstruction");
            }
            "sessionShare" => {
                let val = v
                    .as_str()
                    .filter(|s| matches!(*s, "on" | "off" | "inherit"))
                    .ok_or_else(|| "sessionShare must be 'on', 'off', or 'inherit'".to_string())?;
                ensure_obj(obj, "session").insert("share".to_string(), json!(val));
                push_unique_field(&mut outcome.updated_fields, "session.share");
            }
            "completion" => {
                let val = v
                    .as_str()
                    .filter(|s| matches!(*s, "autonomous" | "checkpointed" | "inherit"))
                    .ok_or_else(|| {
                        "completion must be 'autonomous', 'checkpointed', or 'inherit'".to_string()
                    })?;
                ensure_obj(obj, "session").insert("completion".to_string(), json!(val));
                push_unique_field(&mut outcome.updated_fields, "session.completion");
            }
            "epoch" => {
                let cleaned = crate::runtime::epoch::sanitize_project_epoch_policy(v)?;
                if let Some(val) = cleaned {
                    ensure_obj(obj, "session").insert("epoch".to_string(), val);
                } else {
                    if let Some(session) = obj.get_mut("session").and_then(Value::as_object_mut) {
                        session.remove("epoch");
                    }
                    remove_if_empty_obj(obj, "session");
                }
                push_unique_field(&mut outcome.updated_fields, "session.epoch");
            }
            "workspaceMode" => {
                let val = v
                    .as_str()
                    .filter(|s| matches!(*s, "worktree" | "trunk"))
                    .ok_or_else(|| "workspaceMode must be 'worktree' or 'trunk'".to_string())?;
                if val == "worktree" {
                    if let Some(ws) = obj.get_mut("workspaces").and_then(Value::as_object_mut) {
                        ws.remove("mode");
                    }
                    remove_if_empty_obj(obj, "workspaces");
                } else {
                    ensure_obj(obj, "workspaces").insert("mode".to_string(), json!(val));
                }
                push_unique_field(&mut outcome.updated_fields, "workspaces.mode");
            }
            "poolSize" => {
                let n = v
                    .as_u64()
                    .ok_or_else(|| "poolSize must be an integer between 0 and 32".to_string())?;
                if n > 32 {
                    return Err("poolSize must be an integer between 0 and 32".to_string());
                }
                outcome.pool_size = Some(n as usize);
                ensure_obj(obj, "workspaces").insert("poolSize".to_string(), json!(n));
                obj.remove("poolSize");
                push_unique_field(&mut outcome.updated_fields, "workspaces.poolSize");
            }
            "workspaceLocation" => {
                let val = v
                    .as_str()
                    .filter(|s| matches!(*s, "managed" | "custom"))
                    .ok_or_else(|| "workspaceLocation must be 'managed' or 'custom'".to_string())?;
                if val == "managed" {
                    let ws = ensure_obj(obj, "workspaces");
                    ws.insert("location".to_string(), json!("managed"));
                    ws.remove("root");
                } else {
                    if let Some(ws) = obj.get_mut("workspaces").and_then(Value::as_object_mut) {
                        ws.remove("location");
                    }
                    remove_if_empty_obj(obj, "workspaces");
                }
                push_unique_field(&mut outcome.updated_fields, "workspaces.location");
            }
            "workspaceRoot" => {
                if v.is_null() {
                    if let Some(ws) = obj.get_mut("workspaces").and_then(Value::as_object_mut) {
                        ws.remove("root");
                    }
                    remove_if_empty_obj(obj, "workspaces");
                    obj.remove("workspaceRoot");
                } else {
                    let raw = v
                        .as_str()
                        .ok_or_else(|| "workspaceRoot must be a string or null".to_string())?
                        .trim();
                    if raw.is_empty() {
                        if let Some(ws) = obj.get_mut("workspaces").and_then(Value::as_object_mut) {
                            ws.remove("root");
                        }
                        remove_if_empty_obj(obj, "workspaces");
                        obj.remove("workspaceRoot");
                    } else {
                        let canonical_root = warmstart_os::canonical_path(project_root);
                        let p = Path::new(raw);
                        let rel = if p.is_absolute() {
                            let canonical_target = warmstart_os::canonical_path(p);
                            if warmstart_os::within_path(&canonical_root, &canonical_target) {
                                return Err(
                                    "workspaceRoot cannot be inside the project directory"
                                        .to_string(),
                                );
                            }
                            super::projects_ext::relative_forward_path(
                                &canonical_root,
                                &canonical_target,
                            )
                            .ok_or_else(|| {
                                "workspaceRoot must be on the same drive as the project root"
                                    .to_string()
                            })?
                        } else {
                            let canonical_target =
                                warmstart_os::canonical_path(canonical_root.join(p));
                            if warmstart_os::within_path(&canonical_root, &canonical_target) {
                                return Err(
                                    "workspaceRoot cannot be inside the project directory"
                                        .to_string(),
                                );
                            }
                            raw.replace('\\', "/")
                        };
                        let ws = ensure_obj(obj, "workspaces");
                        ws.insert("root".to_string(), json!(rel));
                        if ws.get("location").and_then(Value::as_str) == Some("managed") {
                            ws.remove("location");
                        }
                        obj.remove("workspaceRoot");
                    }
                }
                push_unique_field(&mut outcome.updated_fields, "workspaces.root");
            }
            "pruneOnRelease" => {
                if v.is_null() {
                    if let Some(ws) = obj.get_mut("workspaces").and_then(Value::as_object_mut) {
                        ws.remove("pruneOnRelease");
                    }
                    remove_if_empty_obj(obj, "workspaces");
                } else {
                    let list = sanitize_string_list(v, "pruneOnRelease")?;
                    if list.is_empty() {
                        if let Some(ws) = obj.get_mut("workspaces").and_then(Value::as_object_mut) {
                            ws.remove("pruneOnRelease");
                        }
                        remove_if_empty_obj(obj, "workspaces");
                    } else {
                        ensure_obj(obj, "workspaces")
                            .insert("pruneOnRelease".to_string(), json!(list));
                    }
                }
                push_unique_field(&mut outcome.updated_fields, "workspaces.pruneOnRelease");
            }
            "dependencyStore" => {
                let empty = v.is_null()
                    || v.as_object().is_some_and(|o| {
                        o.get("mode")
                            .and_then(Value::as_str)
                            .is_none_or(|m| m.trim().is_empty() || m == "off")
                    });
                if empty {
                    if let Some(ws) = obj.get_mut("workspaces").and_then(Value::as_object_mut) {
                        ws.remove("dependencyStore");
                    }
                    remove_if_empty_obj(obj, "workspaces");
                } else {
                    ensure_obj(obj, "workspaces")
                        .insert("dependencyStore".to_string(), v.clone());
                }
                push_unique_field(&mut outcome.updated_fields, "workspaces.dependencyStore");
            }
            "cow" => {
                let has_enabled = v.get("enabled").and_then(Value::as_bool) == Some(true);
                let has_seeds = v
                    .get("seedPaths")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
                if v.is_null() || (!has_enabled && !has_seeds) {
                    if let Some(ws) = obj.get_mut("workspaces").and_then(Value::as_object_mut) {
                        ws.remove("cow");
                    }
                    remove_if_empty_obj(obj, "workspaces");
                } else {
                    ensure_obj(obj, "workspaces").insert("cow".to_string(), v.clone());
                }
                push_unique_field(&mut outcome.updated_fields, "workspaces.cow");
            }
            "loomfs" => {
                match parse_and_validate_loomfs_value(v).map_err(err_str)? {
                    None => {
                        if let Some(ws) = obj.get_mut("workspaces").and_then(Value::as_object_mut) {
                            ws.remove("loomfs");
                        }
                        remove_if_empty_obj(obj, "workspaces");
                    }
                    Some(cfg) => {
                        let normalized = serde_json::to_value(cfg).map_err(err_str)?;
                        ensure_obj(obj, "workspaces").insert("loomfs".to_string(), normalized);
                    }
                }
                push_unique_field(&mut outcome.updated_fields, "workspaces.loomfs");
            }
            "prepare" => {
                if v.is_null() {
                    obj.remove("prepare");
                } else {
                    let list = sanitize_string_list(v, "prepare")?;
                    if list.is_empty() {
                        obj.remove("prepare");
                    } else {
                        obj.insert("prepare".to_string(), json!(list));
                    }
                }
                push_unique_field(&mut outcome.updated_fields, "prepare");
            }
            "quotaAutoResume" => {
                let enabled = v
                    .as_bool()
                    .ok_or_else(|| "quotaAutoResume must be a boolean".to_string())?;
                if enabled {
                    if let Some(quota) = obj.get_mut("quota").and_then(Value::as_object_mut) {
                        quota.remove("autoResume");
                    }
                    remove_if_empty_obj(obj, "quota");
                } else {
                    ensure_obj(obj, "quota").insert("autoResume".to_string(), json!(false));
                }
                obj.remove("quotaAutoResume");
                push_unique_field(&mut outcome.updated_fields, "quota.autoResume");
            }
            "promptOrientation" => {
                let val = v
                    .as_str()
                    .filter(|s| matches!(*s, "auto" | "off"))
                    .ok_or_else(|| "promptOrientation must be 'auto' or 'off'".to_string())?;
                if val == "auto" {
                    if let Some(prompt) = obj.get_mut("prompt").and_then(Value::as_object_mut) {
                        prompt.remove("orientation");
                    }
                    remove_if_empty_obj(obj, "prompt");
                } else {
                    ensure_obj(obj, "prompt").insert("orientation".to_string(), json!("off"));
                }
                obj.remove("promptOrientation");
                push_unique_field(&mut outcome.updated_fields, "prompt.orientation");
            }
            "promptSeed" => {
                if v.is_null() {
                    if let Some(prompt) = obj.get_mut("prompt").and_then(Value::as_object_mut) {
                        prompt.remove("seed");
                    }
                    remove_if_empty_obj(obj, "prompt");
                } else {
                    let s = v
                        .as_str()
                        .ok_or_else(|| "promptSeed must be a string or null".to_string())?
                        .trim();
                    if s.is_empty() {
                        if let Some(prompt) = obj.get_mut("prompt").and_then(Value::as_object_mut) {
                            prompt.remove("seed");
                        }
                        remove_if_empty_obj(obj, "prompt");
                    } else {
                        ensure_obj(obj, "prompt").insert("seed".to_string(), json!(s));
                    }
                }
                obj.remove("promptSeed");
                push_unique_field(&mut outcome.updated_fields, "prompt.seed");
            }
            "checkGroups" => {
                if let Some(groups) = sanitize_check_groups(v)? {
                    obj.insert("checkGroups".to_string(), json!(groups));
                } else {
                    obj.remove("checkGroups");
                }
                push_unique_field(&mut outcome.updated_fields, "checkGroups");
            }
            _ => {
                obj.insert(k.clone(), v.clone());
                push_unique_field(&mut outcome.updated_fields, k);
            }
        }
    }

    Ok(outcome)
}

pub(crate) fn sync_workspace_pool_size(
    state: &RpcState,
    project: &Project,
    size: usize,
) -> Result<(), String> {
    if size == 0 {
        let resource_id = format!("workspace:{}", project.id);
        let label = format!("{} workspaces", project.name);
        let pool_dir = project_pool_dir(project);
        let meta_json = serde_json::to_string(&json!({
            "vcs": project.vcs,
            "root": pool_dir.to_string_lossy(),
        }))
        .unwrap_or_else(|_| "{}".into());
        state
            .db
            .write(|tx| {
                tx.execute(
                    "insert into resources (id, project_id, kind, label, capacity, members_json, meta_json)
                     values (?, ?, 'workspace', ?, 0, '[]', ?)
                     on conflict(id) do update set
                         capacity = 0,
                         members_json = '[]',
                         meta_json = excluded.meta_json,
                         label = excluded.label",
                    (&resource_id, &project.id, &label, &meta_json),
                )?;
                Ok(())
            })
            .map_err(err_str)?;
        return Ok(());
    }
    ensure_workspace_pool(state, project, size)
}

fn rpc_project_set_policy(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut project = state
        .db
        .get_project(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("project '{id}' not found"))?;

    let (mut config, _) = load_effective_project_config(&project);
    let pool_size = if let Some(Value::Object(map)) = params {
        let outcome = apply_project_policy_patch(Path::new(&project.root), &mut config, map)?;
        outcome.pool_size
    } else {
        None
    };

    write_project_config_atomic(&mut project, &config)?;
    state.db.update_project(&project).map_err(err_str)?;

    if let Some(size) = pool_size {
        sync_workspace_pool_size(state, &project, size)?;
    }

    let out = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(out)
}

pub(crate) fn project_pool_dir(project: &Project) -> PathBuf {
    let config: Value = serde_json::from_str(&project.config_json).unwrap_or_else(|_| json!({}));
    let configured = config
        .get("workspaces")
        .and_then(|w| w.get("root"))
        .and_then(Value::as_str)
        .or_else(|| config.get("workspaceRoot").and_then(Value::as_str));
    if let Some(rel_or_abs) = configured.filter(|s| !s.trim().is_empty()) {
        let p = Path::new(rel_or_abs);
        if p.is_absolute() {
            return warmstart_os::normalize_lexical_path(p);
        }
        return warmstart_os::normalize_lexical_path(Path::new(&project.root).join(p));
    }
    // Keep exact spelling of `project.root` (avoiding Windows 8.3 expansion) so git worktree
    // paths match `runtime/prompt_dispatch.rs`.
    PathBuf::from(format!("{}_workspaces", project.root))
}

pub(crate) fn project_loomfs_config(project: &Project) -> Option<LoomFsConfig> {
    let config: Value = serde_json::from_str(&project.config_json).unwrap_or_else(|_| json!({}));
    LoomFsConfig::from_project_config(&config)
}

pub(crate) fn project_loomfs_slot_subdir(project: &Project) -> Option<&'static str> {
    let cfg = project_loomfs_config(project)?;
    if cfg.enabled {
        cfg.slot_subdir()
    } else {
        None
    }
}

/// Ensure LoomFS mounts are ready when `workspaces.loomfs.enabled == true`.
///
/// Returns `Ok(None)` immediately with zero subprocess calls when omitted/disabled or Mode A
/// (pool root mount); returns `Ok(Some("ws"))` when Mode B per-slot container mounts are ready.
pub(crate) fn prepare_loomfs_pool(
    project: &Project,
    pool_dir: &Path,
    pool_size: usize,
    base: &str,
) -> Result<Option<&'static str>, String> {
    let Some(cfg) = project_loomfs_config(project).filter(|c| c.enabled) else {
        return Ok(None);
    };
    let cfg = cfg.validate().map_err(err_str)?;
    let client = LoomFsClient::from_config(&cfg).map_err(err_str)?;
    if let Some(trunk) = cfg.trunk.as_ref().filter(|t| t.enabled) {
        let trunk_ws_name = trunk
            .workspace_name
            .clone()
            .unwrap_or_else(|| trunk_workspace_name(&project.id));
        ensure_trunk_mount(&client, &trunk_ws_name, Path::new(&project.root), &cfg)
            .map_err(err_str)?;
    }
    match cfg.mode {
        LoomFsMode::Pool => {
            let ws_name = pool_workspace_name(&project.id);
            ensure_pool_mount(&client, &ws_name, pool_dir, pool_size, &cfg).map_err(err_str)?;
            Ok(None)
        }
        LoomFsMode::Slot => {
            if project.vcs != "git" {
                return Err(format!(
                    "workspaces.loomfs.mode 'slot' (Mode B zero-checkout) requires a git project, got '{}'",
                    project.vcs
                ));
            }
            let root = Path::new(&project.root);
            let mut extra_excludes = cfg.passthrough_dirs.clone();
            if let Some(trunk) = cfg.trunk.as_ref().filter(|t| t.enabled) {
                for ex in &trunk.snapshot_excludes {
                    if !extra_excludes.iter().any(|existing| existing == ex) {
                        extra_excludes.push(ex.clone());
                    }
                }
            }
            let mut snapshot_name: Option<String> = None;
            for index in 1..=pool_size {
                let slot_dir = pool_dir.join(format!("ws{index}"));
                let ws_path = slot_dir.join("ws");
                let slot_name = slot_workspace_name(&project.id, index);
                ensure_slot_mount(&client, &slot_name, &slot_dir, &cfg).map_err(err_str)?;
                if !ws_path.exists() {
                    let snap = match snapshot_name.as_deref() {
                        Some(s) => s.to_string(),
                        None => {
                            let s = ensure_base_snapshot_with_excludes(
                                &client,
                                root,
                                base,
                                &extra_excludes,
                            )
                            .map_err(err_str)?;
                            snapshot_name = Some(s.clone());
                            s
                        }
                    };
                    let ws_path_str = ws_path.to_string_lossy().into_owned();
                    git(
                        root,
                        &["worktree", "add", "--no-checkout", "--detach", &ws_path_str, base],
                    )
                    .map_err(err_str)?;
                    attach_base_snapshot(&client, &slot_name, &snap, Some("ws"))
                        .map_err(err_str)?;
                    git(&ws_path, &["read-tree", "HEAD"]).map_err(err_str)?;
                    git(&ws_path, &["update-index", "--refresh"]).map_err(err_str)?;
                    if cfg.fsmonitor {
                        let fsmonitor_cmd = client.fsmonitor_command(&slot_name, "ws");
                        git(&ws_path, &["config", "core.fsmonitor", &fsmonitor_cmd])
                            .map_err(err_str)?;
                    }
                }
            }
            Ok(Some("ws"))
        }
    }
}

fn ensure_workspace_pool(state: &RpcState, project: &Project, size: usize) -> Result<(), String> {
    let root = PathBuf::from(&project.root);
    let pool_dir = project_pool_dir(project);
    let mut ensured_slots: Option<Vec<PathBuf>> = None;

    let loomfs_enabled = project_loomfs_config(project).is_some_and(|c| c.enabled);
    let slot_subdir = if loomfs_enabled {
        let pool_lock = state.runtime_tracker.project_pool_lock(&project.id);
        let _pool_guard = pool_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prepare_loomfs_pool(project, &pool_dir, size, "HEAD")?
    } else {
        None
    };

    if project.vcs == "jj" && root.join(".jj").exists() {
        let backend = JjBackend;
        let pool_lock = state.runtime_tracker.project_pool_lock(&project.id);
        let _pool_guard = pool_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Ok(pool) = WorktreePool::new(&backend, &root, &pool_dir) {
            let mut pool = pool.with_slot_subdir(slot_subdir);
            match pool.ensure(size, "HEAD") {
                Ok(slots) => ensured_slots = Some(slots),
                Err(err) => {
                    tracing::warn!("could not materialize jj workspaces for {}: {err}", project.name);
                }
            }
        }
    } else if project.vcs == "git" && root.join(".git").exists() {
        let backend = GitBackend;
        let pool_lock = state.runtime_tracker.project_pool_lock(&project.id);
        let _pool_guard = pool_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Ok(pool) = WorktreePool::new(&backend, &root, &pool_dir) {
            let mut pool = pool.with_slot_subdir(slot_subdir);
            match pool.ensure(size, "HEAD") {
                Ok(slots) => ensured_slots = Some(slots),
                Err(err) => {
                    tracing::warn!("could not materialize git worktrees for {}: {err}", project.name);
                }
            }
        }
    }

    let members: Vec<String> = match ensured_slots {
        Some(slots) => slots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        None => (1..=size)
            .map(|i| {
                let slot = pool_dir.join(format!("ws{i}"));
                let p = match slot_subdir {
                    Some(sub) => slot.join(sub),
                    None => slot,
                };
                p.to_string_lossy().into_owned()
            })
            .collect(),
    };
    let members_json = serde_json::to_string(&members).unwrap_or_else(|_| "[]".into());
    let meta_json = serde_json::to_string(&json!({
        "vcs": project.vcs,
        "root": pool_dir.to_string_lossy(),
    }))
    .unwrap_or_else(|_| "{}".into());
    let resource_id = format!("workspace:{}", project.id);

    let label = format!("{} workspaces", project.name);
    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into resources (id, project_id, kind, label, capacity, members_json, meta_json)
                 values (?, ?, 'workspace', ?, ?, ?, ?)
                 on conflict(id) do update set
                     capacity = excluded.capacity,
                     members_json = excluded.members_json,
                     meta_json = excluded.meta_json,
                     label = excluded.label",
                (&resource_id, &project.id, &label, size as i64, &members_json, &meta_json),
            )?;
            Ok(())
        })
        .map_err(err_str)?;
    Ok(())
}

fn rpc_project_reload(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut project = state
        .db
        .get_project(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("project '{id}' not found"))?;
    let root = Path::new(&project.root);
    let (config_val, config_path) = load_project_config(root);
    if config_path.is_some() {
        project.config_json = serde_json::to_string(&config_val).unwrap_or_else(|_| "{}".into());
        project.config_path = config_path.map(|p| p.to_string_lossy().into_owned());
    }
    // Preserve an explicitly migrated VCS while its backing store directory still exists on disk
    // (e.g. `project.json` still says `git` after `git -> jj`, or `.jj/` was kept on `jj -> git`).
    let still_valid = (project.vcs == "jj" && root.join(".jj").exists())
        || (project.vcs == "git" && root.join(".git").exists());
    if !still_valid {
        project.vcs = detect_vcs(root);
    }
    state.db.update_project(&project).map_err(err_str)?;
    let out = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(out)
}

pub(crate) fn run_jj(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let exe = warmstart_os::which("jj")
        .ok_or_else(|| "'jj' executable is not installed on PATH".to_string())?;
    let mut cmd = Command::new(exe);
    cmd.current_dir(cwd)
        .arg("--no-pager")
        .arg("--color=never")
        .args(args)
        .env_clear()
        .envs(warmstart_os::spawn_env());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run jj {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(format!(
            "jj {} failed ({}): {detail}",
            args.join(" "),
            out.status
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn clear_readonly_recursive(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[cfg(windows)]
            {
                // On Windows, `readonly` is the writable/readonly attribute bit (never world-writable).
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                perms.set_mode(perms.mode() | 0o200);
            }
            let _ = std::fs::set_permissions(path, perms);
        }
        if meta.is_dir() {
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten() {
                    clear_readonly_recursive(&entry.path());
                }
            }
        }
    }
}

fn remove_dir_all_writable(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    clear_readonly_recursive(path);
    std::fs::remove_dir_all(path)
        .map_err(|e| format!("could not remove '{}': {e}", path.display()))
}

fn is_empty_dir(path: &Path) -> bool {
    match std::fs::read_dir(path) {
        Ok(mut rd) => rd.next().is_none(),
        Err(_) => false,
    }
}

fn collect_pool_slots(pool_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut slots = Vec::new();
    let Ok(entries) = std::fs::read_dir(pool_dir) else {
        return slots;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(rest) = name.strip_prefix("ws") {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                slots.push((name, path));
            }
        }
    }
    slots.sort_by_key(|(_, p)| WorktreePool::slot_index(p).unwrap_or(usize::MAX));
    slots
}

fn project_pool_size(state: &RpcState, project: &Project) -> usize {
    let config: Value = serde_json::from_str(&project.config_json).unwrap_or_else(|_| json!({}));
    if let Some(n) = config
        .get("workspaces")
        .and_then(|w| w.get("poolSize"))
        .and_then(Value::as_u64)
    {
        return n as usize;
    }
    let resource_id = format!("workspace:{}", project.id);
    state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare("select capacity from resources where id = ?")?;
            let mut rows = stmt.query((&resource_id,))?;
            match rows.next()? {
                Some(r) => Ok(r.get::<_, i64>(0)?.max(0) as usize),
                None => Ok(0),
            }
        })
        .unwrap_or(0)
}

fn project_landing_target(project: &Project) -> String {
    let config: Value = serde_json::from_str(&project.config_json).unwrap_or_else(|_| json!({}));
    config
        .get("landing")
        .and_then(|l| l.get("target"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("main")
        .to_string()
}

fn update_workspace_resource(
    state: &RpcState,
    project: &Project,
    pool_dir: &Path,
    size: usize,
    vcs: &str,
    slots: Option<&[PathBuf]>,
) -> Result<(), String> {
    let members: Vec<String> = match slots {
        Some(paths) => paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        None => (1..=size)
            .map(|i| pool_dir.join(format!("ws{i}")).to_string_lossy().into_owned())
            .collect(),
    };
    let members_json = serde_json::to_string(&members).unwrap_or_else(|_| "[]".into());
    let meta_json = serde_json::to_string(&json!({
        "vcs": vcs,
        "root": pool_dir.to_string_lossy(),
    }))
    .unwrap_or_else(|_| "{}".into());
    let resource_id = format!("workspace:{}", project.id);
    let trunk_resource_id = format!("trunk:{}", project.id);
    let label = format!("{} workspaces", project.name);
    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into resources (id, project_id, kind, label, capacity, members_json, meta_json)
                 values (?, ?, 'workspace', ?, ?, ?, ?)
                 on conflict(id) do update set
                     capacity = excluded.capacity,
                     members_json = excluded.members_json,
                     meta_json = excluded.meta_json,
                     label = excluded.label",
                (&resource_id, &project.id, &label, size as i64, &members_json, &meta_json),
            )?;
            let existing_trunk_meta: Option<String> = tx
                .query_row(
                    "select meta_json from resources where id = ?",
                    [&trunk_resource_id],
                    |r| r.get(0),
                )
                .ok();
            if let Some(raw_meta) = existing_trunk_meta {
                let mut val: Value = serde_json::from_str(&raw_meta).unwrap_or_else(|_| json!({}));
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("vcs".to_string(), Value::String(vcs.to_string()));
                } else {
                    val = json!({ "vcs": vcs });
                }
                let updated_meta = serde_json::to_string(&val).unwrap_or_else(|_| "{}".into());
                tx.execute(
                    "update resources set meta_json = ? where id = ?",
                    (&updated_meta, &trunk_resource_id),
                )?;
            }
            Ok(())
        })
        .map_err(err_str)?;
    Ok(())
}

/// Extract a `(major, minor, patch)` semver tuple from `jj --version` output.
pub(crate) fn parse_jj_version(stdout: &str) -> Option<(u64, u64, u64)> {
    for token in stdout.split_whitespace() {
        let cleaned = token.trim_start_matches('v');
        let core = cleaned.split(['-', '+']).next().unwrap_or(cleaned);
        let mut parts = core.split('.');
        let (Some(a), Some(b), Some(c)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if let (Ok(maj), Ok(min), Ok(pat)) = (a.parse(), b.parse(), c.parse()) {
            return Some((maj, min, pat));
        }
    }
    None
}

fn ensure_jj_version_supported() -> Result<String, String> {
    let exe = warmstart_os::which("jj")
        .ok_or_else(|| "'jj' executable is not installed or not on PATH".to_string())?;
    let mut cmd = Command::new(exe);
    cmd.arg("--version")
        .env_clear()
        .envs(warmstart_os::spawn_env());
    warmstart_os::hide_window(&mut cmd);
    let out = cmd
        .output()
        .map_err(|e| format!("Could not determine jj version: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("Could not determine jj version: {}", stderr.trim()));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let ver = parse_jj_version(&stdout)
        .ok_or_else(|| format!("Unrecognized jj --version output: {}", stdout.trim()))?;
    if ver < JJ_MIN_VERSION {
        return Err(format!(
            "jj {}.{}.{} is below the minimum supported version {}.{}.{}",
            ver.0, ver.1, ver.2, JJ_MIN_VERSION.0, JJ_MIN_VERSION.1, JJ_MIN_VERSION.2
        ));
    }
    Ok(format!("{}.{}.{}", ver.0, ver.1, ver.2))
}

fn assert_jj_root_length(root: &Path) -> Result<(), String> {
    let len = root.to_string_lossy().chars().count();
    if len > JJ_MAX_ROOT_LENGTH {
        return Err(format!(
            "Repository path length ({len}) exceeds jj's {JJ_MAX_ROOT_LENGTH}-character limit on this platform: {}",
            root.display()
        ));
    }
    Ok(())
}

fn extract_failed_read_path(raw: &str) -> Option<String> {
    let marker = "Failed to read file ";
    let idx = raw.find(marker)?;
    let rest = raw[idx + marker.len()..].trim_start();
    let end = rest
        .find('\n')
        .or_else(|| rest.find('\r'))
        .unwrap_or(rest.len());
    let line = rest[..end].trim();
    // jj formats `Failed to read file <path>` on its own line, or `<path>: ...`.
    let path = if let Some(pos) = line.rfind(": ") {
        let after = &line[pos + 2..];
        if after.contains("Access is denied")
            || after.contains("os error")
            || after.contains("Permission denied")
        {
            line[..pos].trim()
        } else {
            line
        }
    } else {
        line
    };
    let path = path.trim_matches('"').trim_matches('\'');
    if path.is_empty() {
        None
    } else {
        Some(path.to_string())
    }
}

/// Convert raw `jj` / `git` migration failures into actionable, user-facing diagnostics.
pub(crate) fn format_migration_error(raw: &str, to_vcs: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let is_snapshot = lower.contains("failed to snapshot the working copy");
    if is_snapshot {
        let failed_path = extract_failed_read_path(raw);
        let path_note = failed_path
            .as_deref()
            .map(|p| format!("'{p}'"))
            .unwrap_or_else(|| "a path in the working copy".to_string());
        if lower.contains("access is denied")
            || lower.contains("os error 5")
            || lower.contains("eacces")
            || lower.contains("eperm")
            || lower.contains("permission denied")
        {
            let exclude_hint = if let Some(ref p) = failed_path {
                let leaf = Path::new(p)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.clone());
                format!(
                    "add '/{leaf}' (without a trailing slash) to .git/info/exclude or remove the broken link"
                )
            } else {
                "add the path (without a trailing slash) to .git/info/exclude or remove the broken link"
                    .to_string()
            };
            return format!(
                "{to_vcs} could not read {path_note} while snapshotting the working copy (access denied). \
                 On Windows this is usually a directory junction/symlink ignored with a trailing slash (e.g. `.agent/`) or a file locked by another process. \
                 Close any app holding it, or {exclude_hint}, then retry. ({raw})"
            );
        }
        if lower.contains("os error 32") || lower.contains("being used by another process") {
            return format!(
                "{to_vcs} could not snapshot {path_note} because another process has it open. \
                 Close editors, terminals, or file watchers using that path and retry. ({raw})"
            );
        }
        return format!(
            "{to_vcs} failed to snapshot {path_note}. Check permissions, symlinks/junctions, and open handles, then retry. ({raw})"
        );
    }
    if lower.contains("index.lock") || lower.contains("failed to lock") {
        return format!(
            "Another git or jj process is holding a repository lock (or a stale .git/index.lock exists). \
             Wait for it to finish or remove the stale lock file and retry. ({raw})"
        );
    }
    raw.to_string()
}

struct GitDirSnapshot {
    meta_files: HashMap<String, Vec<u8>>,
    object_files: HashSet<String>,
}

fn walk_git_dir(
    base_dir: &Path,
    rel_prefix: &str,
    visit_file: &mut dyn FnMut(String, &Path),
) -> Result<(), String> {
    let entries = std::fs::read_dir(base_dir)
        .map_err(|e| format!("could not read '{}': {e}", base_dir.display()))?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let full = entry.path();
        let rel = if rel_prefix.is_empty() {
            name
        } else {
            format!("{rel_prefix}/{name}")
        };
        let meta = std::fs::symlink_metadata(&full)
            .map_err(|e| format!("could not stat '{}': {e}", full.display()))?;
        if meta.is_dir() {
            // Skip large pack/lfs trees; jj git init/import only creates loose objects and refs.
            if rel == "objects/pack" || rel == "objects/info" || rel == "lfs" {
                continue;
            }
            walk_git_dir(&full, &rel, visit_file)?;
        } else {
            visit_file(rel, &full);
        }
    }
    Ok(())
}

fn remove_git_snapshot_file(full: &Path) {
    clear_readonly_recursive(full);
    let _ = std::fs::remove_file(full);
}

fn capture_git_dir_snapshot(git_dir: &Path) -> Result<GitDirSnapshot, String> {
    let mut meta_files = HashMap::new();
    let mut object_files = HashSet::new();
    if !git_dir.is_dir() {
        return Ok(GitDirSnapshot {
            meta_files,
            object_files,
        });
    }
    walk_git_dir(git_dir, "", &mut |rel, full| {
        if rel.starts_with("objects/") {
            object_files.insert(rel);
        } else if let Ok(bytes) = std::fs::read(full) {
            meta_files.insert(rel, bytes);
        }
    })?;
    Ok(GitDirSnapshot {
        meta_files,
        object_files,
    })
}

fn prune_empty_git_subdirs(dir: &Path, is_root: bool) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() && prune_empty_git_subdirs(&p, false) {
            let _ = std::fs::remove_dir(&p);
        }
    }
    !is_root
        && std::fs::read_dir(dir)
            .map(|mut e| e.next().is_none())
            .unwrap_or(false)
}

fn restore_git_dir_snapshot(git_dir: &Path, snap: &GitDirSnapshot) {
    if !git_dir.is_dir() {
        return;
    }
    let mut to_remove = Vec::new();
    let _ = walk_git_dir(git_dir, "", &mut |rel, full| {
        let should_remove = if rel.starts_with("objects/") {
            !snap.object_files.contains(&rel)
        } else {
            !snap.meta_files.contains_key(&rel)
        };
        if should_remove {
            to_remove.push(full.to_path_buf());
        }
    });
    for full in to_remove {
        remove_git_snapshot_file(&full);
    }
    for (rel, bytes) in &snap.meta_files {
        let full = git_dir.join(rel);
        if let Some(parent) = full.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let unchanged = std::fs::read(&full).is_ok_and(|cur| cur == *bytes);
        if !unchanged {
            let _ = std::fs::write(&full, bytes);
        }
    }
    prune_empty_git_subdirs(git_dir, true);
}

fn git_text(root: &Path, args: &[&str]) -> Result<String, String> {
    let bytes = git(root, args).map_err(err_str)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn snapshot_git_branches(root: &Path) -> Result<BTreeMap<String, String>, String> {
    let out = git_text(
        root,
        &[
            "for-each-ref",
            "--format=%(refname:short)\t%(objectname)",
            "refs/heads",
        ],
    )?;
    let mut branches = BTreeMap::new();
    for line in out.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Some((name, sha)) = line.split_once('\t') {
            if !name.is_empty() {
                branches.insert(name.to_string(), sha.trim().to_string());
            }
        }
    }
    Ok(branches)
}

fn snapshot_jj_local_bookmarks(root: &Path) -> Result<BTreeMap<String, Vec<String>>, String> {
    #[derive(serde::Deserialize)]
    struct Row {
        name: String,
        #[serde(default)]
        target: Vec<String>,
    }
    let root_str = root.to_string_lossy().into_owned();
    let out = run_jj(
        root,
        &[
            "--ignore-working-copy",
            "-R",
            &root_str,
            "bookmark",
            "list",
            "-T",
            LOCAL_BOOKMARK_TEMPLATE,
        ],
    )?;
    let mut bookmarks = BTreeMap::new();
    for line in out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let row: Row = serde_json::from_str(trimmed)
            .map_err(|e| format!("failed to parse jj bookmark list output: {e}"))?;
        bookmarks.insert(row.name, row.target);
    }
    Ok(bookmarks)
}

fn is_pure_line_ending_diff(root: &Path, from_sha: &str, to_sha: &str) -> bool {
    let Ok(ignored_cr) = git_text(
        root,
        &["diff", "--ignore-cr-at-eol", "--name-only", from_sha, to_sha],
    ) else {
        return false;
    };
    if !ignored_cr.trim().is_empty() {
        return false;
    }
    let Ok(summary) = git_text(root, &["diff", "--summary", from_sha, to_sha]) else {
        return false;
    };
    summary.trim().is_empty()
}

fn normalize_autocrlf_after_jj_init(
    root: &Path,
    warnings: &mut Vec<String>,
) -> usize {
    #[derive(serde::Deserialize)]
    struct WcFile {
        status: String,
    }
    #[derive(serde::Deserialize)]
    struct WcSnapshot {
        sha: String,
        #[serde(default)]
        files: Vec<WcFile>,
    }

    let root_str = root.to_string_lossy().into_owned();
    let wc_raw = match run_jj(
        root,
        &[
            "-R",
            &root_str,
            "log",
            "-r",
            "@",
            "--no-graph",
            "-T",
            WC_SNAPSHOT_TEMPLATE,
        ],
    ) {
        Ok(s) => s,
        Err(_) => return 0,
    };
    let wc: Option<WcSnapshot> = wc_raw
        .lines()
        .find(|l| !l.trim().is_empty())
        .and_then(|l| serde_json::from_str(l).ok());
    let autocrlf = git_text(root, &["config", "--get", "core.autocrlf"])
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();

    if let Some(wc) = wc {
        if !wc.files.is_empty() && wc.files.iter().all(|f| f.status == "modified") {
            let parent_sha = run_jj(
                root,
                &[
                    "--ignore-working-copy",
                    "-R",
                    &root_str,
                    "log",
                    "-r",
                    "@-",
                    "--no-graph",
                    "-T",
                    "commit_id",
                ],
            )
            .unwrap_or_default()
            .trim()
            .to_string();
            if !parent_sha.is_empty() && is_pure_line_ending_diff(root, &parent_sha, &wc.sha) {
                let _ = run_jj(root, &["-R", &root_str, "restore"]);
                let _ = git(root, &["config", "--local", "core.autocrlf", "false"]);
                let _ = git(root, &["read-tree", "HEAD"]);
                let count = wc.files.len();
                warnings.push(format!(
                    "Normalized {count} CRLF-only tracked file(s) in trunk to match stored LF line endings and set local core.autocrlf=false so Git and jj agree."
                ));
                return count;
            }
        } else if wc.files.is_empty() && autocrlf == "true" {
            let _ = git(root, &["config", "--local", "core.autocrlf", "false"]);
            warnings.push(
                "Set local core.autocrlf=false so Git and jj agree on line endings.".to_string(),
            );
        }
    }
    0
}

struct MigrationRow<'a> {
    id: &'a str,
    project_id: &'a str,
    from_vcs: &'a str,
    to_vcs: &'a str,
    status: &'a str,
    started_at: i64,
    finished_at: i64,
    detail_json: &'a str,
}

fn insert_migration_row(state: &RpcState, row: MigrationRow<'_>) -> Result<(), String> {
    if (row.from_vcs != "git" && row.from_vcs != "jj")
        || (row.to_vcs != "git" && row.to_vcs != "jj")
    {
        return Ok(());
    }
    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into vcs_migrations
                    (id, project_id, from_vcs, to_vcs, status, started_at, finished_at, detail_json)
                 values (?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    row.id,
                    row.project_id,
                    row.from_vcs,
                    row.to_vcs,
                    row.status,
                    row.started_at,
                    row.finished_at,
                    row.detail_json,
                ),
            )?;
            Ok(())
        })
        .map_err(err_str)
}

fn rpc_project_migrate_vcs(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let to_vcs = opt_str(params, "to")
        .or_else(|| opt_str(params, "toVcs"))
        .ok_or_else(|| "missing string 'to' param".to_string())?;
    let allow_dirty_trunk = opt_bool(params, "allowDirtyTrunk").unwrap_or(false);
    let remove_jj_dir = opt_bool(params, "removeJjDir").unwrap_or(false);
    let dry_run = opt_bool(params, "dryRun").unwrap_or(false);
    if to_vcs != "git" && to_vcs != "jj" {
        return Err(format!(
            "unsupported target VCS '{to_vcs}'; expected 'git' or 'jj'"
        ));
    }

    let mut project = state
        .db
        .get_project(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("project '{id}' not found"))?;
    let from_vcs = project.vcs.clone();
    let root = PathBuf::from(&project.root);

    if from_vcs == to_vcs {
        let kept_jj = root.join(".jj").exists();
        let now = now_ms();
        let out = project_to_json(&project);
        return Ok(json!({
            "ok": true,
            "changed": false,
            "fromVcs": from_vcs,
            "toVcs": to_vcs,
            "dryRun": dry_run,
            "project": out,
            "migration": {
                "id": format!("mig-noop-{}", Uuid::new_v4().simple()),
                "projectId": project.id,
                "fromVcs": from_vcs,
                "toVcs": to_vcs,
                "status": "completed",
                "startedAt": now,
                "finishedAt": now,
                "detail": { "noop": true },
            },
            "warnings": [],
            "rebuiltWorkspaces": 0,
            "keptJjDir": kept_jj,
        }));
    }

    if dry_run {
        return Ok(json!({
            "ok": true,
            "changed": false,
            "dryRun": true,
            "fromVcs": from_vcs,
            "toVcs": to_vcs,
            "project": project_to_json(&project),
        }));
    }

    if !root.exists() {
        return Err(format!(
            "Project directory does not exist: {}",
            root.display()
        ));
    }
    if from_vcs != "git" && from_vcs != "jj" {
        return Err(format!(
            "{} uses '{from_vcs}' and cannot migrate VCS",
            project.name
        ));
    }
    if !root.join(".git").exists() {
        return Err(format!(
            "{} has no .git directory at {}",
            project.name,
            root.display()
        ));
    }
    if from_vcs == "jj" && !root.join(".jj").exists() {
        return Err(format!(
            "{} has no .jj directory at {}",
            project.name,
            root.display()
        ));
    }

    if to_vcs == "jj" {
        assert_jj_root_length(&root)?;
    }

    let pool_dir = project_pool_dir(&project);
    let pool_resource_id = format!("workspace:{}", project.id);
    let trunk_resource_id = format!("trunk:{}", project.id);

    // 1. Refuse when active/held tasks exist in this project.
    let active_task_count: i64 = state
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select count(*) from tasks
                  where project_id = ? and deleted_at is null
                    and status not in ('completed', 'cancelled', 'failed')",
                [&project.id],
                |r| r.get(0),
            )?)
        })
        .map_err(err_str)?;
    if active_task_count > 0 {
        return Err(format!(
            "{} has {} active or held {}; wait for them to finish or cancel them before migrating VCS",
            project.name,
            active_task_count,
            if active_task_count == 1 { "task" } else { "tasks" }
        ));
    }

    // 2. Refuse when workspace pool or trunk claims remain open.
    let open_claims: Vec<(String, Option<String>)> = state
        .db
        .read(|conn| {
            let mut stmt = conn.prepare(
                "select rc.holder, rc.member
                   from resource_claims rc
                  where rc.resource_id in (?, ?) and rc.released_at is null
                  order by rc.acquired_at desc",
            )?;
            let mut rows = stmt.query((&pool_resource_id, &trunk_resource_id))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?));
            }
            Ok(out)
        })
        .map_err(err_str)?;
    if !open_claims.is_empty() {
        let mut holders = Vec::with_capacity(open_claims.len());
        for (holder, member) in open_claims {
            let label = state
                .db
                .read(|conn| {
                    Ok(conn.query_row("select seq from tasks where id = ?", [&holder], |r| {
                        r.get::<_, i64>(0)
                    })?)
                })
                .ok()
                .map(|seq| format!("t{seq}"))
                .unwrap_or(holder);
            if let Some(m) = member {
                holders.push(format!("{label} ({m})"));
            } else {
                holders.push(label);
            }
        }
        return Err(format!(
            "{} still has open workspace claims ({}); release them before migrating VCS",
            project.name,
            holders.join(", ")
        ));
    }

    // 3. Refuse when a live session is attached to trunk or pool workspace directories.
    let recorded_members: Vec<String> = state
        .db
        .read(|conn| {
            Ok(conn.query_row(
                "select members_json from resources where id = ?",
                [&pool_resource_id],
                |r| r.get::<_, String>(0),
            )?)
        })
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default();
    let mut attached_dirs: Vec<PathBuf> = vec![root.clone(), pool_dir.clone()];
    for m in recorded_members {
        let mp = PathBuf::from(&m);
        if mp.is_absolute() {
            attached_dirs.push(mp);
        } else {
            attached_dirs.push(pool_dir.join(mp));
        }
    }
    let live_session_cwd = state
        .sessions
        .list_live()
        .into_iter()
        .find(|s| {
            attached_dirs
                .iter()
                .any(|dir| warmstart_os::within_path(dir, &s.cwd))
        })
        .map(|s| s.cwd);
    if let Some(cwd) = live_session_cwd {
        return Err(format!(
            "{} has a live session running in {}; close it before migrating VCS",
            project.name,
            cwd.display()
        ));
    }

    // 4. Verify jj binary & version >= 0.46.0 (for both directions).
    let jj_version = ensure_jj_version_supported()?;

    // 5. Check trunk & existing pool workspace cleanliness.
    let trunk_porcelain = git_text(&root, &["status", "--porcelain"])?;
    let trunk_was_clean_in_git = trunk_porcelain.trim().is_empty();
    if !allow_dirty_trunk && !trunk_was_clean_in_git {
        let count = trunk_porcelain.lines().filter(|l| !l.trim().is_empty()).count();
        return Err(format!(
            "{} trunk checkout has {count} uncommitted or untracked {}; commit or clean them first, or enable \"Allow uncommitted changes in the trunk\" and retry",
            project.name,
            if count == 1 { "file" } else { "files" }
        ));
    }
    let existing_slots = collect_pool_slots(&pool_dir);
    for (_name, ws_path) in &existing_slots {
        if GitBackend.is_valid_workspace(ws_path) {
            if let Ok(p) = git_text(ws_path, &["status", "--porcelain"]) {
                let dirty_count = p.lines().filter(|l| !l.trim().is_empty()).count();
                if dirty_count > 0 {
                    return Err(format!(
                        "{} workspace {} has {dirty_count} uncommitted or untracked {}; commit or clean it before migrating VCS",
                        project.name,
                        ws_path.display(),
                        if dirty_count == 1 { "file" } else { "files" }
                    ));
                }
            }
        } else if root.join(".jj").exists() && JjBackend.is_valid_workspace(ws_path) {
            if let Ok(changes) = JjBackend.changes(ws_path) {
                let dirty_count = changes.dirty_files.len() + changes.untracked_files.len();
                if dirty_count > 0 {
                    return Err(format!(
                        "{} workspace {} has {dirty_count} uncommitted or untracked {}; commit or clean it before migrating VCS",
                        project.name,
                        ws_path.display(),
                        if dirty_count == 1 { "file" } else { "files" }
                    ));
                }
            }
        }
    }

    let now = now_ms();
    let target = project_landing_target(&project);
    let pool_size = project_pool_size(state, &project);
    let mut warnings: Vec<String> = Vec::new();
    let mut rebuilt_workspaces: usize = 0;
    let mut normalized_line_ending_files: usize = 0;
    let kept_jj_dir: bool;
    let mut branch_snapshot_val: Value = json!({});

    if from_vcs == "git" && to_vcs == "jj" {
        let jj_dir = root.join(".jj");
        let git_dir = root.join(".git");
        let had_jj_dir_before = jj_dir.exists();
        let branch_snapshot = snapshot_git_branches(&root)?;
        branch_snapshot_val = serde_json::to_value(&branch_snapshot).unwrap_or_else(|_| json!({}));
        let git_snapshot = capture_git_dir_snapshot(&git_dir)?;

        let rollback = |warnings: &mut Vec<String>, reason: String, extra: Option<Value>| -> String {
            if !had_jj_dir_before && jj_dir.exists() {
                let _ = remove_dir_all_writable(&jj_dir);
            } else if had_jj_dir_before {
                warnings.push("Left pre-existing .jj directory untouched on rollback.".to_string());
            }
            restore_git_dir_snapshot(&git_dir, &git_snapshot);
            let _ = git(&root, &["worktree", "prune"]);
            let mut detail = json!({
                "reason": reason,
                "warnings": warnings,
                "jjVersion": jj_version,
                "branchCount": branch_snapshot.len(),
                "branchSnapshot": branch_snapshot_val,
            });
            if let (Some(obj), Some(Value::Object(ex))) = (detail.as_object_mut(), extra) {
                for (k, v) in ex {
                    obj.insert(k, v);
                }
            }
            let detail_str = serde_json::to_string(&detail).unwrap_or_else(|_| "{}".into());
            let mig_id = format!("mig-{}", Uuid::new_v4().simple());
            let _ = insert_migration_row(
                state,
                MigrationRow {
                    id: &mig_id,
                    project_id: &project.id,
                    from_vcs: &from_vcs,
                    to_vcs,
                    status: "rolled_back",
                    started_at: now,
                    finished_at: now_ms(),
                    detail_json: &detail_str,
                },
            );
            let formatted = format_migration_error(&reason, to_vcs);
            format!(
                "Aborted git -> jj migration for {} and rolled back cleanly: {formatted}",
                project.name
            )
        };

        let init_result: Result<(), (String, Option<Value>)> = (|| {
            match prepare_windows_junction_excludes(&root) {
                Ok(excluded) if !excluded.is_empty() => {
                    warnings.push(format!(
                        "Excluded {} Windows directory junction(s) ({}) in .git/info/exclude so jj can snapshot the working copy.",
                        excluded.len(),
                        excluded.join(", ")
                    ));
                }
                Ok(_) => {}
                Err(e) => return Err((e.to_string(), None)),
            }

            let jj_backend = JjBackend;
            jj_backend
                .init_colocated(&root, &target)
                .map_err(|e| (e.to_string(), None))?;
            if had_jj_dir_before {
                warnings.push("Imported current git refs into existing .jj directory.".to_string());
            }

            let jj_bookmarks = snapshot_jj_local_bookmarks(&root).map_err(|e| (e, None))?;
            let mut mismatches = Vec::new();
            for (branch, sha) in &branch_snapshot {
                match jj_bookmarks.get(branch) {
                    None => mismatches.push(format!("missing bookmark '{branch}' (expected {sha})")),
                    Some(targets) if targets.is_empty() => {
                        mismatches.push(format!("missing bookmark '{branch}' (expected {sha})"))
                    }
                    Some(targets) if targets.len() > 1 => mismatches.push(format!(
                        "conflicted bookmark '{branch}' (targets {})",
                        targets.join(", ")
                    )),
                    Some(targets) if targets[0] != *sha => mismatches.push(format!(
                        "bookmark '{branch}' points to {} instead of {sha}",
                        targets[0]
                    )),
                    Some(_) => {}
                }
            }
            if !mismatches.is_empty() {
                return Err((
                    mismatches.join("; "),
                    Some(json!({ "mismatches": mismatches })),
                ));
            }
            Ok(())
        })();

        if let Err((reason, extra)) = init_result {
            return Err(rollback(&mut warnings, reason, extra));
        }

        if trunk_was_clean_in_git {
            normalized_line_ending_files = normalize_autocrlf_after_jj_init(&root, &mut warnings);
        }

        // Rebuild workspace pool as colocated jj workspaces.
        let root_str = root.to_string_lossy().into_owned();
        let jj_backend = JjBackend;
        let pool_lock = state.runtime_tracker.project_pool_lock(&project.id);
        let _pool_guard = pool_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (name, ws_path) in &existing_slots {
            let is_git_ws = GitBackend.is_valid_workspace(ws_path);
            let is_jj_ws = jj_backend.is_valid_workspace(ws_path);
            if is_git_ws || is_jj_ws {
                if is_git_ws {
                    let ws_str = ws_path.to_string_lossy().into_owned();
                    let _ = git(&root, &["worktree", "remove", "--force", &ws_str]);
                }
                let _ = run_jj(&root, &["-R", &root_str, "workspace", "forget", name]);
                if ws_path.exists() {
                    if let Err(err) = remove_dir_all_writable(ws_path) {
                        warnings.push(format!("could not remove old slot {name}: {err}"));
                    }
                }
            } else {
                let _ = run_jj(&root, &["-R", &root_str, "workspace", "forget", name]);
                if !is_empty_dir(ws_path) {
                    if pool_size > 0 {
                        warnings.push(format!(
                            "Skipped unregistered non-empty workspace slot {name} ({}); allocated next available slot(s).",
                            ws_path.display()
                        ));
                    } else {
                        warnings.push(format!(
                            "Skipped unregistered non-empty workspace slot {name} ({}).",
                            ws_path.display()
                        ));
                    }
                }
            }
        }
        let _ = git(&root, &["worktree", "prune"]);

        let mut ensured_slots: Option<Vec<PathBuf>> = None;
        if pool_size > 0 && !branch_snapshot.is_empty() {
            let rebuild_result: Result<Vec<PathBuf>, String> = (|| {
                let mut pool = WorktreePool::new(&jj_backend, &root, &pool_dir).map_err(err_str)?;
                pool.ensure(pool_size, &target).map_err(err_str)
            })();
            match rebuild_result {
                Ok(slots) => {
                    rebuilt_workspaces = slots.len();
                    ensured_slots = Some(slots);
                }
                Err(reason) => {
                    drop(_pool_guard);
                    return Err(rollback(&mut warnings, reason, None));
                }
            }
        } else if pool_size > 0 && branch_snapshot.is_empty() {
            warnings.push(
                "Skipped workspace creation because repository has no commits yet.".to_string(),
            );
        }
        drop(_pool_guard);
        update_workspace_resource(
            state,
            &project,
            &pool_dir,
            rebuilt_workspaces,
            "jj",
            ensured_slots.as_deref(),
        )?;
        kept_jj_dir = true;
    } else if from_vcs == "jj" && to_vcs == "git" {
        let root_str = root.to_string_lossy().into_owned();
        let bookmark_snapshot = snapshot_jj_local_bookmarks(&root)?;
        for (name, targets) in &bookmark_snapshot {
            if targets.is_empty() {
                return Err(format!(
                    "Cannot migrate {} from jj to git: bookmark '{name}' has no target commit",
                    project.name
                ));
            }
            if targets.len() > 1 {
                return Err(format!(
                    "Cannot migrate {} from jj to git: bookmark '{name}' is conflicted ({})",
                    project.name,
                    targets.join(", ")
                ));
            }
        }
        branch_snapshot_val = serde_json::to_value(
            bookmark_snapshot
                .iter()
                .map(|(k, v)| (k.clone(), v.first().cloned().unwrap_or_default()))
                .collect::<BTreeMap<_, _>>(),
        )
        .unwrap_or_else(|_| json!({}));

        let export_result: Result<(), (String, Option<Value>)> = (|| {
            run_jj(&root, &["--ignore-working-copy", "-R", &root_str, "git", "export"])
                .map_err(|e| (e, None))?;
            let git_branches = snapshot_git_branches(&root).map_err(|e| (e, None))?;
            let mut mismatches = Vec::new();
            for (name, targets) in &bookmark_snapshot {
                let expected = &targets[0];
                match git_branches.get(name) {
                    None => mismatches.push(format!(
                        "missing git branch '{name}' (expected {expected})"
                    )),
                    Some(actual) if actual != expected => mismatches.push(format!(
                        "git branch '{name}' points to {actual} instead of {expected}"
                    )),
                    Some(_) => {}
                }
            }
            if !mismatches.is_empty() {
                return Err((
                    mismatches.join("; "),
                    Some(json!({ "mismatches": mismatches })),
                ));
            }
            Ok(())
        })();

        if let Err((reason, extra)) = export_result {
            let mut detail = json!({
                "reason": reason,
                "jjVersion": jj_version,
                "bookmarkCount": bookmark_snapshot.len(),
                "bookmarkSnapshot": branch_snapshot_val,
            });
            if let (Some(obj), Some(Value::Object(ex))) = (detail.as_object_mut(), extra) {
                for (k, v) in ex {
                    obj.insert(k, v);
                }
            }
            let detail_str = serde_json::to_string(&detail).unwrap_or_else(|_| "{}".into());
            let mig_id = format!("mig-{}", Uuid::new_v4().simple());
            let _ = insert_migration_row(
                state,
                MigrationRow {
                    id: &mig_id,
                    project_id: &project.id,
                    from_vcs: &from_vcs,
                    to_vcs,
                    status: "rolled_back",
                    started_at: now,
                    finished_at: now_ms(),
                    detail_json: &detail_str,
                },
            );
            let formatted = format_migration_error(&reason, to_vcs);
            return Err(format!(
                "Aborted jj -> git migration for {} and rolled back cleanly: {formatted}",
                project.name
            ));
        }

        let pool_lock = state.runtime_tracker.project_pool_lock(&project.id);
        let _pool_guard = pool_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (name, ws_path) in &existing_slots {
            let is_git_ws = GitBackend.is_valid_workspace(ws_path);
            let is_jj_ws = JjBackend.is_valid_workspace(ws_path);
            if is_git_ws || is_jj_ws {
                if is_git_ws {
                    let ws_str = ws_path.to_string_lossy().into_owned();
                    let _ = git(&root, &["worktree", "remove", "--force", &ws_str]);
                }
                if root.join(".jj").exists() {
                    let _ = run_jj(&root, &["-R", &root_str, "workspace", "forget", name]);
                }
                if ws_path.exists() {
                    if let Err(err) = remove_dir_all_writable(ws_path) {
                        warnings.push(format!("could not remove old jj slot {name}: {err}"));
                    }
                }
            } else {
                if root.join(".jj").exists() {
                    let _ = run_jj(&root, &["-R", &root_str, "workspace", "forget", name]);
                }
                if !is_empty_dir(ws_path) {
                    if pool_size > 0 {
                        warnings.push(format!(
                            "Skipped unregistered non-empty workspace slot {name} ({}); allocated next available slot(s).",
                            ws_path.display()
                        ));
                    } else {
                        warnings.push(format!(
                            "Skipped unregistered non-empty workspace slot {name} ({}).",
                            ws_path.display()
                        ));
                    }
                }
            }
        }
        let _ = git(&root, &["worktree", "prune"]);

        // Re-attach trunk HEAD only when detached, clean, and pointing at the exact same commit.
        let head_branch = git_text(&root, &["symbolic-ref", "--short", "-q", "HEAD"])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let target_sha = git_text(&root, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{target}")])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if head_branch.as_deref() == Some(target.as_str()) {
            // Already attached to target.
        } else if let Some(b) = head_branch {
            warnings.push(format!(
                "Left trunk HEAD on '{b}' instead of switching to '{target}'."
            ));
        } else if let Some(tsha) = target_sha {
            let head_sha = git_text(&root, &["rev-parse", "--verify", "--quiet", "HEAD"])
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if !trunk_was_clean_in_git {
                warnings.push(format!(
                    "Left trunk HEAD detached because the trunk has uncommitted changes (switch to '{target}' manually)."
                ));
            } else if head_sha.as_deref().map(|s| s.eq_ignore_ascii_case(&tsha)) != Some(true) {
                let short_head = head_sha
                    .as_deref()
                    .map(|s| &s[..s.len().min(8)])
                    .unwrap_or("missing");
                warnings.push(format!(
                    "Left trunk HEAD detached because HEAD ({short_head}) differs from '{target}' ({}).",
                    &tsha[..tsha.len().min(8)]
                ));
            } else if let Err(err) = git(&root, &["switch", &target]) {
                warnings.push(format!("could not re-attach HEAD to '{target}': {err}"));
            }
        } else if !bookmark_snapshot.is_empty() {
            warnings.push(format!(
                "Trunk HEAD remained detached because local branch '{target}' does not exist."
            ));
        }

        let git_branches = snapshot_git_branches(&root)?;
        let mut ensured_slots: Option<Vec<PathBuf>> = None;
        if pool_size > 0 && !git_branches.is_empty() {
            let backend = GitBackend;
            let rebuild_result: Result<Vec<PathBuf>, String> = (|| {
                let mut pool = WorktreePool::new(&backend, &root, &pool_dir).map_err(err_str)?;
                pool.ensure(pool_size, &target).map_err(err_str)
            })();
            match rebuild_result {
                Ok(slots) => {
                    rebuilt_workspaces = slots.len();
                    ensured_slots = Some(slots);
                }
                Err(reason) => {
                    drop(_pool_guard);
                    let detail = json!({
                        "reason": reason,
                        "warnings": warnings,
                        "jjVersion": jj_version,
                        "bookmarkCount": bookmark_snapshot.len(),
                        "bookmarkSnapshot": branch_snapshot_val,
                    });
                    let detail_str =
                        serde_json::to_string(&detail).unwrap_or_else(|_| "{}".into());
                    let mig_id = format!("mig-{}", Uuid::new_v4().simple());
                    let _ = insert_migration_row(
                        state,
                        MigrationRow {
                            id: &mig_id,
                            project_id: &project.id,
                            from_vcs: &from_vcs,
                            to_vcs,
                            status: "rolled_back",
                            started_at: now,
                            finished_at: now_ms(),
                            detail_json: &detail_str,
                        },
                    );
                    return Err(format_migration_error(&reason, to_vcs));
                }
            }
        } else if pool_size > 0 && git_branches.is_empty() {
            warnings.push(
                "Skipped workspace creation because repository has no commits yet.".to_string(),
            );
        }
        drop(_pool_guard);
        update_workspace_resource(
            state,
            &project,
            &pool_dir,
            rebuilt_workspaces,
            "git",
            ensured_slots.as_deref(),
        )?;

        if remove_jj_dir {
            let jj_dir = root.join(".jj");
            remove_dir_all_writable(&jj_dir)?;
            kept_jj_dir = false;
        } else {
            kept_jj_dir = root.join(".jj").exists();
        }
    } else {
        return Err(format!(
            "unsupported VCS migration from '{from_vcs}' to '{to_vcs}'"
        ));
    }

    let finished_at = now_ms();
    project.vcs = to_vcs.to_string();
    state.db.update_project(&project).map_err(err_str)?;

    let mig_id = format!("mig-{}", Uuid::new_v4().simple());
    let mut detail_val = json!({
        "jjVersion": jj_version,
        "branchSnapshot": branch_snapshot_val,
        "rebuiltWorkspaces": rebuilt_workspaces,
        "keptJjDir": kept_jj_dir,
        "warnings": warnings,
    });
    if normalized_line_ending_files > 0 {
        detail_val["normalizedLineEndingFiles"] = json!(normalized_line_ending_files);
    }
    let detail = serde_json::to_string(&detail_val).unwrap_or_else(|_| "{}".into());
    insert_migration_row(
        state,
        MigrationRow {
            id: &mig_id,
            project_id: &project.id,
            from_vcs: &from_vcs,
            to_vcs,
            status: "completed",
            started_at: now,
            finished_at,
            detail_json: &detail,
        },
    )?;

    let out = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(json!({
        "ok": true,
        "changed": true,
        "dryRun": false,
        "fromVcs": from_vcs,
        "toVcs": to_vcs,
        "project": out,
        "migration": {
            "id": mig_id,
            "projectId": project.id,
            "fromVcs": from_vcs,
            "toVcs": to_vcs,
            "status": "completed",
            "startedAt": now,
            "finishedAt": finished_at,
            "detail": detail_val,
        },
        "warnings": warnings,
        "rebuiltWorkspaces": rebuilt_workspaces,
        "keptJjDir": kept_jj_dir,
    }))
}

pub(crate) fn load_project_config(root: &Path) -> (Value, Option<PathBuf>) {
    for rel in [".warmstart/project.json", ".agentyard/project.json"] {
        let candidate = root.join(rel);
        if candidate.is_file() {
            if let Ok(raw) = std::fs::read_to_string(&candidate) {
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    return (val, Some(candidate));
                }
            }
        }
    }
    (json!({}), None)
}

pub(crate) fn detect_vcs(path: &Path) -> String {
    if path.join(".jj").exists() {
        "jj".to_string()
    } else if path.join(".git").exists() {
        "git".to_string()
    } else {
        "none".to_string()
    }
}

pub(crate) fn project_to_json(p: &Project) -> Value {
    let mut config: Value = serde_json::from_str(&p.config_json).unwrap_or_else(|_| json!({}));
    if let Some(obj) = config.as_object_mut() {
        obj.entry("schema_version").or_insert_with(|| json!(1));
    }
    json!({
        "id": p.id,
        "name": p.name,
        "root": p.root,
        "vcs": p.vcs,
        "config": config,
        "configPath": p.config_path,
        "createdAt": p.created_at,
        "archivedAt": p.archived_at,
        "sortOrder": p.sort_order,
        "deletedAt": p.deleted_at,
        "rootExists": std::path::Path::new(&p.root).exists(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_project(root: String) -> Project {
        Project {
            id: "proj-1".to_string(),
            name: "sample".to_string(),
            root,
            vcs: "git".to_string(),
            config_json: "{}".to_string(),
            config_path: None,
            created_at: 1,
            archived_at: None,
            sort_order: 0,
            deleted_at: None,
        }
    }

    #[test]
    fn project_to_json_reports_root_exists() {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-proj-root-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let present = project_to_json(&sample_project(dir.to_string_lossy().into_owned()));
        assert_eq!(present.get("rootExists"), Some(&json!(true)));

        let missing_path = dir.join("does-not-exist");
        let missing = project_to_json(&sample_project(missing_path.to_string_lossy().into_owned()));
        assert_eq!(missing.get("rootExists"), Some(&json!(false)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_jj_version_extracts_semver() {
        assert_eq!(
            parse_jj_version("jj 0.46.0-7d382314f9420b4b8d932245b49c99492c812b9f"),
            Some((0, 46, 0))
        );
        assert_eq!(parse_jj_version("jj 0.45.2"), Some((0, 45, 2)));
        assert_eq!(parse_jj_version("not a version"), None);
    }

    #[test]
    fn format_migration_error_explains_junction_access_denied_and_locks() {
        let raw = "jj git init failed (exit code: 255): Done importing changes from the underlying Git repo. Internal error: Failed to snapshot the working copy Caused by: 1: Failed to read file C:\\Dev\\warmstart\\.agent: Access is denied. (os error 5)";
        let msg = format_migration_error(raw, "jj");
        assert!(msg.contains("could not read 'C:\\Dev\\warmstart\\.agent'"), "{msg}");
        assert!(msg.contains(".git/info/exclude"), "{msg}");
        assert!(msg.contains("'/.agent'"), "{msg}");
        assert!(msg.contains("without a trailing slash"), "{msg}");

        let lock_msg = format_migration_error("Unable to create .git/index.lock: file exists", "jj");
        assert!(lock_msg.contains("repository lock"), "{lock_msg}");

        let locked_snap = format_migration_error(
            "Internal error: Failed to snapshot the working copy Caused by: 1: Failed to read file C:\\repo\\foo.txt: The process cannot access the file because it is being used by another process. (os error 32)",
            "jj",
        );
        assert!(locked_snap.contains("another process has it open"), "{locked_snap}");
    }

    #[test]
    fn project_pool_dir_lexically_normalizes_relative_and_forward_slash_paths() {
        #[cfg(windows)]
        {
            let mut p = sample_project(r"c:\Dev\warmstart".to_string());
            p.config_json = json!({
                "workspaces": { "root": "../warmstart_loomfs_workspaces" }
            })
            .to_string();
            assert_eq!(
                project_pool_dir(&p),
                PathBuf::from(r"c:\Dev\warmstart_loomfs_workspaces")
            );

            p.config_json = json!({
                "workspaces": { "root": "./nested/../pool/./ws" }
            })
            .to_string();
            assert_eq!(
                project_pool_dir(&p),
                PathBuf::from(r"c:\Dev\warmstart\pool\ws")
            );

            p.config_json = json!({
                "workspaceRoot": "c:/Dev/custom/./a/../b"
            })
            .to_string();
            assert_eq!(project_pool_dir(&p), PathBuf::from(r"c:\Dev\custom\b"));
        }

        #[cfg(not(windows))]
        {
            let mut p = sample_project("/home/user/warmstart".to_string());
            p.config_json = json!({
                "workspaces": { "root": "../warmstart_loomfs_workspaces" }
            })
            .to_string();
            assert_eq!(
                project_pool_dir(&p),
                PathBuf::from("/home/user/warmstart_loomfs_workspaces")
            );

            p.config_json = json!({
                "workspaces": { "root": "./nested/../pool/./ws" }
            })
            .to_string();
            assert_eq!(
                project_pool_dir(&p),
                PathBuf::from("/home/user/warmstart/pool/ws")
            );
        }
    }
}
