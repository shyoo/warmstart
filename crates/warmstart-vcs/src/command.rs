use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use warmstart_os::{hide_window, spawn_env, which};

use crate::{Result, VcsError};

pub(crate) fn run(
    program: &'static str,
    cwd: &Path,
    args: &[impl AsRef<OsStr>],
    absent_code: Option<i32>,
) -> Result<Option<Vec<u8>>> {
    let output = command(program, cwd)?.args(args).output()?;
    check_output(program, args, output, absent_code)
}

pub(crate) fn checked(
    program: &'static str,
    cwd: &Path,
    args: &[impl AsRef<OsStr>],
) -> Result<Vec<u8>> {
    run(program, cwd, args, None).map(Option::unwrap_or_default)
}

fn resolve_direct_git_binary_inner(resolved: PathBuf, windows: bool) -> PathBuf {
    if !windows {
        return resolved;
    }
    let is_git_exe = resolved
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("git.exe"));
    let Some(cmd_dir) = resolved.parent() else {
        return resolved;
    };
    let is_cmd_dir = cmd_dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("cmd"));
    if !is_git_exe || !is_cmd_dir {
        return resolved;
    }
    let Some(git_root) = cmd_dir.parent() else {
        return resolved;
    };
    for arch in ["mingw64", "clangarm64", "mingw32"] {
        let candidate = git_root.join(arch).join("bin").join("git.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    resolved
}

fn resolve_direct_git_binary(resolved: PathBuf) -> PathBuf {
    resolve_direct_git_binary_inner(resolved, cfg!(windows))
}

pub(crate) fn command(program: &'static str, cwd: &Path) -> Result<Command> {
    // Use native executables on Windows so arguments cannot be reinterpreted by cmd.exe.
    let binary = if cfg!(windows) {
        which(format!("{program}.exe"))
    } else {
        which(program)
    }
    .ok_or(VcsError::MissingBinary(program))?;
    let binary = std::path::absolute(binary)?;
    let binary = if program == "git" {
        resolve_direct_git_binary(binary)
    } else {
        binary
    };
    let mut env = spawn_env();
    env.retain(|key, _| {
        let key = key.to_ascii_uppercase();
        // Git's repository-local overrides can redirect even Git subprocesses launched by jj.
        !key.starts_with("GIT_CONFIG")
            && !matches!(
                key.as_str(),
                "GIT_DIR"
                    | "GIT_WORK_TREE"
                    | "GIT_COMMON_DIR"
                    | "GIT_INDEX_FILE"
                    | "GIT_OBJECT_DIRECTORY"
                    | "GIT_ALTERNATE_OBJECT_DIRECTORIES"
                    | "GIT_NAMESPACE"
                    | "GIT_PREFIX"
                    | "GIT_IMPLICIT_WORK_TREE"
                    | "GIT_GRAFT_FILE"
                    | "GIT_SHALLOW_FILE"
                    | "GIT_REPLACE_REF_BASE"
                    | "GIT_NO_REPLACE_OBJECTS"
                    | "GIT_QUARANTINE_PATH"
                    | "GIT_TERMINAL_PROMPT"
                    | "GIT_NO_LAZY_FETCH"
            )
    });
    let mut cmd = Command::new(binary);
    cmd.current_dir(cwd)
        .env_clear()
        .envs(env)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null());
    hide_window(&mut cmd);
    Ok(cmd)
}

fn extract_operation(args: &[impl AsRef<OsStr>]) -> String {
    let mut skip_next = false;
    let mut parts: Vec<String> = Vec::new();
    for arg in args {
        let s = arg.as_ref().to_string_lossy();
        if skip_next {
            skip_next = false;
            continue;
        }
        if s == "-R" || s == "--repository" {
            skip_next = true;
            continue;
        }
        if s.starts_with('-') {
            continue;
        }
        parts.push(s.into_owned());
        if parts.len() == 2 {
            break;
        }
    }
    if parts.is_empty() {
        args.first()
            .map_or_else(String::new, |arg| arg.as_ref().to_string_lossy().into_owned())
    } else {
        parts.join(" ")
    }
}

fn check_output(
    program: &'static str,
    args: &[impl AsRef<OsStr>],
    output: Output,
    absent_code: Option<i32>,
) -> Result<Option<Vec<u8>>> {
    if output.status.success() {
        return Ok(Some(output.stdout));
    }
    if absent_code.is_some() && output.status.code() == absent_code {
        return Ok(None);
    }
    Err(VcsError::Command {
        program,
        operation: extract_operation(args),
        status: output.status,
        stderr: String::from_utf8_lossy(&output.stderr).trim_end().into(),
    })
}

pub(crate) fn path_from_bytes(bytes: &[u8]) -> Result<PathBuf> {
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(bytes.to_vec())
    };
    #[cfg(not(unix))]
    let path = OsString::from(String::from_utf8(bytes.to_vec())?);
    Ok(path.into())
}

pub(crate) fn text_line(bytes: Vec<u8>) -> Result<String> {
    Ok(String::from_utf8(bytes)?
        .trim_end_matches(['\r', '\n'])
        .into())
}

#[cfg(test)]
mod tests {
    use super::{extract_operation, resolve_direct_git_binary_inner};
    use std::path::PathBuf;

    #[test]
    fn extract_operation_skips_global_flags_and_repo_arg() {
        assert_eq!(
            extract_operation(&["--no-pager", "--color=never", "git", "init", "--colocate", "."]),
            "git init"
        );
        assert_eq!(
            extract_operation(&[
                "--no-pager",
                "--ignore-working-copy",
                "-R",
                "C:\\repo",
                "bookmark",
                "list"
            ]),
            "bookmark list"
        );
        assert_eq!(extract_operation(&["--no-pager", "status"]), "status");
    }

    #[test]
    fn resolve_direct_git_binary_prefers_sibling_mingw_bin() {
        let base = std::env::temp_dir().join(format!(
            "warmstart-vcs-direct-git-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let with_direct = base.join("with-direct");
        let cmd_git = with_direct.join("cmd").join("git.exe");
        let direct_git = with_direct.join("mingw64").join("bin").join("git.exe");
        std::fs::create_dir_all(cmd_git.parent().unwrap()).unwrap();
        std::fs::create_dir_all(direct_git.parent().unwrap()).unwrap();
        std::fs::write(&cmd_git, b"").unwrap();
        std::fs::write(&direct_git, b"").unwrap();

        let no_direct = base.join("no-direct");
        let cmd_only = no_direct.join("cmd").join("git.exe");
        std::fs::create_dir_all(cmd_only.parent().unwrap()).unwrap();
        std::fs::write(&cmd_only, b"").unwrap();

        assert_eq!(
            resolve_direct_git_binary_inner(cmd_git.clone(), true),
            direct_git
        );
        assert_eq!(
            resolve_direct_git_binary_inner(cmd_only.clone(), true),
            cmd_only
        );
        assert_eq!(
            resolve_direct_git_binary_inner(cmd_git.clone(), false),
            cmd_git
        );
        assert_eq!(
            resolve_direct_git_binary_inner(PathBuf::from("/usr/bin/git"), true),
            PathBuf::from("/usr/bin/git")
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
