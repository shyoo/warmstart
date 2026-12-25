# Warmstart Tauri 2 Shell Spike (Gate 0 Spike B)

- **Branch:** `warmstart/t1628-scaffold-the-isolated-tauri-2-desktop-sh`
- **Toolchain observed:** `rustc 1.99.1 (58cf8f9c3 2026-10-13)`, `cargo 1.99.1 (5f94df478 2026-08-27)`
- **Tauri crates resolved:** `tauri 2.13.1`, `tauri-build 2.8.1`, `tauri-utils 2.11.1`, `tauri-runtime-wry 2.14.0`, `webview2-com 0.39.1`, `tauri-plugin-dialog 2.9.0`, `tauri-plugin-opener 2.7.3`, `tauri-plugin-notification 2.8.1`, `tauri-plugin-single-instance 2.5.5`
- **Frontend target:** `../out/renderer` (existing renderer build untouched)

---

## 1. Daemon Lifecycle & Token Security Boundary

Preserves Warmstart's host-only credential rule (matching `src/main/daemon.ts` and `src/shared/ipc.ts`):

1. `SecretToken(String)` in `src-tauri/src/lib.rs` intentionally **does not derive `Serialize`** and overrides `fmt::Debug` to print `SecretToken([REDACTED])`.
2. `DaemonEndpointRecord` (deserialized from `<dataDir>/orchestratord.json`) likewise **omits `Serialize`**, giving a compile-time guarantee that no `#[tauri::command]` return value or `app.emit(...)` payload can serialize the bearer token to the webview.
3. `daemonStatus` / `startDaemon` return sanitized `DaemonUiStatus` (`stopped` | `starting` | `connected { pid, port, version, connectedAt }` | `error { message }`).
4. `rpc` validates `targetId` against `ShellState.active_target` before reading the bearer token inside Rust and sending `POST http://127.0.0.1:<port>/rpc` via `reqwest` (`no_proxy()`). Transport/HTTP errors never interpolate bearer tokens.
5. `pairRemote` refuses pairing (`canStoreCredentials: false`) while OS keychain sealing is unimplemented in this Gate 0 spike, matching Electron's refusal to persist plaintext remote tokens.

---

## 2. Complete 28-Method `window.agentyard` (`AgentyardApi`) Mapping

All 28 methods declared in `src/shared/ipc.ts` (`AgentyardApi`) and exposed in `src/preload/index.ts` map to the Tauri 2 surface below:

