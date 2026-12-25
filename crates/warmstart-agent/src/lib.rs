//! Native Rust `warmstart-agent` CLI replacing `src/agentcli/` and mirroring `src/mcp/workertools.ts`.
//!
//! Exit codes:
//! - `0`: tool answered
//! - `1`: tool answered with a refusal or failure
//! - `2`: invalid CLI args, unreadable `--args-file`, missing env, or unreachable/invalid daemon

pub mod args;
pub mod ask;
pub mod env;
pub mod http;
pub mod schedule;
pub mod tools;

use std::io::{Read, Write};

use serde_json::{Map, Value};

use crate::args::{parse_args, tool_help, tool_named, usage, validate_args, ParseResult};
use crate::http::{HttpRpcClient, RpcClient, RpcTransportError};
use crate::tools::{execute_tool, WORKER_TOOLS};

/// Read and parse a JSON object from `--args-file` (or stdin when `path == "-"`), stripping a
/// leading UTF-8 BOM (`\u{feff}`) saved by PowerShell 5.
pub fn read_args_file(path: &str, stdin: &mut dyn Read) -> Result<Map<String, Value>, String> {
    let raw = if path == "-" {
        let mut buf = String::new();
        stdin.read_to_string(&mut buf).map_err(|e| e.to_string())?;
        buf
    } else {
        std::fs::read_to_string(path).map_err(|e| e.to_string())?
    };
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let parsed: Value = serde_json::from_str(trimmed).map_err(|e| e.to_string())?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err("--args-file must hold one JSON object of arguments".to_string()),
    }
}

/// Core CLI runner parameterized over I/O and client creation for clean unit and loopback tests.
pub fn run_cli<F>(
    argv: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    client_factory: F,
) -> i32
where
    F: FnOnce() -> Result<Box<dyn RpcClient>, RpcTransportError>,
{
    let first = argv.first().map(String::as_str);
    let rest = if argv.len() > 1 { &argv[1..] } else { &[] };

    if first.is_none() || matches!(first, Some("help" | "--help" | "-h")) {
        let named = if first == Some("help") {
            rest.first().and_then(|n| tool_named(WORKER_TOOLS, n))
        } else {
            None
        };
        if first == Some("help") {
            if let Some(bad_name) = rest.first() {
                if named.is_none() {
                    let _ = writeln!(stdout, "No tool called '{bad_name}'.\n\n{}", usage(WORKER_TOOLS));
                    return 2;
                }
            }
        }
        let body = match named {
            Some(tool) => tool_help(tool),
            None => usage(WORKER_TOOLS),
        };
        let _ = writeln!(stdout, "{body}");
        return 0;
    }

    let first_name = first.unwrap();
    let Some(tool) = tool_named(WORKER_TOOLS, first_name) else {
        let _ = writeln!(
            stdout,
            "No tool called '{first_name}'.\n\n{}",
            usage(WORKER_TOOLS)
        );
        return 2;
    };

    if rest.iter().any(|a| a == "--help" || a == "-h") {
        let _ = writeln!(stdout, "{}", tool_help(tool));
        return 0;
    }

    let (mut args, args_file) = match parse_args(tool, rest) {
        ParseResult::Ok { args, args_file } => (args, args_file),
        ParseResult::Err(err) => {
            let _ = writeln!(stdout, "{err}");
            return 2;
        }
    };

    if let Some(path) = args_file {
        match read_args_file(&path, stdin) {
            Ok(mut from_file) => {
                // CLI flags win over `--args-file` entries.
                for (k, v) in args {
                    from_file.insert(k, v);
                }
                args = from_file;
            }
            Err(err) => {
                let _ = writeln!(stdout, "Could not read --args-file: {err}");
                return 2;
            }
        }
    }

    if let Some(invalid) = validate_args(tool, &args) {
        let _ = writeln!(
            stdout,
            "{invalid}\n\nRun `warmstart-agent help {}` for its flags.",
            tool.name
        );
        return 2;
    }

    if tool.name == "task_complete" || tool.name == "land_work" {
        let _ = writeln!(
            stderr,
            "Waiting for Warmstart: this can take minutes while the project checks run…"
        );
    }

    let client = match client_factory() {
        Ok(c) => c,
        Err(err) => {
            let _ = writeln!(stdout, "warmstart-agent failed: {err}");
            return 2;
        }
    };

    match execute_tool(tool.name, &args, client.as_ref()) {
        Ok(result) => {
            let _ = writeln!(stdout, "{}", result.text);
            if result.is_error {
                1
            } else {
                0
            }
        }
        Err(err) => {
            let _ = writeln!(stdout, "warmstart-agent failed: {err}");
            2
        }
    }
}

pub fn main_entry() -> i32 {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let stdin = std::io::stdin();
    let mut stdin_lock = stdin.lock();
    let stdout = std::io::stdout();
    let mut stdout_lock = stdout.lock();
    let stderr = std::io::stderr();
    let mut stderr_lock = stderr.lock();
    run_cli(&argv, &mut stdin_lock, &mut stdout_lock, &mut stderr_lock, || {
        Ok(Box::new(HttpRpcClient::from_env()?))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn read_args_file_strips_utf8_bom_from_stdin() {
        let mut input = Cursor::new("\u{feff}{\"summary\":\"BOM handled\",\"extra\":123}");
        let parsed = read_args_file("-", &mut input).unwrap();
        assert_eq!(parsed.get("summary").and_then(Value::as_str), Some("BOM handled"));
        assert_eq!(parsed.get("extra").and_then(Value::as_i64), Some(123));
    }

    #[test]
    fn read_args_file_rejects_non_object_json() {
        let mut input = Cursor::new("[\"not\", \"an\", \"object\"]");
        let err = read_args_file("-", &mut input).unwrap_err();
        assert_eq!(err, "--args-file must hold one JSON object of arguments");
    }

    #[test]
    fn read_args_file_reads_utf8_bom_from_disk() {
        let path = std::env::temp_dir().join(format!(
            "warmstart-agent-bom-test-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, "\u{feff}{\"note\":\"from disk\"}").unwrap();
        let mut empty = Cursor::new(b"");
        let parsed = read_args_file(path.to_str().unwrap(), &mut empty).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(parsed.get("note").and_then(Value::as_str), Some("from disk"));
    }

    #[test]
    fn cli_help_unknown_tool_and_validation_exit_codes() {
        let mut stdin = Cursor::new(b"");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_cli(&[], &mut stdin, &mut out, &mut err, || {
            panic!("client must not be constructed for help")
        });
        assert_eq!(code, 0);
        assert!(String::from_utf8(out).unwrap().contains("Usage: warmstart-agent"));

        let mut out2 = Vec::new();
        let code2 = run_cli(
            &["help".into(), "no_such_tool".into()],
            &mut stdin,
            &mut out2,
            &mut err,
            || panic!("client must not be constructed"),
        );
        assert_eq!(code2, 2);
        assert!(String::from_utf8(out2).unwrap().contains("No tool called 'no_such_tool'."));

        let mut out3 = Vec::new();
        let code3 = run_cli(
            &["task_depend".into(), "--task".into(), "12".into()],
            &mut stdin,
            &mut out3,
            &mut err,
            || panic!("client must not be constructed on invalid args"),
        );
        assert_eq!(code3, 2);
        assert!(String::from_utf8(out3).unwrap().contains("--depends-on: Required"));
    }
}
