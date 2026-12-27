//! Executable PATH lookup and Windows shim handling.
//!
//! Mirrors `src/daemon/which.ts` without spawning a shell.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Resolved command and prefix args ready for direct process spawning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launchable {
    pub command: PathBuf,
    pub prefix_args: Vec<String>,
}

/// Resolve `command` using the current process environment (`PATH` and `PATHEXT` on Windows).
pub fn which(command: impl AsRef<OsStr>) -> Option<PathBuf> {
    let path_env = find_env_os("PATH");
    let pathext_env = if cfg!(windows) {
        find_env_os("PATHEXT")
    } else {
        None
    };
    which_in(command, path_env.as_deref(), pathext_env.as_deref())
}

/// Resolve `command` against explicit `path_env` and optional `pathext_env`.
pub fn which_in(
    command: impl AsRef<OsStr>,
    path_env: Option<&OsStr>,
    pathext_env: Option<&OsStr>,
) -> Option<PathBuf> {
    let cmd = command.as_ref();
    if cmd.is_empty() {
        return None;
    }

    let cmd_path = Path::new(cmd);
    let pathext = parse_pathext(pathext_env);

    if cmd_path.is_absolute() {
        return resolve_candidate_with_exts(cmd_path, &pathext);
    }

    let raw_path_str = path_env.map(|p| p.to_string_lossy().into_owned());
    let augmented = augment_path(raw_path_str.as_deref());
    let search_path = OsString::from(augmented);

    for dir in std::env::split_paths(&search_path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let base = dir.join(cmd_path);
        if let Some(found) = resolve_candidate_with_exts(&base, &pathext) {
            return Some(found);
        }
    }
    None
}

/// Augment a PATH string on POSIX platforms so user/Homebrew bin directories are searched first.
/// On Windows, returns `path_env` unchanged.
pub fn augment_path(path_env: Option<&str>) -> String {
    let sep = if cfg!(windows) { ";" } else { ":" };
    let mut dirs: Vec<String> = path_env
        .unwrap_or("")
        .split(sep)
        .filter(|d| !d.is_empty())
        .map(ToOwned::to_owned)
        .collect();

    if !cfg!(windows) {
        let mut extra = Vec::new();
        if let Some(home) = std::env::var_os("HOME") {
            extra.push(Path::new(&home).join(".local").join("bin"));
        }
        extra.push(PathBuf::from("/opt/homebrew/bin"));
        extra.push(PathBuf::from("/opt/homebrew/sbin"));
        extra.push(PathBuf::from("/usr/local/bin"));

        let mut prepend = Vec::new();
        for candidate in extra {
            let s = candidate.to_string_lossy().into_owned();
            if !dirs.iter().any(|d| d == &s) && candidate.exists() {
                prepend.push(s);
            }
        }
        if !prepend.is_empty() {
            prepend.extend(dirs);
            dirs = prepend;
        }
    }

    dirs.join(sep)
}

/// Return the spelling under which `PATH` exists in `env` (`Path` on Windows when present).
pub fn path_key(env: &BTreeMap<String, String>) -> String {
    if !cfg!(windows) {
        return "PATH".to_string();
    }
    env.keys()
        .find(|k| k.eq_ignore_ascii_case("PATH"))
        .cloned()
        .unwrap_or_else(|| "PATH".to_string())
}

/// Wrap `.cmd` / `.bat` shims on Windows via `cmd.exe /d /c <resolved>` (never `/s`).
///
/// Pair with [`format_cmd_invocation`] / [`std_command_for`] when actually spawning so `cmd.exe`
/// receives `/s /c "<quoted-command-line>"` verbatim and preserves spaces and embedded quotes.
pub fn launchable(resolved: impl AsRef<Path>) -> Launchable {
    let path = resolved.as_ref();
    if cfg!(windows) {
        let is_batch = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
        if is_batch {
            let comspec = std::env::var_os("COMSPEC")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("cmd.exe"));
            return Launchable {
                command: comspec,
                prefix_args: vec![
                    "/d".to_string(),
                    "/c".to_string(),
                    path.to_string_lossy().into_owned(),
                ],
            };
        }
    }
    Launchable {
        command: path.to_path_buf(),
        prefix_args: Vec::new(),
    }
}

/// Formatted command invocation ready for `std::process::Command` or `tokio::process::Command`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdInvocation {
    pub command: PathBuf,
    pub args: Vec<String>,
    /// Verbatim outer-quoted tail argument to pass with Windows `CommandExt::raw_arg`.
    pub raw_tail_arg: Option<String>,
}

