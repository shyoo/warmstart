//! Integration tests for Wave 10 native helper resolution, MCP config writing, and
//! `warmstart-agent` shim injection (`crates/warmstart-daemon/src/runtime/helpers.rs`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use uuid::Uuid;
use warmstart_daemon::runtime::helpers::{
    prepare_agent_cli_env, remove_mcp_config, resolve_rust_helper_bin, write_mcp_config,
    HelperResolveOptions, McpTier,
};
use warmstart_os::same_path;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "warmstart-w10-helpers-{tag}-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn bin_name(base: &str) -> String {
    if cfg!(windows) {
        format!("{base}.exe")
    } else {
        base.to_string()
    }
}

fn touch_file(path: &Path) -> PathBuf {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dir");
    }
    fs::write(path, b"stub").expect("write stub file");
    path.to_path_buf()
}

#[test]
fn resolve_rust_helper_bin_follows_full_precedence_and_deduplicates() {
    let tmp = TempDir::new("precedence");
    let exe_dir = tmp.0.join("exe");
    let resources_dir = tmp.0.join("resources");
    let app_root = tmp.0.join("app");
    fs::create_dir_all(&exe_dir).expect("exe dir");

    let exe_path = exe_dir.join(bin_name("warmstart-daemon"));
    let agent_file = bin_name("warmstart-agent");
    let mcp_file = bin_name("warmstart-mcp");

    let opts = HelperResolveOptions {
        env: BTreeMap::new(),
        exe_path: Some(exe_path),
        app_root: Some(app_root.clone()),
        resources_path: Some(resources_dir.clone()),
    };

    // Unknown names always return None.
    assert!(resolve_rust_helper_bin("unknown-tool", &opts).is_none());
    // Nothing present yet.
    assert!(resolve_rust_helper_bin("warmstart-agent", &opts).is_none());
    assert!(resolve_rust_helper_bin("warmstart-mcp", &opts).is_none());

    // Build all 8 candidates in reverse precedence order so each new file must win.
    let ordered_candidates = [
        exe_dir.join(&agent_file),
        exe_dir.join("bin").join(&agent_file),
        resources_dir.join("bin").join(&agent_file),
        resources_dir.join(&agent_file),
        app_root.join("resources").join("bin").join(&agent_file),
        app_root.join("bin").join(&agent_file),
        app_root.join("target").join("release").join(&agent_file),
        app_root.join("target").join("debug").join(&agent_file),
    ];

    for candidate in ordered_candidates.iter().rev() {
        touch_file(candidate);
        let found = resolve_rust_helper_bin("warmstart-agent", &opts)
            .expect("candidate should resolve");
        assert!(
            same_path(&found, candidate),
            "expected {} to win, got {}",
            candidate.display(),
            found.display()
        );
    }

    // Same check for warmstart-mcp when only app_root/target/debug exists.
    let mcp_debug = touch_file(&app_root.join("target").join("debug").join(&mcp_file));
    let found_mcp =
        resolve_rust_helper_bin("warmstart-mcp", &opts).expect("mcp debug should resolve");
    assert!(same_path(&found_mcp, &mcp_debug));

    // Overlapping exe_dir and resources_path/bin deduplicates cleanly.
    let overlap_root = tmp.0.join("overlap");
    let overlap_exe = overlap_root.join("bin").join(bin_name("warmstart-daemon"));
    let overlap_opts = HelperResolveOptions {
        env: BTreeMap::new(),
        exe_path: Some(overlap_exe),
        app_root: Some(overlap_root.clone()),
        resources_path: Some(overlap_root.clone()),
    };
    let overlap_bin = touch_file(&overlap_root.join("bin").join(&agent_file));
    let found_overlap =
        resolve_rust_helper_bin("warmstart-agent", &overlap_opts).expect("overlap resolves");
    assert!(same_path(&found_overlap, &overlap_bin));
}

