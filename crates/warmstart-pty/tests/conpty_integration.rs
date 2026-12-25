//! Live host PTY / ConPTY integration tests (Gate 0 Spike A).

use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use warmstart_pty::{
    scrub_env_iter, scrubbed_host_env, strip_ansi, PtyConfig, PtyEvent, PtySession, QueryConfig,
};

fn default_shell() -> (&'static str, Vec<&'static str>, &'static str) {
    if cfg!(windows) {
        ("cmd.exe", vec!["/Q"], "\r\n")
    } else {
        ("sh", vec![], "\n")
    }
}

fn collect_until_eof(rx: &Receiver<PtyEvent>, timeout: Duration) -> (Vec<u8>, bool) {
    let deadline = Instant::now() + timeout;
    let mut all = Vec::new();
    let mut saw_eof = false;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining.min(Duration::from_millis(200))) {
            Ok(PtyEvent::Output(chunk)) => all.extend_from_slice(&chunk),
            Ok(PtyEvent::Eof) => {
                saw_eof = true;
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    (all, saw_eof)
}

fn wait_for_marker(rx: &Receiver<PtyEvent>, marker: &str, buf: &mut Vec<u8>, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if strip_ansi(buf).contains(marker) {
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
            Ok(PtyEvent::Output(chunk)) => buf.extend_from_slice(&chunk),
            Ok(PtyEvent::Eof) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
        }
    }
    strip_ansi(buf).contains(marker)
}

#[test]
fn spawns_real_shell_echoes_strips_ansi_and_exits_zero() {
    let (shell, args, eol) = default_shell();
    let t0 = Instant::now();
    let cfg = PtyConfig::new(shell)
        .with_args(args)
        .with_size(100, 30)
        .with_query_responder(QueryConfig::all());
    let (session, rx) = PtySession::spawn(cfg).expect("spawn shell");
    assert!(session.pid().is_some());

    let cmd = format!("echo WARMSTART_PTY_OK_1626{eol}exit 0{eol}");
    session.write(cmd.as_bytes()).expect("write command");

    let (raw, saw_eof) = collect_until_eof(&rx, Duration::from_secs(10));
    let status = session.wait().expect("wait child");
    let stripped = strip_ansi(&raw);
    let backscroll = strip_ansi(&session.backscroll_bytes());

    eprintln!(
        "[SPIKE] echo+exit0: pid={:?} raw_bytes={} eof={} exit_code={} success={} elapsed_ms={}",
        session.pid(),
        raw.len(),
        saw_eof,
        status.exit_code,
        status.success,
        t0.elapsed().as_millis()
    );

    assert!(saw_eof, "expected EOF after child exit");
    assert!(
        stripped.contains("WARMSTART_PTY_OK_1626"),
        "missing marker in stripped output: {stripped:?}"
    );
    assert!(
        backscroll.contains("WARMSTART_PTY_OK_1626"),
        "missing marker in backscroll: {backscroll:?}"
    );
    assert_eq!(status.exit_code, 0);
    assert!(status.success);
}

#[test]
fn reports_nonzero_exit_code() {
    let (shell, args, eol) = default_shell();
    let cfg = PtyConfig::new(shell).with_args(args).with_size(80, 24);
    let (session, rx) = PtySession::spawn(cfg).expect("spawn shell");

    let cmd = format!("exit 42{eol}");
    session.write(cmd.as_bytes()).expect("write exit 42");
    let (_raw, _saw_eof) = collect_until_eof(&rx, Duration::from_secs(10));
    let status = session.wait().expect("wait exit 42");

    eprintln!(
        "[SPIKE] exit42: exit_code={} success={} signal={:?}",
        status.exit_code, status.success, status.signal
    );

    assert_eq!(status.exit_code, 42);
    assert!(!status.success);
}