/// Quote an argument for Windows command-line parsing (`CommandLineToArgvW` algorithm),
/// mirroring `quoteCmdArg` in `src/daemon/which.ts`.
pub fn quote_cmd_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    if !arg
        .chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '\\')
    {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let chars: Vec<char> = arg.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let mut bs = 0usize;
        while i < chars.len() && chars[i] == '\\' {
            bs += 1;
            i += 1;
        }
        if i == chars.len() {
            for _ in 0..(bs * 2) {
                out.push('\\');
            }
            break;
        } else if chars[i] == '"' {
            for _ in 0..(bs * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
        } else {
            for _ in 0..bs {
                out.push('\\');
            }
            out.push(chars[i]);
        }
        i += 1;
    }
    out.push('"');
    out
}

/// Format a `cmd.exe /c` invocation on Windows so `cmd.exe` does not strip quotes when multiple
/// arguments contain spaces or embedded quotes (mirrors `formatCmdInvocation` in
/// `src/daemon/which.ts`).
pub fn format_cmd_invocation(command: &Path, args: &[String]) -> CmdInvocation {
    format_cmd_invocation_for_platform(command, args, cfg!(windows))
}

fn format_cmd_invocation_for_platform(
    command: &Path,
    args: &[String],
    windows: bool,
) -> CmdInvocation {
    if !windows {
        return CmdInvocation {
            command: command.to_path_buf(),
            args: args.to_vec(),
            raw_tail_arg: None,
        };
    }
    let lower = command.to_string_lossy().to_ascii_lowercase();
    if !lower.ends_with("cmd.exe") && !lower.ends_with("cmd") {
        return CmdInvocation {
            command: command.to_path_buf(),
            args: args.to_vec(),
            raw_tail_arg: None,
        };
    }
    let Some(c_idx) = args
        .iter()
        .position(|a| a.eq_ignore_ascii_case("/c") || a.eq_ignore_ascii_case("/k"))
    else {
        return CmdInvocation {
            command: command.to_path_buf(),
            args: args.to_vec(),
            raw_tail_arg: None,
        };
    };
    let cmd_and_args = &args[c_idx + 1..];
    // Leave single-arg payloads untouched: callers pass raw shell strings like
    // `"set /p _="` or `"echo READY & ping -n 60 127.0.0.1"` after `/c`, and quoting
    // the whole string turns it into a single executable name.
    if cmd_and_args.len() < 2 {
        return CmdInvocation {
            command: command.to_path_buf(),
            args: args.to_vec(),
            raw_tail_arg: None,
        };
    }

    let mut out_args: Vec<String> = args[..c_idx]
        .iter()
        .filter(|a| !a.eq_ignore_ascii_case("/s"))
        .cloned()
        .collect();
    out_args.push("/s".to_string());
    out_args.push(args[c_idx].clone());

    let full_cmd = cmd_and_args
        .iter()
        .map(|a| quote_cmd_arg(a))
        .collect::<Vec<_>>()
        .join(" ");

    CmdInvocation {
        command: command.to_path_buf(),
        args: out_args,
        raw_tail_arg: Some(format!("\"{full_cmd}\"")),
    }
}

/// Build a `std::process::Command` with Windows `cmd.exe /s /c "<quoted>"` verbatim formatting.
pub fn std_command_for(command: &Path, args: &[String]) -> std::process::Command {
    let inv = format_cmd_invocation(command, args);
    let mut cmd = std::process::Command::new(&inv.command);
    cmd.args(&inv.args);
    #[cfg(windows)]
    if let Some(raw) = &inv.raw_tail_arg {
        use std::os::windows::process::CommandExt;
        cmd.raw_arg(raw);
    }
    cmd
}

fn find_env_os(target: &str) -> Option<OsString> {
    if cfg!(windows) {
        std::env::vars_os()
            .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case(target))
            .map(|(_, v)| v)
    } else {
        std::env::var_os(target)
    }
}

fn parse_pathext(pathext_env: Option<&OsStr>) -> Vec<String> {
    if !cfg!(windows) {
        return vec![String::new()];
    }
    let raw = pathext_env
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
    let exts: Vec<String> = raw
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if exts.is_empty() {
        vec![
            ".COM".to_string(),
            ".EXE".to_string(),
            ".BAT".to_string(),
            ".CMD".to_string(),
        ]
    } else {
        exts
    }
}

