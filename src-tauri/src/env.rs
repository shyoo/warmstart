//! Scrubbed environment construction, binary resolution, and detached process setup.
//!
//! Mirrors `src/daemon/which.ts` and `crates/warmstart-os/src/spawn_env.rs`:
//! - Prefix-denies `CLAUDE*` and `ANTHROPIC_*` (case-insensitive) so a spawned daemon never
//!   inherits host session identity, sockets, or config dirs.
//! - Preserves existing Windows `Path`/`PATH` key casing instead of duplicating `PATH`.
//! - Never hard-codes any machine-specific absolute path.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Returns `true` if `key` must be stripped from a spawned child's environment.
///
/// Matches `/^(CLAUDE|ANTHROPIC_)/i` from `src/daemon/which.ts`.
pub fn is_denied_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.starts_with("CLAUDE") || upper.starts_with("ANTHROPIC_")
}

/// Filter an arbitrary environment iterator, dropping every denied prefix key while
/// preserving the original casing of kept keys.
pub fn scrub_env<I, K, V>(vars: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<String>,
    V: Into<String>,
{
    let mut env = BTreeMap::new();
    for (k, v) in vars {
        let key = k.into();
        if is_denied_env_key(&key) {
            continue;
        }
        env.insert(key, v.into());
    }
    env
}

/// Return the spelling of `PATH` present in `env` (`Path` on Windows when present),
/// defaulting to `"PATH"`.
pub fn path_key(env: &BTreeMap<String, String>) -> String {
    if cfg!(windows) {
        env.keys()
            .find(|k| k.eq_ignore_ascii_case("PATH"))
            .cloned()
            .unwrap_or_else(|| "PATH".to_string())
    } else {
        "PATH".to_string()
    }
}

/// Augment `PATH` on non-Windows platforms so GUI-launched shells can find user/Homebrew CLIs.
pub fn augment_path(env_path: Option<&str>) -> String {
    let current = env_path.unwrap_or("");
    #[cfg(windows)]
    {
        current.to_string()
    }
    #[cfg(not(windows))]
    {
        let mut dirs: Vec<String> = current
            .split(':')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        let mut extra = Vec::new();
        if let Some(home) = std::env::var_os("HOME") {
            extra.push(PathBuf::from(home).join(".local/bin"));
        }
        extra.push(PathBuf::from("/opt/homebrew/bin"));
        extra.push(PathBuf::from("/opt/homebrew/sbin"));
        extra.push(PathBuf::from("/usr/local/bin"));

        let mut prepend = Vec::new();
        for dir in extra {
            if !dir.exists() {
                continue;
            }
            let s = dir.to_string_lossy().into_owned();
            if !dirs.iter().any(|existing| existing == &s) {
                prepend.push(s);
            }
        }
        prepend.extend(dirs);
        prepend.join(":")
    }
}

/// Build the scrubbed environment passed to a spawned `warmstart-daemon`.
///
/// Never forwards `CLAUDE*`, `ANTHROPIC_*`, or `ELECTRON_RUN_AS_NODE`.
pub fn daemon_spawn_env(data_dir: Option<&Path>) -> BTreeMap<String, String> {
    let mut env = scrub_env(std::env::vars());
    env.remove("ELECTRON_RUN_AS_NODE");
    let key = path_key(&env);
    let augmented = augment_path(env.get(&key).map(String::as_str));
    env.insert(key, augmented);
    if let Some(dir) = data_dir {
        env.insert(
            "WARMSTART_DATA_DIR".to_string(),
            dir.to_string_lossy().into_owned(),
        );
    }
    env
}

/// Configure `cmd` to run detached from console/stdio so the daemon outlives the desktop window.
pub fn configure_detached_command(cmd: &mut Command) {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP detaches without flashing a console or
        // allocating a hidden conhost.exe (~7 MB WS), matching libuv's `detached: true`.
        // Never combine DETACHED_PROCESS with CREATE_NO_WINDOW.
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
}

/// Platform filename of the Rust daemon binary.
pub fn daemon_binary_name() -> &'static str {
    if cfg!(windows) {
        "warmstart-daemon.exe"
    } else {
        "warmstart-daemon"
    }
}

