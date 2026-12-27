//! Project management RPC handlers (`project.*`).

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use uuid::Uuid;
use warmstart_db::{NewProject, Project};
use warmstart_vcs::{git, GitBackend, JjBackend, VcsBackend, WorktreePool};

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
        for (k, v) in map {
            match k.as_str() {
                "id" => continue,
                "finish" => {
                    ensure_obj(obj, "landing").insert("finish".to_string(), v.clone());
                }
                "landingTarget" => {
                    ensure_obj(obj, "landing").insert("target".to_string(), v.clone());
                }
                "pushRemote" => {
                    let landing = ensure_obj(obj, "landing");
                    if v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty() || s.trim() == "origin") {
                        landing.remove("pushRemote");
                    } else {
                        landing.insert("pushRemote".to_string(), v.clone());
                    }
                }
                "upstreamRemote" => {
                    let landing = ensure_obj(obj, "landing");
                    if v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()) {
                        landing.remove("upstreamRemote");
                    } else {
                        landing.insert("upstreamRemote".to_string(), v.clone());
                    }
                }
                "forkOnly" => {
                    let landing = ensure_obj(obj, "landing");
                    if v.is_null() || v.as_array().is_some_and(Vec::is_empty) {
                        landing.remove("forkOnly");
                    } else {
                        landing.insert("forkOnly".to_string(), v.clone());
                    }
                }
                "finishInstruction" => {
                    let landing = ensure_obj(obj, "landing");
                    if v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()) {
                        landing.remove("finishInstruction");
                    } else {
                        landing.insert("finishInstruction".to_string(), v.clone());
                    }
                }
                "sessionShare" => {
                    ensure_obj(obj, "session").insert("share".to_string(), v.clone());
                }
                "completion" => {
                    ensure_obj(obj, "session").insert("completion".to_string(), v.clone());
                }
                "workspaceMode" => {
                    let ws = ensure_obj(obj, "workspaces");
                    if v.as_str() == Some("worktree") {
                        ws.remove("mode");
                    } else {
                        ws.insert("mode".to_string(), v.clone());
                    }
                }
                "workspaceLocation" => {
                    let ws = ensure_obj(obj, "workspaces");
                    if v.as_str() == Some("managed") {
                        ws.insert("location".to_string(), json!("managed"));
                        ws.remove("root");
                    } else {
                        ws.remove("location");
                    }
                }
                "pruneOnRelease" => {
                    let ws = ensure_obj(obj, "workspaces");
                    if v.is_null() || v.as_array().is_some_and(Vec::is_empty) {
                        ws.remove("pruneOnRelease");
                    } else {
                        ws.insert("pruneOnRelease".to_string(), v.clone());
                    }
                }
                "dependencyStore" => {
                    let ws = ensure_obj(obj, "workspaces");
                    let empty = v.is_null()
                        || v.as_object().is_some_and(|o| {
                            o.get("mode")
                                .and_then(Value::as_str)
                                .is_none_or(|m| m.trim().is_empty() || m == "off")
                        });
                    if empty {
                        ws.remove("dependencyStore");
                    } else {
                        ws.insert("dependencyStore".to_string(), v.clone());
                    }
                }
                "cow" => {
                    let ws = ensure_obj(obj, "workspaces");
                    let has_enabled = v.get("enabled").and_then(Value::as_bool) == Some(true);
                    let has_seeds = v
                        .get("seedPaths")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty());
                    if v.is_null() || (!has_enabled && !has_seeds) {
                        ws.remove("cow");
                    } else {
                        ws.insert("cow".to_string(), v.clone());
                    }
                }
                "poolSize" => {
                    if let Some(n) = v.as_u64() {
                        if n == 0 {
                            return Err("poolSize must be at least 1".to_string());
                        }
                        pool_size = Some(n as usize);
                        ensure_obj(obj, "workspaces").insert("poolSize".to_string(), v.clone());
                    }
                }
                _ => {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
    }

    let serialized = serde_json::to_string_pretty(&config).map_err(err_str)?;
    project.config_json = serde_json::to_string(&config).map_err(err_str)?;
    let cfg_path = project
        .config_path
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&project.root).join(".warmstart").join("project.json"));
    if let Some(parent) = cfg_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&cfg_path, format!("{serialized}\n"));
    project.config_path = Some(cfg_path.to_string_lossy().into_owned());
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
    slots.sort_by(|a, b| a.0.cmp(&b.0));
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
    size: usize,
) -> Result<(), String> {
    let members: Vec<String> = (1..=size).map(|i| format!("ws{i}")).collect();
    let members_json = serde_json::to_string(&members).unwrap_or_else(|_| "[]".into());
    let resource_id = format!("workspace:{}", project.id);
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

    // Refuse migrating a dirty trunk checkout unless the caller explicitly allows it.
    if !allow_dirty_trunk && root.join(".git").exists() {
        let porcelain = git(&root, &["status", "--porcelain"]).map_err(err_str)?;
        if !porcelain.is_empty() {
            return Err(
                "trunk checkout has uncommitted or untracked files; commit or clean them before migrating"
                    .to_string(),
            );
        }
    }

    let now = now_ms();
    let target = project_landing_target(&project);
    let pool_size = project_pool_size(state, &project);
    let pool_dir = PathBuf::from(format!("{}_workspaces", project.root));
    let mut warnings: Vec<String> = Vec::new();
    let mut rebuilt_workspaces: usize = 0;
    let kept_jj_dir: bool;

    if from_vcs == "git" && to_vcs == "jj" {
        let jj_backend = JjBackend;
        jj_backend
            .init_colocated(&root, &target)
            .map_err(err_str)?;

        // Rebuild workspace pool as colocated jj workspaces.
        let existing_slots = collect_pool_slots(&pool_dir);
        for (name, ws_path) in &existing_slots {
            let ws_str = ws_path.to_string_lossy().into_owned();
            let _ = git(&root, &["worktree", "remove", "--force", &ws_str]);
            let _ = run_jj(&root, &["workspace", "forget", name]);
            if let Err(err) = remove_dir_all_writable(ws_path) {
                warnings.push(format!("could not remove old slot {name}: {err}"));
            }
        }
        let _ = git(&root, &["worktree", "prune"]);

        if pool_size > 0 {
            std::fs::create_dir_all(&pool_dir)
                .map_err(|e| format!("could not create workspace pool dir: {e}"))?;
            for i in 1..=pool_size {
                let name = format!("ws{i}");
                let ws_path = pool_dir.join(&name);
                let _ = run_jj(&root, &["workspace", "forget", &name]);
                if ws_path.exists() {
                    let _ = remove_dir_all_writable(&ws_path);
                }
                jj_backend
                    .add_workspace(&root, &ws_path, &target)
                    .map_err(err_str)?;
                rebuilt_workspaces += 1;
            }
        }
        update_workspace_resource(state, &project, pool_size)?;
        kept_jj_dir = false;
    } else if from_vcs == "jj" && to_vcs == "git" {
        // Export jj bookmarks back into Git refs before rebuilding Git worktrees.
        let root_str = root.to_string_lossy().into_owned();
        if root.join(".jj").exists() && warmstart_os::which("jj").is_some() {
            if let Err(err) = run_jj(&root, &["-R", &root_str, "git", "export"]) {
                warnings.push(format!("jj git export warning: {err}"));
            }
        }

        let existing_slots = collect_pool_slots(&pool_dir);
        for (name, ws_path) in &existing_slots {
            if root.join(".jj").exists() && warmstart_os::which("jj").is_some() {
                let _ = run_jj(&root, &["-R", &root_str, "workspace", "forget", name]);
            }
            if let Err(err) = remove_dir_all_writable(ws_path) {
                warnings.push(format!("could not remove old jj slot {name}: {err}"));
            }
        }
        let _ = git(&root, &["worktree", "prune"]);

        // Colocated jj leaves Git HEAD detached; re-attach HEAD to the landing target branch.
        if let Err(err) = git(&root, &["checkout", &target]) {
            warnings.push(format!("could not re-attach HEAD to '{target}': {err}"));
        }

        if pool_size > 0 {
            let backend = GitBackend;
            let mut pool = WorktreePool::new(&backend, &root, &pool_dir).map_err(err_str)?;
            pool.ensure(pool_size, &target).map_err(err_str)?;
            rebuilt_workspaces = pool_size;
        }
        update_workspace_resource(state, &project, pool_size)?;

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
    let detail_val = json!({
        "rebuiltWorkspaces": rebuilt_workspaces,
        "keptJjDir": kept_jj_dir,
        "warnings": warnings,
    });
    let detail = serde_json::to_string(&detail_val).unwrap_or_else(|_| "{}".into());
    if (from_vcs == "git" || from_vcs == "jj") && (to_vcs == "git" || to_vcs == "jj") {
        state
            .db
            .write(|tx| {
                tx.execute(
                    "insert into vcs_migrations
                        (id, project_id, from_vcs, to_vcs, status, started_at, finished_at, detail_json)
                     values (?, ?, ?, ?, 'completed', ?, ?, ?)",
                    (&mig_id, &project.id, &from_vcs, to_vcs, now, finished_at, &detail),
                )?;
                Ok(())
            })
            .map_err(err_str)?;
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
}
