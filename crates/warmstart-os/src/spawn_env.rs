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

/// Read the command line of `pid`, or `None` if unavailable.
pub fn read_process_command_line(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }

    #[cfg(target_os = "linux")]
    {
        let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let joined = bytes
            .split(|&b| b == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        let trimmed = joined.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    #[cfg(windows)]
    {
        use std::process::Stdio;
        let filter = format!("ProcessId={pid}");
        let script = format!("(Get-CimInstance Win32_Process -Filter \"{filter}\").CommandLine");
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        hide_window(&mut cmd);
        let output = cmd.output().ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    {
        use std::process::Stdio;
        let output = Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "args="])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }
}

/// Confirm `pid` is alive and its command line carries the exact `session_id` Warmstart minted.
///
/// Fails closed (`false`) if the command line cannot be read.
pub fn process_owns_session(pid: u32, session_id: &str) -> bool {
    if pid == 0 || session_id.trim().is_empty() || !crate::lock::is_pid_alive(pid) {
        return false;
    }
    read_process_command_line(pid).is_some_and(|cmd| cmd.contains(session_id))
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

    #[test]
    fn process_owns_session_fails_closed_for_invalid_or_mismatched_inputs() {
        assert!(!process_owns_session(0, "abc"));
        assert!(!process_owns_session(std::process::id(), ""));
        assert!(!process_owns_session(
            std::process::id(),
            "nonexistent-session-uuid-t1719"
        ));
    }
}