/// Locate the `warmstart-daemon` binary via explicit env override, sibling/bundled paths,
/// or dev workspace ancestors relative to `current_exe`.
pub fn resolve_daemon_binary(
    override_env: Option<&str>,
    current_exe: Option<&Path>,
    resource_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    resolve_daemon_binary_with_profile(override_env, current_exe, resource_dir, !cfg!(debug_assertions))
}

/// Profile-parameterized variant of [`resolve_daemon_binary`] that prefers `target/release` when
/// `prefer_release` is `true` and `target/debug` otherwise.
pub fn resolve_daemon_binary_with_profile(
    override_env: Option<&str>,
    current_exe: Option<&Path>,
    resource_dir: Option<&Path>,
    prefer_release: bool,
) -> Result<PathBuf, String> {
    let bin_name = daemon_binary_name();

    if let Some(raw) = override_env {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Ok(p);
            }
            return Err(format!(
                "WARMSTART_DAEMON_BIN not found at {}",
                p.display()
            ));
        }
    }

    let mut candidates = Vec::new();
    if let Some(exe) = current_exe {
        if let Some(exe_dir) = exe.parent() {
            candidates.push(exe_dir.join(bin_name));
            candidates.push(exe_dir.join("binaries").join(bin_name));
        }
    }
    if let Some(res_dir) = resource_dir {
        candidates.push(res_dir.join(bin_name));
        candidates.push(res_dir.join("binaries").join(bin_name));
    }
    if let Some(exe) = current_exe {
        let mut cursor = exe.parent();
        let profiles = if prefer_release {
            ["release", "debug"]
        } else {
            ["debug", "release"]
        };
        for _ in 0..4 {
            let Some(dir) = cursor else {
                break;
            };
            for profile in profiles {
                candidates.push(dir.join("target").join(profile).join(bin_name));
            }
            cursor = dir.parent();
        }
    }

    for candidate in candidates {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    Err(format!(
        "Could not locate {bin_name}. Set WARMSTART_DAEMON_BIN or place {bin_name} alongside the app binary."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("warmstart-tauri-env-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn denies_claude_and_anthropic_prefixes_case_insensitively() {
        assert!(is_denied_env_key("CLAUDE"));
        assert!(is_denied_env_key("CLAUDECODE"));
        assert!(is_denied_env_key("claude_config_dir"));
        assert!(is_denied_env_key("Claude_Code_Host_Session_Id"));
        assert!(is_denied_env_key("ANTHROPIC_API_KEY"));
        assert!(is_denied_env_key("anthropic_base_url"));
        assert!(is_denied_env_key("Anthropic_Custom_Var"));

        assert!(!is_denied_env_key("ANTHROPIC"));
        assert!(!is_denied_env_key("MY_CLAUDE_VAR"));
        assert!(!is_denied_env_key("Path"));
        assert!(!is_denied_env_key("PATH"));
        assert!(!is_denied_env_key("SystemRoot"));
        assert!(!is_denied_env_key("WARMSTART_DATA_DIR"));
    }

    #[test]
    fn scrub_env_drops_denied_keys_and_keeps_others() {
        let scrubbed = scrub_env([
            ("CLAUDE", "1"),
            ("CLAUDECODE", "1"),
            ("claude_config_dir", r"C:\Users\me\.claude"),
            ("ANTHROPIC_API_KEY", "sk-ant-secret"),
            ("anthropic_base_url", "https://example.invalid"),
            ("ANTHROPIC", "keep-no-underscore"),
            ("MY_CLAUDE_VAR", "keep-not-prefix"),
            ("Path", r"C:\Windows\System32"),
            ("SystemRoot", r"C:\Windows"),
            ("WARMSTART_DATA_DIR", r"C:\Data"),
        ]);

        assert_eq!(scrubbed.len(), 5);
        assert_eq!(
            scrubbed.get("ANTHROPIC").map(String::as_str),
            Some("keep-no-underscore")
        );
        assert_eq!(
            scrubbed.get("MY_CLAUDE_VAR").map(String::as_str),
            Some("keep-not-prefix")
        );
        assert_eq!(
            scrubbed.get("Path").map(String::as_str),
            Some(r"C:\Windows\System32")
        );
        assert_eq!(
            scrubbed.get("SystemRoot").map(String::as_str),
            Some(r"C:\Windows")
        );
        assert_eq!(
            scrubbed.get("WARMSTART_DATA_DIR").map(String::as_str),
            Some(r"C:\Data")
        );
    }

    #[test]
    fn daemon_spawn_env_never_duplicates_path_or_forwards_denied_keys() {
        let data_dir = PathBuf::from(r"C:\Temp\warmstart-data");
        let env = daemon_spawn_env(Some(&data_dir));
        for key in env.keys() {
            assert!(
                !is_denied_env_key(key),
                "daemon_spawn_env leaked denied key: {key}"
            );
        }
        assert!(!env.contains_key("ELECTRON_RUN_AS_NODE"));
        let path_keys: Vec<_> = env
            .keys()
            .filter(|k| k.eq_ignore_ascii_case("PATH"))
            .collect();
        assert_eq!(path_keys.len(), 1, "expected exactly one PATH key");
        assert_eq!(
            env.get("WARMSTART_DATA_DIR").map(String::as_str),
            Some(r"C:\Temp\warmstart-data")
        );
    }

    #[cfg(windows)]
    #[test]
    fn path_key_preserves_windows_mixed_case() {
        let mut map = BTreeMap::new();
        map.insert("Path".to_string(), r"C:\Windows".to_string());
        assert_eq!(path_key(&map), "Path");
    }

    #[test]
    fn resolve_daemon_binary_respects_override_sibling_and_resource_dir() {
        let dir = make_temp_dir("resolve");
        let bin_name = daemon_binary_name();

        let override_bin = dir.join("custom-daemon.bin");
        std::fs::write(&override_bin, b"stub").unwrap();
        let resolved = resolve_daemon_binary(
            Some(override_bin.to_str().unwrap()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(resolved, override_bin);

        let missing = dir.join("does-not-exist");
        let err = resolve_daemon_binary(Some(missing.to_str().unwrap()), None, None)
            .expect_err("missing override must error");
        assert!(err.contains("WARMSTART_DAEMON_BIN"));

        let fake_exe_dir = dir.join("app");
        std::fs::create_dir_all(&fake_exe_dir).unwrap();
        let fake_exe = fake_exe_dir.join("warmstart-app");
        let sibling_bin = fake_exe_dir.join(bin_name);
        std::fs::write(&sibling_bin, b"stub").unwrap();
        let resolved_sibling = resolve_daemon_binary(None, Some(&fake_exe), None).unwrap();
        assert_eq!(resolved_sibling, sibling_bin);

        let res_dir = dir.join("resources");
        let res_binaries = res_dir.join("binaries");
        std::fs::create_dir_all(&res_binaries).unwrap();
        let res_bin = res_binaries.join(bin_name);
        std::fs::write(&res_bin, b"stub").unwrap();
        let other_exe = dir.join("isolated").join("warmstart-app");
        let resolved_res =
            resolve_daemon_binary(None, Some(&other_exe), Some(&res_dir)).unwrap();
        assert_eq!(resolved_res, res_bin);

        let empty_dir = dir.join("empty");
        std::fs::create_dir_all(&empty_dir).unwrap();
        let err_none =
            resolve_daemon_binary(None, Some(&empty_dir.join("app")), Some(&empty_dir))
                .expect_err("missing binary must error");
        assert!(err_none.contains("WARMSTART_DAEMON_BIN"));
        assert!(err_none.contains(bin_name));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_daemon_binary_respects_profile_preference() {
        let dir = make_temp_dir("resolve-profile");
        let bin_name = daemon_binary_name();
        let debug_bin = dir.join("target").join("debug").join(bin_name);
        let release_bin = dir.join("target").join("release").join(bin_name);
        std::fs::create_dir_all(debug_bin.parent().unwrap()).unwrap();
        std::fs::create_dir_all(release_bin.parent().unwrap()).unwrap();
        std::fs::write(&debug_bin, b"debug").unwrap();
        std::fs::write(&release_bin, b"release").unwrap();

        let fake_exe = dir.join("src-tauri").join("target").join("release").join("warmstart-tauri");
        let rel = resolve_daemon_binary_with_profile(None, Some(&fake_exe), None, true).unwrap();
        assert_eq!(rel, release_bin);

        let dbg = resolve_daemon_binary_with_profile(None, Some(&fake_exe), None, false).unwrap();
        assert_eq!(dbg, debug_bin);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