| # | `window.agentyard.<method>` | Electron IPC / Mechanism | Tauri 2 Command / Plugin / Event | Notes & Parity Delta |
|---:|---|---|---|---|
| 1 | `onQuitConfirmation(handler)` | `app:quit-confirmation` (`ipcRenderer.on`) + sends `app:quit-ready` | Event `app:quit-confirmation` (`listen`) + command `signal_quit_ready` | Frontend shim calls `invoke('signal_quit_ready')` on subscription. |
| 2 | `answerQuitConfirmation(id, choice)` | `app:quit-answer` (`ipcRenderer.send`) | Command `answer_quit_confirmation` | Validates `id` and `choice in 0..=2`. |
| 3 | `getAppInfo()` | `app:info` (`ipcRenderer.invoke`) | Command `get_app_info` | Maps `std::env::consts::OS` to Node platform names (`win32`, `darwin`, `linux`). |
| 4 | `getPowerAction()` | `power:get` | Command `get_power_action` | Returns `PowerActionState` (`shutdown`, `sleep`, `hibernate` by OS). |
| 5 | `armPowerAction(action)` | `power:arm` | Command `arm_power_action` | Updates `dueAt` (+60s grace) and emits `power:push`; OS timer execution deferred past spike. |
| 6 | `cancelPowerAction()` | `power:cancel` | Command `cancel_power_action` | Clears armed action/dueAt and emits `power:push`. |
| 7 | `onPowerAction(handler)` | `power:push` | Event `power:push` (`listen`) | Emitted by `arm_power_action` / `cancel_power_action`. |
| 8 | `getUpdateStatus()` | `app:update-status` | Command `get_update_status` | Returns `AppUpdateState` (`idle` stub in spike). |
| 9 | `showDownloadedUpdate()` | `app:update-show-downloaded` (`shell.showItemInFolder`) | Command `show_downloaded_update` + `tauri-plugin-opener` | Uses `app.opener().reveal_item_in_dir(...)` when `downloaded_update_path` is set; otherwise `false`. |
| 10 | `onUpdateStatus(handler)` | `app:update-push` | Event `app:update-push` (`listen`) | Emitted when update phase changes. |
| 11 | `daemonStatus()` | `daemon:status` | Command `daemon_status` | Sanitized `DaemonUiStatus`; never includes token. |
| 12 | `startDaemon()` | `daemon:start` | Command `start_daemon` | Re-reads `<dataDir>/orchestratord.json`, probes `/health` with bearer auth inside Rust, emits `daemon:status-push`. |
| 13 | `rpc(method, params, targetId)` | `daemon:rpc` | Command `rpc` | Enforces `targetId` mismatch guard; injects `Bearer` header in Rust only. |
| 14 | `onDaemonStatus(handler)` | `daemon:status-push` | Event `daemon:status-push` (`listen`) | Emitted on daemon/target status transitions. |
| 15 | `onDaemonEvent(handler)` | `daemon:event-push` | Event `daemon:event-push` (`listen`) | WebSocket `/events` forwarder (`tokio-tungstenite`) deferred past spike. |
| 16 | `getUiSettings()` | `ui:settings-get` | Command `get_ui_settings` | Returns `UiSettings` (`DEFAULT_UI_SETTINGS` defaults: `tray: false`, `enterBehavior: 'send'`, `theme: 'system'`, `notifications: true`, `preventSleep: true`). |
| 17 | `setUiSettings(patch)` | `ui:settings-set` | Command `set_ui_settings` | Merges partial `UiSettingsPatch`; disk persistence & OS tray/sleep-blocker side effects deferred past spike. |
| 18 | `setZoomFactor(factor)` | `webFrame.setZoomFactor(factor)` (sync) | Command `set_zoom_factor` -> `Webview::set_zoom` | Clamps `[0.25, 5.0]` and applies native `webview.set_zoom(clamped)` (async IPC vs sync `webFrame`). |
| 19 | `getZoomFactor()` | `webFrame.getZoomFactor()` (sync) | Command `get_zoom_factor` | **API delta:** Tauri `invoke` is async (`Promise<number>`), whereas `webFrame.getZoomFactor()` is sync; frontend shim must initialize/cache synchronously or make callers await. |
| 20 | `pickFolders()` | `attachment:pick-folders` (`dialog.showOpenDialog`) | Command `pick_folders` + `tauri-plugin-dialog` | Non-blocking `app.dialog().file().pick_folders(...)` over `tokio::sync::oneshot`. |
| 21 | `notify(request)` | `ui:notify` (`new Notification`) | Command `notify` + `tauri-plugin-notification` | Text-only title/body (`ui_settings.notifications` checked) + `.extra("taskId", ...).extra("targetId", ...)`. |
| 22 | `onNotificationActivate(handler)` | `ui:notification-activate` (`note.on('click')`) | Event `ui:notification-activate` + `app.notification().on_action(...)` | Triggered on `action_id == "tap"` while toast is active (see Section 4). |
| 23 | `getTargets()` | `target:list` | Command `get_targets` | Returns `TargetsState` without any remote tokens. |
| 24 | `onTargets(handler)` | `target:push` | Event `target:push` (`listen`) | Emitted on `select_target` / `forget_remote`. |
| 25 | `selectTarget(id)` | `target:select` | Command `select_target` | Switches active target and emits `target:push` + `daemon:status-push`. |
| 26 | `pairRemote(request)` | `target:pair` | Command `pair_remote` | Refuses pairing cleanly until OS keychain sealing is implemented (`canStoreCredentials: false`). |
| 27 | `forgetRemote(id)` | `target:forget` | Command `forget_remote` | Removes paired remote in state and resets active target to `local` if needed. |
| 28 | `onBackgroundEvent(handler)` | `target:background-event` | Event `target:background-event` (`listen`) | Reserved for local `task.changed` events while viewing a remote target. |

Also wired at startup:
- `tauri-plugin-single-instance`: focuses and shows window `"main"` on second launch (`unminimize` -> `show` -> `set_focus`), mirroring Electron's `requestSingleInstanceLock` + `second-instance`.

---

## 3. Windows WebView2 Runtime & Bundle Findings

