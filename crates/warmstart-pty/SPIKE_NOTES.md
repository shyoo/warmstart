# Gate 0 Spike A — Windows ConPTY Notes (`portable-pty 0.8.1`)

- **Date:** 2026-12-25
- **Host:** Windows 11, Rust (`portable-pty 0.8.1`, `strip-ansi-escapes 0.2.1`)
- **Command:** `cargo test -p warmstart-pty -- --nocapture`

## Measured Results

All 12 unit tests and 6 live ConPTY integration tests pass (`0.56s` total for live ConPTY suite).

| Test | Shell | Measured outcome |
|---|---|---|
| Echo + `exit 0` | `cmd.exe /Q` | `raw_bytes=304`, `eof=true`, `exit_code=0`, `success=true`, `elapsed_ms=103` |
| Non-zero exit (`exit 42`) | `cmd.exe /Q` | `exit_code=42`, `success=false`, `signal=None` |
| Resize `80x24 -> 132x40 -> 100x30` | `pwsh.exe -NoLogo -NoProfile` | `SZ1=80x24`, `SZ2=132x40`, `eof=true`, `exit_code=0` |
| UTF-8 & wide chars (`한국어`, `🦀`, `─│┌┐`) | `pwsh.exe -NoLogo -NoProfile` | `has_hangul=true`, `has_emoji=true`, `has_box=true`, `eof=true`, `exit_code=0` |
| Scrubbed env (`CLAUDE_*`, `ANTHROPIC_*`) | `cmd.exe /Q` | `SENTINEL=kept_value_1626`, secrets absent, `eof=true` |
| Teardown via `kill()` | `cmd.exe /Q` | `kill_ms=0`, `eof=true`, `exit_code=1`, `success=false` |

## Upstream `portable-pty 0.8.1` Quirks & Bugs Found

### 1. `WinChildKiller::kill()` has an inverted `TerminateProcess` check
In `portable-pty-0.8.1/src/win/mod.rs:70-79`, `WinChildKiller::kill()` writes:
```rust
let res = unsafe { TerminateProcess(self.proc.as_raw_handle() as _, 1) };
let err = IoError::last_os_error();
if res != 0 {
    Err(err)
} else {
    Ok(())
}
```
Win32 `TerminateProcess` returns **non-zero on success** and `0` on failure. Calling `child.clone_killer().kill()` therefore failed our initial test run with a stale `ERROR_INVALID_HANDLE` (`Os { code: 6, message: "The handle is invalid." }`) even though the child process had been terminated.

**Mitigation in `session.rs`:** Call `child.kill()` (`WinChild::kill()` masks the inverted error with `.ok(); Ok(())`) and confirm termination with `child.wait()`. Do not use `clone_killer().kill()` on Windows with `portable-pty 0.8.1`.

### 2. ConPTY output pipe does not EOF on child exit alone
On the initial spike run, every shell test exited cleanly (`exit_code=0` / `42`) with all expected output received, yet `reader.read()` never returned `Ok(0)` while `MasterPty` remained alive. `PsuedoCon` (`portable-pty-0.8.1/src/win/conpty.rs`) only calls `ClosePseudoConsole` inside `Drop for PsuedoCon`.

**Mitigation in `session.rs`:** A lightweight exit-watcher thread polls `child.try_wait()` every `20ms`. Once the child exits, it caches `PtyExitStatus`, notifies `wait()` waiters, waits `60ms` (`CONPTY_DRAIN_AFTER_EXIT`) so trailing ConPTY bytes finish draining, and drops `writer` and `master` to invoke `ClosePseudoConsole` and unblock the reader thread cleanly so `PtyEvent::Eof` fires on both normal exit and `kill()`.

### 3. `ExitStatus::signal()` is not exposed on `portable-pty 0.8.1`
The `signal` field is private with no getter on `ExitStatus`. `PtyExitStatus::from` parses `"Terminated by <sig>"` from `Display` output when present (on Windows ConPTY, `signal` is always `None`).

### 4. Windows ConPTY startup & input quirks vs `@lydell/node-pty`
- **Line endings:** Interactive `cmd.exe` and `pwsh.exe` expect `\r\n` (not bare `\n`).
- **Input echo & repaint:** ConPTY echoes typed commands and emits VT repaint/cursor-move sequences during resize (our initial resize probe matched `SZ1=` in PowerShell's echoed command line before evaluation, so splitting `'S' + 'Z1='` avoids premature resize assertions).
- **UTF-8:** PowerShell requires `[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)` to emit raw UTF-8 consistently for Hangul/emoji/box-drawing characters; once set, ConPTY + `strip-ansi-escapes` + `BackscrollBuffer` preserve 2/3/4-byte UTF-8 without corruption.
- **Process tree teardown:** Unlike `node-pty`'s `killProcessTree` (`taskkill /PID <pid> /T /F`), `Child::kill()` terminates only the direct spawned process handle. Phase 3 daemon integration should still pair PTY teardown with OS-level process-tree handling (in `warmstart-os`) when killing wrapped CLI subprocesses.
- **Environment scrubbing:** `CommandBuilder::new` in `portable-pty` populates a Windows base environment from `HKLM`/`HKCU` registry keys unless `env_clear()` is called before inserting `scrubbed_host_env()`. `PtyConfig` defaults `clear_env: true` so `CLAUDE*` and `ANTHROPIC_*` never leak from host or registry.
