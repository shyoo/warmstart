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

fn command(program: &'static str, cwd: &Path) -> Result<Command> {
    // Use native executables on Windows so arguments cannot be reinterpreted by cmd.exe.
    let binary = if cfg!(windows) {
        which(format!("{program}.exe"))
    } else {
        which(program)
    }
    .ok_or(VcsError::MissingBinary(program))?;
    let binary = std::path::absolute(binary)?;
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
        operation: args.first().map_or_else(String::new, |arg| {
            arg.as_ref().to_string_lossy().into_owned()
        }),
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
