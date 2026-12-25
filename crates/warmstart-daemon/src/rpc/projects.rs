//! Project management RPC handlers (`project.*`).

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_db::{NewProject, Project};
use warmstart_vcs::{GitBackend, WorktreePool};

use super::{err_str, opt_bool, opt_str, req_str, RpcState};
use crate::performance::now_ms;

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

    let (config_val, config_path) = load_project_config(&canonical);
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

    let vcs = opt_str(params, "vcs")
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| detect_vcs(&canonical));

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

    if config_path.is_some() {
        project.config_json = serde_json::to_string(&config_val).unwrap_or_else(|_| "{}".into());
        project.config_path = config_path.map(|p| p.to_string_lossy().into_owned());
        state.db.update_project(&project).map_err(err_str)?;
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

fn rpc_project_set_policy(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let mut project = state
        .db
        .get_project(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("project '{id}' not found"))?;

    let mut config: Value =
        serde_json::from_str(&project.config_json).unwrap_or_else(|_| json!({}));
    if !config.is_object() {
        config = json!({});
    }
    let obj = config.as_object_mut().expect("object guaranteed");
    let mut pool_size: Option<usize> = None;

    if let Some(Value::Object(map)) = params {
        for (k, v) in map {
            if k == "id" {
                continue;
            }
            if k == "poolSize" {
                if let Some(n) = v.as_u64() {
                    if n == 0 {
                        return Err("poolSize must be at least 1".to_string());
                    }
                    pool_size = Some(n as usize);
                }
            }
            obj.insert(k.clone(), v.clone());
        }
    }

    project.config_json = serde_json::to_string(&config).map_err(err_str)?;
    state.db.update_project(&project).map_err(err_str)?;

    if let Some(size) = pool_size {
        ensure_workspace_pool(state, &project, size)?;
    }

    let out = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(out)
}

fn ensure_workspace_pool(state: &RpcState, project: &Project, size: usize) -> Result<(), String> {
    let root = PathBuf::from(&project.root);
    let members: Vec<String> = (1..=size).map(|i| format!("ws{i}")).collect();
    let members_json = serde_json::to_string(&members).unwrap_or_else(|_| "[]".into());
    let resource_id = format!("workspace:{}", project.id);

    if project.vcs == "git" && root.join(".git").exists() {
        let pool_dir = PathBuf::from(format!("{}_workspaces", project.root));
        let backend = GitBackend;
        if let Ok(mut pool) = WorktreePool::new(&backend, &root, &pool_dir) {
            if let Err(err) = pool.ensure(size, "HEAD") {
                tracing::warn!("could not materialize git worktrees for {}: {err}", project.name);
            }
        }
    }

    let label = format!("{} workspaces", project.name);
    state
        .db
        .write(|tx| {
            tx.execute(
                "insert into resources (id, project_id, kind, label, capacity, members_json, meta_json)
                 values (?, ?, 'workspace', ?, ?, ?, '{}')
                 on conflict(id) do update set
                     capacity = excluded.capacity,
                     members_json = excluded.members_json,
                     label = excluded.label",
                (&resource_id, &project.id, &label, size as i64, &members_json),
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
    project.vcs = detect_vcs(root);
    state.db.update_project(&project).map_err(err_str)?;
    let out = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(out)
}

fn rpc_project_migrate_vcs(state: &RpcState, params: Option<&Value>) -> Result<Value, String> {
    let id = req_str(params, "id")?;
    let to_vcs = req_str(params, "toVcs")?;
    let dry_run = opt_bool(params, "dryRun").unwrap_or(false);
    if to_vcs != "git" && to_vcs != "jj" {
        return Err(format!("unsupported target VCS '{to_vcs}'; expected 'git' or 'jj'"));
    }

    let mut project = state
        .db
        .get_project(id)
        .map_err(err_str)?
        .ok_or_else(|| format!("project '{id}' not found"))?;
    let from_vcs = project.vcs.clone();

    if from_vcs == to_vcs {
        return Ok(json!({
            "ok": true,
            "changed": false,
            "fromVcs": from_vcs,
            "toVcs": to_vcs,
            "dryRun": dry_run,
            "project": project_to_json(&project),
        }));
    }

    if !dry_run && to_vcs == "jj" && warmstart_os::which("jj").is_none() {
        return Err("'jj' executable is not installed on PATH".to_string());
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

    let now = now_ms();
    project.vcs = to_vcs.to_string();
    state.db.update_project(&project).map_err(err_str)?;

    if (from_vcs == "git" || from_vcs == "jj") && (to_vcs == "git" || to_vcs == "jj") {
        let mig_id = format!("mig-{}", Uuid::new_v4().simple());
        let detail = json!({ "mode": "metadata" }).to_string();
        let _ = state.db.write(|tx| {
            tx.execute(
                "insert into vcs_migrations
                    (id, project_id, from_vcs, to_vcs, status, started_at, finished_at, detail_json)
                 values (?, ?, ?, ?, 'completed', ?, ?, ?)",
                (&mig_id, &project.id, &from_vcs, to_vcs, now, now, &detail),
            )?;
            Ok(())
        });
    }

    let out = project_to_json(&project);
    state.broadcast(&json!({ "type": "project.changed", "project": out }));
    Ok(json!({
        "ok": true,
        "changed": true,
        "dryRun": false,
        "fromVcs": from_vcs,
        "toVcs": to_vcs,
        "project": out,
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
    let config: Value = serde_json::from_str(&p.config_json).unwrap_or_else(|_| json!({}));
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
    })
}
