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
}
