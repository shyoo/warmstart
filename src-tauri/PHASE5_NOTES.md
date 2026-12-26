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
   - `SecretToken`, `DaemonEndpointRecord`, `RemoteCredential`, and `PairedRemoteCredentials` intentionally omit `Serialize` and redact `fmt::Debug`.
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
7. **OS credential sealing & atomic `remotes.json` (`src-tauri/src/keystore.rs`):**
   - Windows DPAPI (`CryptProtectData` / `CryptUnprotectData` with `CRYPTPROTECT_UI_FORBIDDEN` + `LocalFree`), macOS Keychain (`/usr/bin/security`), and Linux Secret Service (`secret-tool` + `DBUS_SESSION_BUS_ADDRESS`).
   - Fails closed on `basic_text` / plaintext / unavailable backends; never falls back to storing unencrypted tokens.
   - Writes `remotes.json` atomically (`0o600` on Unix, temp file + `sync_all` + `rename`); flips `canStoreCredentials` truthfully based on `sealer.available()`.
8. **Remote target HTTPS/WSS transport (`src-tauri/src/remoteclient.rs`):**
   - Strict `https://` desktop pairing link parser, `/remote/hello` version negotiation (`RPC_VERSION = 1..=1`), `/remote/pair` code exchange (handshake first so incompatible peers never spend a code), `/remote/rpc` keeping `SecretToken` strictly inside Rust, `wss://` `/remote/events` loop with bounded `[2s, 5s, 15s, 30s]` reconnect backoff, and best-effort `remote.revokeDevice` on `forget_remote`.
9. **System tray & OS sleep inhibition (`src-tauri/src/lib.rs`, `src-tauri/src/sleep.rs`):**
   - `TrayIconBuilder` toggled on `ui_settings.tray` with **Open Warmstart** / **Quit and stop the daemon**.
   - Trait-abstracted `SleepInhibitor` driven by `ui_settings.prevent_sleep` (`SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)` on Windows; safe adapters on macOS/Linux) with idempotent acquire/release and automatic pause/resume around `Sleep`/`Hibernate` transitions via `SleepAwarePowerExecutor`.
10. **Release update checker & SHA-256 verified downloader (`src-tauri/src/updates.rs`):**
    - Fetches GitHub Releases `latest` metadata over HTTPS, requires `SHA256SUMS.txt`, streams installer bytes into `<dataDir>/updates/<asset>.part` with incremental FIPS 180-4 SHA-256 verification, deletes `.part` on mismatch, atomically moves verified bytes into place, emits `app:update-push`, and **never auto-installs**.
11. **Bounded local startup retry loop (`src-tauri/src/daemon.rs`):**
    - `StartupRetryController` implements bounded `[2s, 5s, 15s, 30s]` retry backoff with single-timer deduplication, reset on connect, and clean cancel/dispose.
12. **Strict CSP (`src-tauri/tauri.conf.json`):**
    - Configured `"default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self' ipc: http://ipc.localhost"` matching Electron's policy while allowing Tauri's IPC channel.

## Sidecar & Resource Packaging Notes

`bundle.externalBin` (`warmstart-daemon`, `warmstart-agent`) and `bundle.resources` (`../costmodels`, `../benchmarks`) are intentionally deferred from `tauri.conf.json` until release packaging builds the target-triple sidecar binaries, because `tauri::generate_context!()` checks referenced sidecar paths at compile time during `cargo test`.

## Remaining Work Before Replacing Electron

1. **Bundled binary packaging & resources (#3):** Configure Tauri `bundle.externalBin` sidecars for `warmstart-daemon` and `warmstart-agent`, bundle `costmodels/` and `benchmarks/`, and select Windows WebView2 install mode (`embedBootstrapper` vs `offlineInstaller` vs `downloadBootstrapper`).
2. **Code signing & notarization (#4):** Wire Windows Authenticode signing, macOS Developer ID signing + notarization, and Linux package targets (`.deb` / `.AppImage` / `.rpm`) in release CI.
3. **Windows Action Center notification activation (#7):** For clicks after a toast moves into Action Center (see `SPIKE_NOTES.md` §4), add a native WinRT `ToastActivator` COM handler and Start Menu AUMID shortcut registration outside `tauri-plugin-notification`.
4. **Frontend `window.agentyard` Tauri bridge (#8):** Provide the webview shim mapping all 28 methods onto Tauri `invoke` / `listen`, handling the async `getZoomFactor` delta and calling `signal_quit_ready` on `onQuitConfirmation` subscription.
