# Warmstart Rust Backend + Tauri 2 Migration Plan (t1614)

**Date:** 2026-12-25
**Baseline:** `v0.3.18` (`c430017a8979f6c1240630691852b296142ad03d`)
**Decision:** Option B — Full rewrite of Warmstart's TypeScript/Node.js backend (`orchestratord`, `warmstart-agent`, `warmstart-mcp`) to Rust and desktop shell (`src/main`, `src/preload`) to Tauri 2, dropping Electron.

> Stale-by-design plan of record under `transient_docs/`. Never read for live status; `HANDOFF.md` tracks current state.

## 1. Measured `v0.3.18` Baseline

Measured via `git ls-files` and `src/daemon/db.ts` on 2026-12-25:

- `src/daemon`: 143 prod `.ts` files, **77,781 lines**, 189 test files (~3,791 test cases), 425 `db().prepare()` sites, **101 SQLite migrations** (`MIGRATION_COUNT = 101`, including 56 JS function migrations), 421 subprocess/git/exec call sites.
- `src/shared`: 27 prod `.ts` files, **11,657 lines**, 19 test files, 230+ exported runtime symbols.
- `src/mcp`: 3 prod files, 2,060 lines.
- `src/agentcli`: 2 prod files, 459 lines.
- `src/main`: 15 prod files, 2,327 lines; `src/preload`: 2 files, 103 lines.
- `src/renderer`: 138 prod files, 41,619 lines (never imports Electron directly).
- `src/mobile`: 19 prod files, 2,159 lines.
- Wire protocol (`src/shared/protocol.ts`): **179 `RpcMap` methods**, **19 `DaemonEvent` variants**.
- Renderer IPC (`src/shared/ipc.ts` / `src/preload/index.ts`): **28 methods** on `window.agentyard` (`AgentyardApi`).
- Host Rust toolchain: `rustc 1.99.1`, `cargo 1.99.1`.

## 2. Core Architectural Decisions

1. **Strangler-fig ordering:** Build and prove the Rust helpers (`warmstart-agent`, `warmstart-mcp`) and Rust `orchestratord` **first** while keeping Electron + React + L2 `test/daemon.test.mjs` + L3 `test/ui.test.mjs` as the unchanged verification oracle. Swap `src/main` + `src/preload` to Tauri 2 **last** (Phase 5).
2. **SQLite schema baseline (`warmstart-db`):** Pin the schema baseline at `v0.3.18` (`user_version = 101`). Fresh databases (`user_version == 0`) initialize directly at `101`. Pre-baseline existing databases (`0 < user_version < 101`) fail with an explicit actionable error instructing the user to upgrade through Warmstart `v0.3.18` first — avoiding porting 56 legacy JS function migrations. Forward Rust migrations above `101` are numbered, append-only, and replay-safe.
3. **Shared logic parity (`warmstart-protocol` + `warmstart-core`):**
   - `ts-rs` generates TypeScript wire definitions from `warmstart-protocol`.
   - Server-derived RPC fields carry display computations where practical so logic lives once in Rust.
   - Pure live-UI helpers (`quotapace`, `modeltags`, `modelroutes`, `modelsort`, `routing`, `credits`, `capacity`, `billing`, `workerstatus`, quota helpers from `tasks.ts`) live in `warmstart-core` and are verified against shared JSON golden fixtures under `test/fixtures/shared-golden/`.
4. **Security & operational invariants (unchanged from `AGENTS.md`):**
   - Renderer never holds the daemon token.
   - `warmstart-agent` reads only `WARMSTART_AGENT_URL` / `WARMSTART_AGENT_TOKEN` (never `orchestratord.json`).
   - `warmstart-mcp` enforces `WARMSTART_TIER` (`worker`/`controller`, never self-promotable) and never exposes `task_delete`.
   - Spawned CLIs receive scrubbed `spawn_env()` prefix-denying `CLAUDE*` / `ANTHROPIC_*`.
   - Never kill by image name or bare PID; verify command line / start time and fail closed.
   - All path comparisons go through `same_path` (`warmstart-os::fspath`).

