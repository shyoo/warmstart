//! Scrubbed environment construction for spawned agent CLIs.
//!
//! Mirrors `spawnEnv()` in `src/daemon/which.ts` and `windowsHide: true` in `src/daemon/spawn.ts`:
//! - Prefix-denies `CLAUDE*` and `ANTHROPIC_*` (case-insensitive) so a child CLI never inherits
//!   host session identity, sockets, or config dirs.
//! - Preserves the existing Windows `Path`/`PATH` key casing instead of duplicating `PATH`.

use std::collections::BTreeMap;
use std::process::Command;

use crate::which::{augment_path, path_key};

/// Returns `true` if `key` must be stripped from a spawned child's environment.
///
/// Matches `/^(CLAUDE|ANTHROPIC_)/i` from `src/daemon/which.ts`.
pub fn is_denied_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.starts_with("CLAUDE") || upper.starts_with("ANTHROPIC_")
}

/// Filter an arbitrary environment iterator, dropping every denied prefix key.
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

/// Build the base scrubbed environment for any spawned agent CLI.
///
/// Never returns raw `std::env::vars()` unscrubbed.
pub fn spawn_env() -> BTreeMap<String, String> {
    let mut env = scrub_env(std::env::vars());
    let key = path_key(&env);
    let augmented = augment_path(env.get(&key).map(String::as_str));
    env.insert(key, augmented);
    env
}

/// Build `spawn_env()` and then apply explicit adapter overrides.
///
/// On Windows, overriding `PATH` in any casing updates the existing `path_key` so duplicate
/// `Path`/`PATH` entries cannot occur.
pub fn spawn_env_with_overrides<I, K, V>(overrides: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<String>,
    V: Into<String>,
{
    let mut env = spawn_env();
    for (k, v) in overrides {
        let key = k.into();
        let value = v.into();
        if cfg!(windows) && key.eq_ignore_ascii_case("PATH") {
            let existing = path_key(&env);
            env.insert(existing, value);
        } else {
            env.insert(key, value);
        }
    }
    env
}

/// Replace `cmd`'s environment with `spawn_env()`.
pub fn configure_command_env(cmd: &mut Command) -> &mut Command {
    cmd.env_clear().envs(spawn_env())
}

/// Hide console windows on Windows spawns (`CREATE_NO_WINDOW`, matching `windowsHide: true`).
#[cfg(windows)]
pub fn hide_window(cmd: &mut Command) -> &mut Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW)
}

/// No-op on non-Windows platforms.
#[cfg(not(windows))]
pub fn hide_window(cmd: &mut Command) -> &mut Command {
    cmd
}

/// Kill a Warmstart-owned child process tree by PID (never by image name).
#[cfg(windows)]
pub fn kill_process_tree(pid: u32) {
    use std::process::Stdio;
    if pid == 0 {
        return;
    }
    let mut cmd = Command::new("taskkill");
    cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    hide_window(&mut cmd);
    let _ = cmd.status();
}

/// Kill a Warmstart-owned child process group (and fallback root PID) on Unix.
#[cfg(not(windows))]
pub fn kill_process_tree(pid: u32) {
    use std::process::Stdio;
    if pid == 0 {
        return;
    }
    let _ = Command::new("kill")
        .args(["-KILL", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denies_claude_and_anthropic_prefixes_case_insensitively() {
        assert!(is_denied_env_key("CLAUDE"));
        assert!(is_denied_env_key("CLAUDECODE"));
        assert!(is_denied_env_key("claude_code_messaging_token"));
        assert!(is_denied_env_key("Claude_Config_Dir"));
        assert!(is_denied_env_key("ANTHROPIC_API_KEY"));
        assert!(is_denied_env_key("anthropic_base_url"));
        assert!(is_denied_env_key("Anthropic_Future_Flag"));

        // Non-matching keys must pass through.
        assert!(!is_denied_env_key("ANTHROPIC"));
        assert!(!is_denied_env_key("MY_CLAUDE_VAR"));
        assert!(!is_denied_env_key("SystemRoot"));
        assert!(!is_denied_env_key("Path"));
        assert!(!is_denied_env_key("PATH"));
    }

    #[test]
    fn scrub_env_drops_only_denied_keys() {
        let scrubbed = scrub_env([
            ("CLAUDE_CODE_HOST_SESSION_ID", "secret-1"),
            ("claude_config_dir", r"C:\Users\me\.claude"),
            ("ANTHROPIC_API_KEY", "sk-ant-123"),
            ("anthropic_auth_token", "tok"),
            ("ANTHROPIC", "keep-no-underscore"),
            ("Path", r"C:\Windows\System32"),
            ("SystemRoot", r"C:\Windows"),
        ]);

        assert_eq!(scrubbed.len(), 3);
        assert_eq!(
            scrubbed.get("ANTHROPIC").map(String::as_str),
            Some("keep-no-underscore")
        );
        assert_eq!(
            scrubbed.get("Path").map(String::as_str),
            Some(r"C:\Windows\System32")
        );
        assert_eq!(
            scrubbed.get("SystemRoot").map(String::as_str),
            Some(r"C:\Windows")
        );
    }

    #[test]
    fn live_spawn_env_contains_no_denied_keys_and_single_path_key() {
        let env = spawn_env();
        for key in env.keys() {
            assert!(
                !is_denied_env_key(key),
                "spawn_env leaked denied key: {key}"
            );
        }
        let path_keys: Vec<_> = env
            .keys()
            .filter(|k| k.eq_ignore_ascii_case("PATH"))
            .collect();
        assert_eq!(path_keys.len(), 1, "expected exactly one PATH key");
    }
}