#[test]
fn resolve_rust_helper_bin_honors_explicit_overrides_without_fallback() {
    let tmp = TempDir::new("override");
    let exe_dir = tmp.0.join("exe");
    let exe_path = exe_dir.join(bin_name("warmstart-daemon"));
    let agent_file = bin_name("warmstart-agent");
    let mcp_file = bin_name("warmstart-mcp");

    // Seed fallback binaries right beside exe_dir to prove bad overrides do NOT fall back.
    touch_file(&exe_dir.join(&agent_file));
    touch_file(&exe_dir.join(&mcp_file));

    let custom_agent = touch_file(&tmp.0.join("custom").join("my-agent.bin"));
    let custom_mcp = touch_file(&tmp.0.join("custom").join("my-mcp.bin"));
    let missing_path = tmp.0.join("custom").join("does-not-exist");
    let dir_path = tmp.0.join("custom");

    // Valid overrides win over exe_dir.
    let mut env = BTreeMap::new();
    env.insert(
        "WARMSTART_AGENT_BIN".to_string(),
        custom_agent.to_string_lossy().into_owned(),
    );
    env.insert(
        "WARMSTART_MCP_BIN".to_string(),
        custom_mcp.to_string_lossy().into_owned(),
    );
    let opts = HelperResolveOptions {
        env,
        exe_path: Some(exe_path.clone()),
        app_root: None,
        resources_path: None,
    };
    assert!(same_path(
        resolve_rust_helper_bin("warmstart-agent", &opts).expect("agent override"),
        &custom_agent
    ));
    assert!(same_path(
        resolve_rust_helper_bin("warmstart-mcp", &opts).expect("mcp override"),
        &custom_mcp
    ));

    // Missing file override returns None (no fallback).
    let mut missing_env = BTreeMap::new();
    missing_env.insert(
        "WARMSTART_AGENT_BIN".to_string(),
        missing_path.to_string_lossy().into_owned(),
    );
    let missing_opts = HelperResolveOptions {
        env: missing_env,
        exe_path: Some(exe_path.clone()),
        app_root: None,
        resources_path: None,
    };
    assert!(resolve_rust_helper_bin("warmstart-agent", &missing_opts).is_none());

    // Directory override returns None (no fallback).
    let mut dir_env = BTreeMap::new();
    dir_env.insert(
        "WARMSTART_MCP_BIN".to_string(),
        dir_path.to_string_lossy().into_owned(),
    );
    let dir_opts = HelperResolveOptions {
        env: dir_env,
        exe_path: Some(exe_path),
        app_root: None,
        resources_path: None,
    };
    assert!(resolve_rust_helper_bin("warmstart-mcp", &dir_opts).is_none());
}

#[test]
fn write_and_remove_mcp_config_enforces_tier_isolation_and_no_electron_flag() {
    let tmp = TempDir::new("mcp");
    let data_dir = tmp.0.join("data");
    let mcp_bin = touch_file(&tmp.0.join("bin").join(bin_name("warmstart-mcp")));

    // Attempt to escalate tier via opts.env and leak ELECTRON_RUN_AS_NODE.
    let mut poisoned_env = BTreeMap::new();
    poisoned_env.insert("WARMSTART_TIER".to_string(), "controller".to_string());
    poisoned_env.insert("ELECTRON_RUN_AS_NODE".to_string(), "1".to_string());
    poisoned_env.insert(
        "WARMSTART_MCP_BIN".to_string(),
        mcp_bin.to_string_lossy().into_owned(),
    );
    let opts = HelperResolveOptions {
        env: poisoned_env,
        exe_path: None,
        app_root: None,
        resources_path: None,
    };

    let worker_cfg_path = write_mcp_config(&data_dir, "sess-worker", McpTier::Worker, &opts)
        .expect("write worker config")
        .expect("mcp bin present");
    assert!(same_path(
        &worker_cfg_path,
        data_dir.join("mcp").join("sess-worker.json")
    ));

    let raw = fs::read_to_string(&worker_cfg_path).expect("read config json");
    let parsed: Value = serde_json::from_str(&raw).expect("parse config json");
    let server = &parsed["mcpServers"]["warmstart"];
    assert!(same_path(
        server["command"].as_str().expect("command string"),
        &mcp_bin
    ));
    assert_eq!(server["args"], serde_json::json!([]));
    assert_eq!(server["env"]["WARMSTART_SESSION_ID"], "sess-worker");
    // Security invariant: tier comes ONLY from the McpTier parameter, never opts.env.
    assert_eq!(server["env"]["WARMSTART_TIER"], "worker");
    assert!(same_path(
        server["env"]["WARMSTART_DATA_DIR"]
            .as_str()
            .expect("data dir string"),
        &data_dir
    ));
    assert!(server["env"].get("ELECTRON_RUN_AS_NODE").is_none());

    let ctrl_cfg_path = write_mcp_config(&data_dir, "sess-ctrl", McpTier::Controller, &opts)
        .expect("write controller config")
        .expect("mcp bin present");
    let ctrl_parsed: Value =
        serde_json::from_str(&fs::read_to_string(&ctrl_cfg_path).expect("read ctrl json"))
            .expect("parse ctrl json");
    assert_eq!(
        ctrl_parsed["mcpServers"]["warmstart"]["env"]["WARMSTART_TIER"],
        "controller"
    );

    // remove_mcp_config deletes the file and is idempotent on missing files.
    remove_mcp_config(&data_dir, "sess-worker");
    assert!(!worker_cfg_path.exists());
    remove_mcp_config(&data_dir, "sess-worker");
    remove_mcp_config(&data_dir, "never-existed");
}

