# Testing

Warmstart tests without a signed-in agent. The frontend tests use TypeScript sources. Rust tests
exercise the daemon, its crates and the desktop host, including integration fixtures with temporary
databases and repositories.

## 1. Commands

| Scope | Command | What it exercises |
|---|---|---|
| Frontend and tooling | `npm test` | Shared contracts, renderer, mobile UI and development scripts |
| Rust workspace | `cargo test --workspace` | Unit tests, adapter golden fixtures (`crates/warmstart-adapters/tests/fixtures/`), edge-case suites, and daemon E2E suites (`routing_e2e`, `debate_e2e`, `runtime_lifecycle_e2e`) |
| Tauri host | `npm run build`, `npm run build:rust`, then `WARMSTART_REQUIRE_DAEMON=1 cargo test --manifest-path src-tauri/Cargo.toml` | Host commands, lifecycle, window state, events, desktop client, and live-daemon shell integration (`src-tauri/tests/shell_integration.rs`) |
| Daemon binary | `npm run build:rust` then `npm run test:daemon` | HTTP/WS, authentication, task and project lifecycle, remote pairing, data adoption and shutdown |
| CLI and RPC contract | `npm run build:rust` then `npm run test:rust:phase1`, `node test/rust-rpc-coverage.test.mjs`, and `npm run test:contract` | CLI and MCP commands, RPC catalog coverage, and runtime TS-AST wire validation of live `/rpc` responses and `/events` WebSocket payloads against `src/shared/protocol.ts` |
| L3 UI (headless browser) | `npm run build`, `npm run build:rust`, then `npm run test:ui -- --require-browser` | Built desktop bundle served behind a token-free test bridge against a live isolated `warmstart-daemon`, driven over CDP (WS push, `DebateBoard`, controller chat refusal, zero uncaught exceptions) |
| Daemon performance | `npm run build:rust` then `npm run test:perf` | Latency and payload sanity checks for the running Rust daemon |
| Desktop package | `npm run build`, `npm run pack:tauri`, then `npm run test:pack` | Headless desktop startup, bundled resources, isolated daemon, PTY output, structured RPC errors, live WS events, and graceful shutdown |
| Live agent | `npm run test:e2e` | A real agent completing and landing a task |

`npm run test:rust` runs both Rust test commands. `npm run test:all` builds the frontend, runs
the frontend and Rust tests, builds the debug desktop app and sidecars, and drives the daemon,
contract, UI, performance, and desktop smoke suites. `npm run test:tauri:pack` checks packager
configuration without compiling.

The binary suites test the build products already on disk. Rebuild before using them to verify a
source change. Use the debug profile for the daemon suite and `npm run pack` for the release
desktop binary. The packaged smoke suite uses the newest host binary by default and accepts
`--release` to require the release profile and `--app` to exercise the macOS app bundle. The
smoke checks exercise host startup and the daemon API. Drive renderer interaction changes in the
desktop app as well.

Build `warmstart-mcp` before the Codex integration suite. CI supplies `WARMSTART_MCP_BIN` so the
test resolves the helper even when Cargo or `llvm-cov` puts the test binary in a different directory.

⛔ **Only run the live-agent suite with explicit authorization.** `test:e2e` requires
`WARMSTART_E2E=1` and spends the adopted account's quota. CI uses only token-free tests.

## 2. How to write a check

- **A suite must be able to run twice concurrently.** Give each invocation a temporary data
  directory and repository, use an OS-assigned port and isolate the native WebView profile.
  Bound waits at the resource being exercised. When a landing writes task status before releasing
  its project lease, wait for the lease release before attempting the next landing. Wait for
  `question.opened` before answering a live question. The event follows waiter registration.
- **Keep the desktop smoke app headless.** Set `WARMSTART_HEADLESS=1` before launch. A change to
  visible window behavior needs an actual desktop verification. CI provides a virtual display and
  an isolated D-Bus session for the Linux desktop smoke.
- **Ask the daemon to shut down using its RPC.** For a test window, verify the specific process's
  identity before stopping it. Never stop processes by image name or an unverified PID.
  Give the headless browser its own process group on Unix. Close it over DevTools before removing
  its profile, and verify its unique profile argument if a forced stop is needed.
- **Assert that fixtures actually exercise the claim.** Check non-empty rows before asserting
  behavior on runs, workers or sessions. Skip visibly with a reason for genuine host limitations.
  A test for selection logic should supply a fixture instead of depending on installed agent CLIs.
  Supply process metadata to lock eviction fixtures so they exercise the same verdicts on every OS.
- **Prove a new guard can fail.** Mutate the implementation temporarily and watch the check go
  red. A check that depends on case folding must use a fixture with letters that change case.
- **Disable workers whose runner events are injected.** An isolated database still runs the
  scheduler. In t1753 an enabled synthetic Muse worker launched the installed CLI during a quota
  sweep and opened Meta sign-in in the operator's browser.
- **Keep git-shelling fixtures isolated.** Unset `GIT_DIR` and
  `GIT_WORK_TREE` where applicable before spawning fixture repositories. An inherited Git
  environment once redirected a fixture's commit to the task checkout.
- **Keep path fixtures portable.** A Windows-looking path is relative on POSIX. Use a temp directory
  for any fixture the subject may write, and use literal file edits for Windows backslashes.
  Resource discovery fixtures supply a representative binary path because coverage tools can place
  test executables deeper than a normal build.

## 3. Coverage and timing

`npm run coverage` measures TypeScript sources with V8, without adding a coverage threshold.
`cargo llvm-cov --workspace --summary-only` measures Rust coverage (run in the CI `coverage` job on
`main` and `workflow_dispatch` via `taiki-e/install-action@cargo-llvm-cov`).

`npm test` retains a one-minute wall-time warning (`WARMSTART_TEST_WARN_MS` overrides it).
Treat times during concurrent builds as separate measurements. Record the host, invocation and
counts alongside the timings.