## 3. Cargo Workspace Layout

Root `Cargo.toml` (Wave 1 members; `src-tauri` excluded until Phase 5 integration):

- `crates/warmstart-protocol` — Wire protocol (`DaemonEndpoint`, `RpcRequest`, `RpcResponse`, `RpcError`, core domain enums/structs) matching `src/shared/protocol.ts`.
- `crates/warmstart-core` — Pure domain logic ported from `src/shared/` + golden fixture tests.
- `crates/warmstart-os` — Native Win32/POSIX primitives (`fspath`, `which`, `spawn_env`, `cow`, `lock`, `stall`).
- `crates/warmstart-db` — `rusqlite` (bundled) WAL store, serialized writer + read-only pool, `v0.3.18` baseline schema (101).
- `crates/warmstart-pty` — `portable-pty` session wrapper, bounded ring buffer, ANSI stripping, `termquery` responder.
- `crates/warmstart-agent` — Native `warmstart-agent` CLI binary replacing `src/agentcli/`.
- `crates/warmstart-mcp` — Native `warmstart-mcp` stdio MCP server binary replacing `src/mcp/`.
- `src-tauri/` — Isolated Tauri 2 desktop shell spike (Gate 0 Spike B) pointing at `../out/renderer`.

## 4. Gate 0 Spikes & Phases

- **Gate 0 Spikes (Wave 1):**
  - Spike A: `warmstart-pty` Windows ConPTY live spawn/resize/output/teardown.
  - Spike B: `src-tauri` WebView2 shell, plugins, notification click-to-focus notes, 28-method IPC mapping.
  - Spike C: `warmstart-db` WAL multi-reader concurrency while writer holds a transaction.
- **Phase 1 (Wave 1–2):** `warmstart-agent` and `warmstart-mcp` native binaries wired into the existing TS daemon.
- **Phase 2 (Wave 1–2):** `warmstart-db`, `warmstart-os`, `warmstart-core` + `warmstart-vcs` (git/jj/worktrees).
- **Phase 3 (Wave 1–3):** `warmstart-pty` + `warmstart-adapters` + quota/cost model engines.
- **Phase 4 (Wave 3–4):** Full Rust `orchestratord` (`axum` HTTP `/rpc` + `/agent` + WebSocket `/events`), scheduler, delegation, review, landing, verified against unchanged L2 `test/daemon.test.mjs` and L3 `test/ui.test.mjs`.
- **Phase 5 (Wave 5):** Tauri 2 shell replacing Electron `src/main` + `src/preload`, packaging, release pipeline, and Electron removal.

## 5. Wave 1 Parallel Subtask Decomposition

7 disjoint tasks (no shared edited files; root `Cargo.toml` pre-declares all 7 workspace crates):

1. `crates/warmstart-agent/**` (`Med`) — Native `warmstart-agent` CLI + loopback HTTP tests.
2. `crates/warmstart-mcp/**` (`Med`) — Native `warmstart-mcp` stdio MCP server + mock RPC tests.
3. `crates/warmstart-db/**` (`Med`) — SQLite WAL store + `v0.3.18` (101) schema + Spike C concurrency test.
4. `crates/warmstart-os/**` (`Med`) — Native Win32/POSIX `fspath`, `which`, `spawn_env`, `cow`, `lock`, `stall`.
5. `crates/warmstart-pty/**` (`Med`) — `portable-pty` wrapper + `termquery` + Spike A live ConPTY test.
6. `crates/warmstart-core/**` + `test/fixtures/shared-golden/**` (`Low`) — Pure `src/shared/` port + golden fixtures.
7. `src-tauri/**` (`Low`) — Tauri 2 shell spike (Spike B) + 28-method `window.agentyard` mapping.