fn resolve_candidate_with_exts(base: &Path, pathext: &[String]) -> Option<PathBuf> {
    if cfg!(windows) {
        let has_ext = base.extension().is_some();
        if has_ext && is_executable_file(base) {
            return Some(base.to_path_buf());
        }
        let base_str = base.as_os_str();
        for ext in pathext {
            let mut candidate = OsString::with_capacity(base_str.len() + ext.len());
            candidate.push(base_str);
            candidate.push(ext);
            let candidate_path = PathBuf::from(candidate);
            if is_executable_file(&candidate_path) {
                return Some(candidate_path);
            }
        }
        if !has_ext && is_executable_file(base) {
            return Some(base.to_path_buf());
        }
        None
    } else if is_executable_file(base) {
        Some(base.to_path_buf())
    } else {
        None
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "warmstart-os-which-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn finds_host_cmd_on_windows() {
        let found_bare = which("cmd").expect("cmd on PATH");
        assert!(found_bare.is_file());
        let found_ext = which("cmd.exe").expect("cmd.exe on PATH");
        assert!(found_ext.is_file());
        assert!(which("warmstart-definitely-missing-command-xyz").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn respects_pathext_and_ignores_directories() {
        let tmp = TempDir::new("pathext");
        let decoy_dir = tmp.0.join("decoytool.exe");
        std::fs::create_dir_all(&decoy_dir).expect("create decoy dir");

        let cmd_path = tmp.0.join("mytool.CMD");
        let exe_path = tmp.0.join("mytool.EXE");
        std::fs::write(&cmd_path, "@echo hi\r\n").expect("write cmd");
        std::fs::write(&exe_path, "stub").expect("write exe");

        // Directory decoy must be ignored.
        assert!(which_in(
            "decoytool",
            Some(tmp.0.as_os_str()),
            Some(OsStr::new(".EXE;.CMD")),
        )
        .is_none());

        // .EXE comes before .CMD in explicit PATHEXT order.
        let found = which_in(
            "mytool",
            Some(tmp.0.as_os_str()),
            Some(OsStr::new(".EXE;.CMD")),
        )
        .expect("found mytool");
        assert_eq!(found, exe_path);

        // Custom PATHEXT puts .CMD first.
        let found_cmd = which_in(
            "mytool",
            Some(tmp.0.as_os_str()),
            Some(OsStr::new(".CMD;.EXE")),
        )
        .expect("found mytool.CMD");
        assert_eq!(found_cmd, cmd_path);

        // Absolute path lookup works and ignores missing files.
        assert_eq!(
            which_in(&cmd_path, Some(OsStr::new("")), None),
            Some(cmd_path.clone())
        );
        assert!(which_in(tmp.0.join("missing.exe"), Some(tmp.0.as_os_str()), None).is_none());
        assert!(which_in("", Some(tmp.0.as_os_str()), None).is_none());

        // `launchable` wraps `.cmd` with `/d /c` (never `/s`) and leaves `.exe` bare.
        let wrapped = launchable(&cmd_path);
        assert_eq!(
            wrapped.prefix_args,
            vec!["/d", "/c", cmd_path.to_string_lossy().as_ref()]
        );
        let direct = launchable(&exe_path);
        assert!(direct.prefix_args.is_empty());
        assert_eq!(direct.command, exe_path);
    }

    #[test]
    fn path_key_preserves_existing_casing_on_windows() {
        let mut env = BTreeMap::new();
        env.insert("Path".to_string(), r"C:\Windows\System32".to_string());
        if cfg!(windows) {
            assert_eq!(path_key(&env), "Path");
        } else {
            assert_eq!(path_key(&env), "PATH");
        }
        let empty = BTreeMap::new();
        assert_eq!(path_key(&empty), "PATH");
    }

    #[cfg(unix)]
    #[test]
    fn unix_requires_executable_bit() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("unix");
        let non_exec = tmp.0.join("tool");
        std::fs::write(&non_exec, "#!/bin/sh\n").expect("write non-exec");
        assert!(which_in("tool", Some(tmp.0.as_os_str()), None).is_none());

        let mut perms = std::fs::metadata(&non_exec).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&non_exec, perms).unwrap();
        assert_eq!(
            which_in("tool", Some(tmp.0.as_os_str()), None),
            Some(non_exec)
        );
    }

    #[test]
    fn quote_cmd_arg_matches_commandline_to_argv_rules() {
        assert_eq!(quote_cmd_arg(""), "\"\"");
        assert_eq!(quote_cmd_arg("--json"), "--json");
        assert_eq!(
            quote_cmd_arg(r"C:\Users\First Last\codex.CMD"),
            r#""C:\Users\First Last\codex.CMD""#
        );
        assert_eq!(
            quote_cmd_arg(r#"mcp_servers.warmstart.command="C:\\Apps\\mcp.exe""#),
            r#""mcp_servers.warmstart.command=\"C:\\Apps\\mcp.exe\"""#
        );
        assert_eq!(
            quote_cmd_arg(r"C:\dir with space\"),
            r#""C:\dir with space\\""#
        );
    }

    #[test]
    fn format_cmd_invocation_wraps_cmd_exe_with_s_and_outer_quotes() {
        let non_cmd = format_cmd_invocation_for_platform(
            Path::new("git.exe"),
            &["merge-base".to_string(), "main".to_string()],
            true,
        );
        assert_eq!(non_cmd.command, PathBuf::from("git.exe"));
        assert_eq!(non_cmd.args, vec!["merge-base", "main"]);
        assert!(non_cmd.raw_tail_arg.is_none());

        let cmd_no_c = format_cmd_invocation_for_platform(
            Path::new("cmd.exe"),
            &["/d".to_string()],
            true,
        );
        assert_eq!(cmd_no_c.args, vec!["/d"]);
        assert!(cmd_no_c.raw_tail_arg.is_none());

        let single_shell_cmd = format_cmd_invocation_for_platform(
            Path::new("cmd.exe"),
            &[
                "/d".to_string(),
                "/c".to_string(),
                "echo READY & ping -n 60 127.0.0.1".to_string(),
            ],
            true,
        );
        assert_eq!(
            single_shell_cmd.args,
            vec!["/d", "/c", "echo READY & ping -n 60 127.0.0.1"]
        );
        assert!(single_shell_cmd.raw_tail_arg.is_none());

        let wrapped = format_cmd_invocation_for_platform(
            Path::new(r"C:\Windows\system32\cmd.exe"),
            &[
                "/d".to_string(),
                "/s".to_string(),
                "/c".to_string(),
                r"C:\Users\First Last\npm\codex.CMD".to_string(),
                "exec".to_string(),
                "-c".to_string(),
                r#"mcp_servers.warmstart.env.WARMSTART_DATA_DIR="C:\\Users\\First Last\\warmstart""#.to_string(),
            ],
            true,
        );
        assert_eq!(wrapped.args, vec!["/d", "/s", "/c"]);
        let expected_raw = format!(
            "\"{}\"",
            [
                quote_cmd_arg(r"C:\Users\First Last\npm\codex.CMD"),
                quote_cmd_arg("exec"),
                quote_cmd_arg("-c"),
                quote_cmd_arg(
                    r#"mcp_servers.warmstart.env.WARMSTART_DATA_DIR="C:\\Users\\First Last\\warmstart""#
                ),
            ]
            .join(" ")
        );
        assert_eq!(wrapped.raw_tail_arg.as_deref(), Some(expected_raw.as_str()));

        let unix = format_cmd_invocation_for_platform(
            Path::new("cmd.exe"),
            &["/d".to_string(), "/c".to_string(), "echo".to_string()],
            false,
        );
        assert!(unix.raw_tail_arg.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn std_command_for_round_trips_codex_args_through_spaced_cmd_shim() {
        let Some(node_bin) = which("node") else {
            return;
        };
        let tmp = TempDir::new("ws space dir");
        let js_file = tmp.0.join("echo-argv.js");
        let cmd_file = tmp.0.join("fake-codex.CMD");
        std::fs::write(
            &js_file,
            "process.stdout.write(process.argv.slice(2).join('\\0'));\n",
        )
        .expect("write echo-argv.js");
        std::fs::write(
            &cmd_file,
            format!(
                "@ECHO off\r\n\"{}\" \"{}\" %*\r\n",
                node_bin.display(),
                js_file.display()
            ),
        )
        .expect("write fake-codex.CMD");

        let expected_args = vec![
            "exec".to_string(),
            "--json".to_string(),
            "--dangerously-bypass-approvals-and-sandbox".to_string(),
            "--cd".to_string(),
            r"C:\Dev\warmstart_workspaces\ws1".to_string(),
            "--add-dir".to_string(),
            r"C:\Users\First Last\My Folder".to_string(),
            "--skip-git-repo-check".to_string(),
            "--model".to_string(),
            "gpt-6.2-sol".to_string(),
            "-c".to_string(),
            "model_reasoning_effort=medium".to_string(),
            "-c".to_string(),
            r#"mcp_servers.warmstart.command="C:\\Users\\First Last\\bin\\warmstart-mcp.exe""#
                .to_string(),
            "-c".to_string(),
            "mcp_servers.warmstart.args=[]".to_string(),
            "-c".to_string(),
            r#"mcp_servers.warmstart.env.WARMSTART_DATA_DIR="C:\\Users\\First Last\\AppData\\Roaming\\warmstart""#.to_string(),
            "-c".to_string(),
            r#"mcp_servers.warmstart.default_tools_approval_mode="approve""#.to_string(),
        ];

        let launch = launchable(&cmd_file);
        let mut all_args = launch.prefix_args;
        all_args.extend(expected_args.iter().cloned());

        let output = std_command_for(&launch.command, &all_args)
            .output()
            .expect("spawn fake-codex.CMD");
        assert!(
            output.status.success(),
            "expected exit 0, got {:?}, stderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let got: Vec<&str> = stdout.split('\0').collect();
        let expected_refs: Vec<&str> = expected_args.iter().map(String::as_str).collect();
        assert_eq!(got, expected_refs);
    }
}
