# Warmstart Tauri 2 Desktop Shell — Phase 5 Notes

Follows Gate 0 Spike B (`SPIKE_NOTES.md`) and replaces the stubbed shell lifecycle pieces inside `src-tauri/**` while preserving all 28 `window.agentyard` (`AgentyardApi`) IPC mappings and the host-only bearer token boundary.

## Implemented in Phase 5

1. **Real daemon lifecycle (`src-tauri/src/daemon.rs`, `src-tauri/src/env.rs`):**
   - Discovers an existing `<dataDir>/orchestratord.json` and verifies `GET http://127.0.0.1:<port>/health` with `Authorization: Bearer <token>` inside Rust.
   - Resolves `warmstart-daemon` via `WARMSTART_DAEMON_BIN` override, sibling/bundled `binaries/` paths, or dev workspace ancestors (no hard-coded machine paths).
   - Spawns detached with `env_clear()` + scrubbed env (prefix-denies `CLAUDE*` and `ANTHROPIC_*` case-insensitively, drops `ELECTRON_RUN_AS_NODE`, preserves Windows `Path`/`PATH` casing, sets `WARMSTART_DATA_DIR`).
   - Polls bounded (20s default) for a newly published healthy endpoint, exits early when the child dies, and parses `<dataDir>/logs/orchestratord-*.log` for `ERROR orchestratord failed to start: <reason>` diagnostics.
2. **Background WebSocket `/events` client (`src-tauri/src/daemon.rs`):**
   - Connects to `ws://127.0.0.1:<port>/events` via `tokio-tungstenite` with `Authorization: Bearer <token>` constructed strictly inside Rust (errors never interpolate the token).
   - Routes events by active target: forwards all events to `daemon:event-push` when viewing `local`, and forwards only local `task.changed` events to `target:background-event` when viewing a remote target.
   - Ignores malformed JSON frames, uses bounded reconnect backoff (`[500, 1000, 2000, 5000] ms`) with endpoint revalidation, and cancels cleanly on shutdown.
3. **Compile-time token security boundary:**
   - `SecretToken`, `DaemonEndpointRecord`, and `RemoteCredential` intentionally omit `Serialize` and redact `fmt::Debug`.
   - `rpc` parses HTTP error bodies (`{ "error": "..." }`) without interpolating bearer tokens.
4. **Atomic `ui-settings.json` persistence (`src-tauri/src/uisettings.rs`):**
   - Validates each field independently with defaults on missing/corrupt files.
   - Writes via same-directory unique temp file + `sync_all` + `rename` with temp-file cleanup on failure.
5. **Power action countdown & work-aware controller (`src-tauri/src/power.rs`):**
   - Ports `hasActiveWork`, explicit no-shell platform commands (`shutdown.exe`, `powrprof.dll` `SetSuspendState`, `pmset`/`osascript`, `systemctl`), Windows error-suffix detection (including exit 0 `(126)` refusals), `parse_power_probe`, `restrict`, real cancellable countdown timers, and work-aware boundary re-checking.
   - Dispatches via `PowerExecutor` so tests never execute real OS shutdown/sleep/hibernate commands.
6. **Close-window quit confirmation handshake (`src-tauri/src/quit.rs`, `src-tauri/src/lib.rs`):**
   - Buffers `app:quit-confirmation` until `signal_quit_ready` fires for the owning window label.
   - Validates owner, request id, and closed-set choice (`0 | 1 | 2`); `WindowEvent::Destroyed` forgets readiness and cancels any pending prompt to `0`.
   - `WindowEvent::CloseRequested` hides to tray when `ui_settings.tray` is enabled; otherwise checks live work sessions, prompts when `working > 0`, and asks the daemon to stop gracefully via `daemon.shutdown` RPC (never kills by PID).

## Remaining Work Before Replacing Electron

1. **OS keychain sealing for remote credentials:** Implement DPAPI (Windows), Keychain (macOS), and Secret Service (Linux, rejecting `basic_text` obfuscation) so `pair_remote` can safely persist sealed tokens in `remotes.json` and flip `canStoreCredentials` to `true`.
2. **Remote target HTTPS/WSS transport:** Port `src/main/remoteclient.ts` (pairing exchange, TLS/WSS events, protocol version negotiation, remote `rpc`, and `remote.revokeDevice` on `forget_remote`).
3. **Bundled binary packaging & resources:** Configure Tauri `bundle.externalBin` sidecars for `warmstart-daemon` and `warmstart-agent`, bundle `costmodels/` and `benchmarks/`, and select Windows WebView2 install mode (`embedBootstrapper` vs `offlineInstaller` vs `downloadBootstrapper`).
4. **Code signing & notarization:** Wire Windows Authenticode signing, macOS Developer ID signing + notarization, and Linux package targets (`.deb` / `.AppImage` / `.rpm`) in release CI.
5. **System tray & OS sleep blocker side effects:** Wire `tauri::tray::TrayIconBuilder` to `ui_settings.tray` (Open Warmstart / Quit and stop the daemon) and wire OS sleep assertion (`SetThreadExecutionState`, `IOPMAssertionCreateWithName`, `systemd-inhibit`) to `ui_settings.prevent_sleep` with pause/resume around sleep/hibernate transitions.
6. **Auto-updater downloader:** Port checksum-verified release download and phase reporting from `src/main/updates.ts` (never auto-installs).
7. **Windows Action Center notification activation:** For clicks after a toast moves into Action Center (see `SPIKE_NOTES.md` §4), add a native WinRT `ToastActivator` COM handler and Start Menu AUMID shortcut registration outside `tauri-plugin-notification`.
8. **Frontend `window.agentyard` Tauri bridge:** Provide the webview shim mapping all 28 methods onto Tauri `invoke` / `listen`, handling the async `getZoomFactor` delta and calling `signal_quit_ready` on `onQuitConfirmation` subscription.
9. **Local startup retry loop:** Port `DaemonClient.scheduleEnsureRetry` (bounded `[2s, 5s, 15s, 30s]` retry backoff) for transient startup failures when the desktop launches before the daemon finishes initializing.