#[test]
fn resizes_live_shell_and_measures_window_size() {
    let cfg = if cfg!(windows) {
        PtyConfig::new("pwsh.exe")
            .with_args(["-NoLogo", "-NoProfile"])
            .with_size(80, 24)
    } else {
        PtyConfig::new("sh").with_size(80, 24)
    };
    let (mut session, rx) = PtySession::spawn(cfg).expect("spawn shell for resize");
    let eol = if cfg!(windows) { "\r\n" } else { "\n" };

    let mut collected = Vec::new();
    if cfg!(windows) {
        // Split the marker literal so ConPTY's input echo never matches before evaluation.
        let probe = format!("Write-Output ('S' + 'Z1=' + $Host.UI.RawUI.WindowSize.Width + 'x' + $Host.UI.RawUI.WindowSize.Height){eol}");
        session.write(probe.as_bytes()).unwrap();
        assert!(
            wait_for_marker(&rx, "SZ1=", &mut collected, Duration::from_secs(15)),
            "timed out waiting for SZ1 in {:?}",
            strip_ansi(&collected)
        );
    }

    session.resize(132, 40).expect("resize 132x40");
    assert_eq!(session.size(), (132, 40));

    if cfg!(windows) {
        let probe2 = format!("Write-Output ('S' + 'Z2=' + $Host.UI.RawUI.WindowSize.Width + 'x' + $Host.UI.RawUI.WindowSize.Height){eol}");
        session.write(probe2.as_bytes()).unwrap();
        assert!(
            wait_for_marker(&rx, "SZ2=", &mut collected, Duration::from_secs(10)),
            "timed out waiting for SZ2 in {:?}",
            strip_ansi(&collected)
        );
    } else {
        let probe2 = format!("echo SZ'2='$(stty size){eol}");
        session.write(probe2.as_bytes()).unwrap();
        assert!(wait_for_marker(&rx, "SZ2=", &mut collected, Duration::from_secs(10)));
    }

    session.resize(100, 30).expect("resize 100x30");
    assert_eq!(session.size(), (100, 30));

    let exit_cmd = format!("exit 0{eol}");
    session.write(exit_cmd.as_bytes()).unwrap();
    let (tail, saw_eof) = collect_until_eof(&rx, Duration::from_secs(10));
    collected.extend_from_slice(&tail);
    let status = session.wait().expect("wait resized shell");
    let stripped = strip_ansi(&collected);

    eprintln!(
        "[SPIKE] resize: eof={} exit={} sz1_has_80x24={} sz2_has_132x40={}",
        saw_eof,
        status.exit_code,
        stripped.contains("SZ1=80x24"),
        stripped.contains("SZ2=132x40")
    );
    if cfg!(windows) {
        // Record exact observed WindowSize lines for SPIKE_NOTES.md.
        for line in stripped.lines() {
            if line.contains("SZ1=") || line.contains("SZ2=") {
                eprintln!("[SPIKE] resize line: {}", line.trim());
            }
        }
        assert!(
            stripped.contains("SZ2=132x40"),
            "expected ConPTY resize to propagate 132x40, got: {stripped:?}"
        );
    }
    assert_eq!(status.exit_code, 0);
}

#[test]
fn preserves_utf8_and_wide_characters() {
    let cfg = if cfg!(windows) {
        PtyConfig::new("pwsh.exe")
            .with_args(["-NoLogo", "-NoProfile"])
            .with_size(100, 30)
    } else {
        PtyConfig::new("sh").with_size(100, 30)
    };
    let (session, rx) = PtySession::spawn(cfg).expect("spawn shell for utf8");
    let eol = if cfg!(windows) { "\r\n" } else { "\n" };

    let cmd = if cfg!(windows) {
        format!(
            "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); Write-Output 'UTF8_CHECK: 한국어 🦀 ─│┌┐'{eol}exit 0{eol}"
        )
    } else {
        format!("printf 'UTF8_CHECK: 한국어 🦀 ─│┌┐\\n'{eol}exit 0{eol}")
    };
    session.write(cmd.as_bytes()).unwrap();

    let (raw, saw_eof) = collect_until_eof(&rx, Duration::from_secs(15));
    let status = session.wait().expect("wait utf8 shell");
    let stripped = strip_ansi(&raw);

    eprintln!(
        "[SPIKE] utf8: eof={} exit={} has_hangul={} has_emoji={} has_box={}",
        saw_eof,
        status.exit_code,
        stripped.contains("한국어"),
        stripped.contains('🦀'),
        stripped.contains("─│┌┐")
    );

    assert!(saw_eof);
    assert_eq!(status.exit_code, 0);
    assert!(
        stripped.contains("한국어"),
        "missing Hangul in output: {stripped:?}"
    );
    assert!(
        stripped.contains('🦀'),
        "missing emoji in output: {stripped:?}"
    );
    assert!(
        stripped.contains("─│┌┐"),
        "missing box-drawing chars in output: {stripped:?}"
    );
}