- **Installed runtime verified on host:** Registry key `HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}` reports Evergreen WebView2 Runtime version **`159.0.4402.78`** at `C:\Program Files (x86)\Microsoft\EdgeWebView\Application`.
- **Compile/link behavior:** `tauri-runtime-wry 2.14.0` and `webview2-com 0.39.1` compiled and linked cleanly during `cargo check` / `cargo test` with no extra WebView2 SDK download step required because `webview2-com-sys 0.39.1` embeds the loader/COM bindings and locates the Evergreen runtime dynamically.
- **Bundling trade-offs (`tauri-utils 2.11.1`, `WebviewInstallMode`):**
  - Default / `downloadBootstrapper` / `embedBootstrapper` (+~1.8 MB) require internet access at install time if Evergreen is absent.
  - `offlineInstaller` adds ~127 MB to the installer; `fixedRuntime` adds ~180 MB. For Windows 11 targets (where Evergreen is typically preinstalled), `embedBootstrapper` or `downloadBootstrapper` keeps the installer dramatically smaller than Electron's ~100+ MB Chromium binary.

---

## 4. OS Notification Click-to-Focus Limitations & Workarounds in Tauri 2

Verified directly against `tauri-plugin-notification 2.8.1` (`src/desktop.rs` and `src/models.rs`):

1. **Windows toast persistence gap (Action Center):** On Windows (`tauri-winrt-notification`), `show_tracked` spawns a thread (`wait(...)`) that listens only while the toast banner is actively on screen. Once the toast expires or moves into the Windows **Action Center**, clicking it does **not** invoke `on_action` (`desktop.rs`: *"a click is only reported while the toast is on screen, not once it moved to the Action Center"*).
2. **Dev binary AUMID behavior:** When running from `target\debug` or `target\release`, `tauri-plugin-notification` skips calling `notification.app_id(&self.identifier)` (`desktop.rs` lines 512-516), so notification grouping/identity differs from an installed bundle.
3. **Listener registration ordering requirement:** `NotificationBuilder::show` checks `shared.has_listeners()` at the moment `.show()` is called. If `app.notification().on_action(...)` is not registered beforehand (e.g. inside `.setup(...)`), clicks go untracked on all platforms (and on Linux D-Bus, the `"default"` tap action is not registered).
4. **Notification dismissal APIs:** `remove_active` and `remove_all_active` are no-ops on Windows and macOS (`notify-rust` limitation).
5. **Implemented spike pattern & production workaround:**
   - The spike registers `app.notification().on_action(...)` inside `.setup(...)`, attaches `taskId` and `targetId` via `NotificationBuilder::extra(...)`, brings window `"main"` to the foreground on `action_id == "tap"`, and emits `ui:notification-activate`.
   - For reliable post-dismissal **Action Center** activation on Windows in production, a native WinRT `ToastNotificationManager` integration with a registered Start Menu shortcut `AppUserModelID` (`io.github.shyoo.warmstart`) and COM `ToastActivator` CLSID would be needed outside `tauri-plugin-notification`.

---

## 5. `tauri-build` & Capability Findings

- **Crate version pinning:** `crates.io` already publishes `tauri` / plugin `3.0.0-alpha.*` pre-releases, so `src-tauri/Cargo.toml` pins major version `"2"` explicitly (`tauri 2.13.1`, `tauri-build 2.8.1`).
- **`frontendDist` compile-time requirement:** `tauri::generate_context!()` validates `build.frontendDist` (`../out/renderer`) at build time, so `out/renderer` must exist on disk (already built in this checkout; otherwise generated via `npm run build`) before `cargo check` / `cargo test` compiles `src-tauri`.
- **Window & resource embedding:** `tauri-build 2.8.1` + `tauri-winres 0.3.7` consumed `src-tauri/icons/icon.ico` and `src-tauri/icons/icon.png` cleanly without altering `resources/`. `tauri.conf.json` accepted `"backgroundColor": "#0e1013"` matching renderer `--color-bg` to avoid white flash on startup.
- **Generated ACL & capability validation:** `tauri-build::build()` emits `src-tauri/gen/schemas/{acl-manifests,capabilities,desktop-schema,windows-schema}.json` and validates `capabilities/default.json` permissions at compile time:
  - `tauri-plugin-single-instance` exposes no JS IPC commands and has no ACL manifest entry (do not add `single-instance:default` to `capabilities/default.json`).
  - Minimal capability set verified against `acl-manifests.json`: `core:default`, `core:window:allow-show`, `core:window:allow-set-focus`, `core:webview:allow-set-webview-zoom`, `dialog:default`, `opener:default`, `notification:default`.
- **Cargo `tokio` test feature note:** Adding `macros` to `tokio` features in `src-tauri/Cargo.toml` is required for `#[tokio::test]` async tests.