#[test]
fn prepare_agent_cli_env_writes_native_shims_preserves_path_casing_and_strips_electron_var() {
    let tmp = TempDir::new("agent-env");
    let data_dir = tmp.0.join("data");
    let agent_bin = touch_file(&tmp.0.join("bin").join(bin_name("warmstart-agent")));

    let mut resolve_env = BTreeMap::new();
    resolve_env.insert(
        "WARMSTART_AGENT_BIN".to_string(),
        agent_bin.to_string_lossy().into_owned(),
    );
    let opts = HelperResolveOptions {
        env: resolve_env,
        exe_path: None,
        app_root: None,
        resources_path: None,
    };

    let mut child_env = BTreeMap::new();
    child_env.insert("Path".to_string(), "C:\\Windows\\System32".to_string());
    child_env.insert("ELECTRON_RUN_AS_NODE".to_string(), "1".to_string());
    child_env.insert("electron_run_as_node".to_string(), "1".to_string());

    let ok = prepare_agent_cli_env(
        &data_dir,
        "tok-secret-123",
        "http://127.0.0.1:43210/agent",
        &mut child_env,
        &opts,
    )
    .expect("prepare agent cli env");
    assert!(ok);

    // Verify shim contents and security invariants.
    let bin_dir = data_dir.join("bin");
    let cmd_path = bin_dir.join("warmstart-agent.cmd");
    let ps1_path = bin_dir.join("warmstart-agent.ps1");
    let sh_path = bin_dir.join("warmstart-agent");

    let cmd = fs::read_to_string(&cmd_path).expect("read .cmd shim");
    let ps1 = fs::read_to_string(&ps1_path).expect("read .ps1 shim");
    let sh = fs::read_to_string(&sh_path).expect("read POSIX shim");

    assert!(ps1.is_ascii(), ".ps1 shim must be pure ASCII");
    assert!(ps1.contains("$MyInvocation.ExpectingInput"));
    assert!(ps1.contains("$env:WARMSTART_AGENT_BIN"));
    assert!(ps1.contains("@args"));
    assert!(cmd.contains("%WARMSTART_AGENT_BIN%"));
    assert!(sh.starts_with("#!/bin/sh\n"));
    assert!(sh.contains("$WARMSTART_AGENT_BIN"));

    let temp_marker = tmp.0.to_string_lossy().into_owned();
    let agent_bin_str = agent_bin.to_string_lossy().into_owned();
    for (label, body) in [("cmd", &cmd), ("ps1", &ps1), ("sh", &sh)] {
        assert!(
            !body.contains("ELECTRON_RUN_AS_NODE"),
            "{label} shim must not mention ELECTRON_RUN_AS_NODE"
        );
        assert!(
            !body.contains(&temp_marker),
            "{label} shim must not embed machine/temp paths"
        );
        assert!(
            !body.contains(&agent_bin_str),
            "{label} shim must not embed resolved binary path"
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&sh_path)
            .expect("sh metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    // Tampered shim is rewritten cleanly on next call (write_if_changed).
    fs::write(&ps1_path, "tampered").expect("tamper ps1");
    assert!(prepare_agent_cli_env(
        &data_dir,
        "tok-secret-123",
        "http://127.0.0.1:43210/agent",
        &mut BTreeMap::new(),
        &opts,
    )
    .expect("rewrite tampered shim"));
    assert_eq!(fs::read_to_string(&ps1_path).expect("re-read ps1"), ps1);

    // Path key casing preserved without duplicating `PATH` alongside `Path`.
    let path_keys: Vec<&String> = child_env
        .keys()
        .filter(|k| k.eq_ignore_ascii_case("PATH"))
        .collect();
    assert_eq!(path_keys, vec![&"Path".to_string()]);
    let expected_sep = if cfg!(windows) { ";" } else { ":" };
    assert_eq!(
        child_env["Path"],
        format!("{}{expected_sep}C:\\Windows\\System32", bin_dir.display())
    );

    // ELECTRON_RUN_AS_NODE stripped case-insensitively.
    assert!(child_env
        .keys()
        .all(|k| !k.eq_ignore_ascii_case("ELECTRON_RUN_AS_NODE")));

    assert!(same_path(&child_env["WARMSTART_AGENT_BIN"], &agent_bin));
    assert_eq!(child_env["WARMSTART_AGENT_TOKEN"], "tok-secret-123");
    assert_eq!(
        child_env["WARMSTART_AGENT_URL"],
        "http://127.0.0.1:43210/agent"
    );
}

#[test]
fn absent_helpers_return_none_and_false_without_mutating_env_or_disk() {
    let tmp = TempDir::new("absent");
    let data_dir = tmp.0.join("data");
    let opts = HelperResolveOptions {
        env: BTreeMap::new(),
        exe_path: Some(tmp.0.join("empty").join(bin_name("warmstart-daemon"))),
        app_root: None,
        resources_path: None,
    };

    assert_eq!(
        write_mcp_config(&data_dir, "sess-1", McpTier::Worker, &opts).expect("ok none"),
        None
    );
    assert!(!data_dir.join("mcp").exists());

    let mut env = BTreeMap::new();
    env.insert("Path".to_string(), "C:\\Tools".to_string());
    env.insert("ELECTRON_RUN_AS_NODE".to_string(), "1".to_string());
    let before = env.clone();

    let prepared = prepare_agent_cli_env(
        &data_dir,
        "tok-unused",
        "http://127.0.0.1:43210/agent",
        &mut env,
        &opts,
    )
    .expect("ok false");
    assert!(!prepared);
    assert_eq!(env, before);
    assert!(!data_dir.join("bin").exists());
}