#[test]
fn scrubs_claude_and_anthropic_env_vars_in_child_process() {
    let mut base: Vec<(String, String)> = std::env::vars().collect();
    base.push(("CLAUDE_TEST_SECRET".into(), "must_not_leak".into()));
    base.push(("ANTHROPIC_API_KEY".into(), "must_not_leak".into()));
    base.push(("WARMSTART_PTY_SENTINEL".into(), "kept_value_1626".into()));
    let env = scrub_env_iter(base);

    // Also verify scrubbed_host_env() itself contains no CLAUDE* or ANTHROPIC_* keys.
    let host_scrubbed = scrubbed_host_env();
    assert!(!host_scrubbed.keys().any(|k| {
        let u = k.to_ascii_uppercase();
        u.starts_with("CLAUDE") || u.starts_with("ANTHROPIC_")
    }));

    let (shell, args, eol) = default_shell();
    let cfg = PtyConfig::new(shell)
        .with_args(args)
        .with_env(env)
        .with_size(100, 30);
    let (session, rx) = PtySession::spawn(cfg).expect("spawn shell for env check");

    let cmd = if cfg!(windows) {
        format!(
            "echo SENTINEL=%WARMSTART_PTY_SENTINEL%{eol}echo CLAUDE=[%CLAUDE_TEST_SECRET%]{eol}echo ANTHROPIC=[%ANTHROPIC_API_KEY%]{eol}exit 0{eol}"
        )
    } else {
        format!(
            "echo SENTINEL=$WARMSTART_PTY_SENTINEL{eol}echo CLAUDE=[$CLAUDE_TEST_SECRET]{eol}echo ANTHROPIC=[$ANTHROPIC_API_KEY]{eol}exit 0{eol}"
        )
    };
    session.write(cmd.as_bytes()).unwrap();
    let (raw, saw_eof) = collect_until_eof(&rx, Duration::from_secs(10));
    let _ = session.wait();
    let stripped = strip_ansi(&raw);

    assert!(saw_eof);
    assert!(stripped.contains("SENTINEL=kept_value_1626"), "output: {stripped:?}");
    if cfg!(windows) {
        // In cmd.exe an unset %VAR% stays literally "%VAR%".
        assert!(!stripped.contains("must_not_leak"), "leaked secret: {stripped:?}");
    } else {
        assert!(stripped.contains("CLAUDE=[]"), "output: {stripped:?}");
        assert!(stripped.contains("ANTHROPIC=[]"), "output: {stripped:?}");
    }
}

#[test]
fn kills_running_shell_cleanly_and_emits_eof() {
    let (shell, args, _eol) = default_shell();
    let cfg = PtyConfig::new(shell).with_args(args).with_size(80, 24);
    let (mut session, rx) = PtySession::spawn(cfg).expect("spawn shell for kill");

    // Confirm shell is still running.
    assert!(session.try_wait().expect("try_wait").is_none());

    let t0 = Instant::now();
    session.kill().expect("kill shell");
    let kill_ms = t0.elapsed().as_millis();

    let (_tail, saw_eof) = collect_until_eof(&rx, Duration::from_secs(5));
    let status = session.try_wait().expect("try_wait after kill");
    eprintln!(
        "[SPIKE] kill: kill_ms={kill_ms} eof={saw_eof} status_after={status:?}"
    );
    assert!(saw_eof, "expected EOF after kill()");
    assert!(status.is_some(), "child should have exited after kill()");
    assert!(kill_ms < 5_000, "kill() took too long: {kill_ms}ms");
}
