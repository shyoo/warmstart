# Warmstart — Session Handoff

Warmstart now builds the Tauri desktop host, Rust daemon, native agent CLI and native MCP server.
Vite builds the desktop and phone frontends. Migration 108 adds `recurring_tasks` and
`tasks.recurring_task_id` (after Migration 107's `runs_completed_tokens` index, Migration 106's
worker watch columns, Migration 105's opening prompt backfill, Migration 104's
`workers.default_efforts_json`, Migration 103's `workers.quota_pacing_json`, and Migration 102's
`task_epochs`, `runs.epoch_id`, and `tasks.epoch_policy_json`). Older schemas need the v0.3.18
migration step documented in [Data model](docs/data-model.md).

**Fold children tasks and commits in this task by default (2026-12-29, t1868)** wraps the right-pane `CHILDREN` ledger row in a collapsed-by-default `ChildrenFact` `<details className="fact-children-disclosure">` (displaying task count and priority-ordered `summarizeChildStatuses` breakdown) and turns `CommitsBox` into a collapsed-by-default `<details className="detail-side-box side-commits-disclosure">` matching `SideTimeline` (deferring `CommitRow` mount and `task.commitDiff` fetches until expanded). Updated [`TaskThread.tsx`](src/renderer/src/components/TaskThread.tsx), [`app.css`](src/renderer/src/styles/app.css), [`TaskThread.test.tsx`](src/renderer/src/components/TaskThread.test.tsx), and [`docs/ui.md`](docs/ui.md).

**Add opt-in LoomFS trunk mount config, fail-closed `ensure_trunk_mount`, `snapshotExcludes` & trunk diagnostics (2026-12-29, t1864)** adds preliminary opt-in code support under `workspaces.loomfs.trunk` (no live trunk migration; zero extra calls when omitted/disabled): (1) [`loomfs.rs`](crates/warmstart-vcs/src/loomfs.rs) and [`lib.rs`](crates/warmstart-vcs/src/lib.rs) add `LoomFsTrunkConfig` (`enabled`, `workspaceName`, `passthroughDirs` defaulting to `[".git", ".jj"]`, `readonlyGlobs`, `snapshotExcludes`), validate/normalize/deduplicate inside `parse_and_validate_loomfs_value` (rejecting absolute paths and `.`/`..`), add `trunk_workspace_name`, fail-closed `ensure_trunk_mount` (normalizing `trunk_dir`, checking `doctor.mount_mode`, reusing mounted workspaces, rejecting registered unmounted workspaces, calling `ensure_mount_target_absent`, mounting WITHOUT `--owner-pid` with merged passthrough/readonly rules), and `ensure_base_snapshot_with_excludes` (wrapped by `ensure_base_snapshot`). (2) [`projects.rs`](crates/warmstart-daemon/src/rpc/projects.rs) runs `ensure_trunk_mount` before slot provisioning when `trunk.enabled` and merges `cfg.passthrough_dirs` + `trunk.snapshot_excludes` into Mode B snapshots; [`projects_ext.rs`](crates/warmstart-daemon/src/rpc/projects_ext.rs) extends `project.poolStorage`'s `loomfs` block with read-only `trunk` diagnostics (`configured`, `enabled`, `mounted`, `workspaceId`, `mountPath`, `mountState`, `reason`); [`tasks.ts`](src/shared/tasks.ts) adds `LoomFsTrunkConfig`/`LoomFsTrunkStatus`. Verified on Windows (2026-12-29): `warmstart-vcs` loomfs (11/11), `t1856_loomfs_pool` (4/4), `cargo test --workspace --no-fail-fast` (96 suites, 670 passed, 0 failed, 1 ignored; initial run had 1 `t1744_debate_fixes` flake that passed 4/4 on re-run), `typecheck`, `lint`, `npm test` (138/139 files, 1,493 passed, 1 skipped), and `build`.

**Optimize long-running thread loading across daemon & UI (2026-12-29, t1863)** fixes multi-second `task.get` stalls and eager thread DOM bloat on tasks like `t1755` (measured baseline: 272 msgs, 85 runs, 6 epochs, 2,629 step lines, 1.64 MB, `3.07–4.28s` per `task.get`) and `t1438` (76 runs, `3.85–5.20s` per `task.get`, vs `2.7ms` on `t1858`): (1) [`pricing.rs`](crates/warmstart-daemon/src/pricing.rs) adds `prices_for_runs` and [`tasks.rs`](crates/warmstart-daemon/src/rpc/tasks.rs) (`load_task_runs_json`) calls it once per task instead of per-run `price_for_run`, eliminating 62–76× `run_detail_cache` (64-entry cap) thrashing over 2,139 runs / 39,062 `quota_samples`. (2) [`threadfold.ts`](src/renderer/src/lib/threadfold.ts) + [`TaskThread.tsx`](src/renderer/src/components/TaskThread.tsx) fold earlier epochs and middle turns behind click-to-expand `.thread-fold` bars for >40-message threads (keeping opening prompt, recent tail, pending queued messages, and live tail visible, with `Show 25 more` and `Expand all`), lazily mount closed `msg.detail`, `epoch.rolled_over` briefs, completed-run step disclosures, and `FoldedMarkdown` tails ([`Markdown.tsx`](src/renderer/src/components/thread/Markdown.tsx)), memoize `timeline` and per-run lookups, and defer `ActivityDisclosure` `join('\n')` to copy ([`Disclosure.tsx`](src/renderer/src/components/thread/Disclosure.tsx)). (3) [`threadbubble.ts`](src/renderer/src/lib/threadbubble.ts) indexes `promptAnchors`, `dedupeThreadMessages`, and `runActivityAnchors` to O(M+R). Tests added: `prices_for_runs_batches_more_than_cache_limit_accurately` (`pricing_parity.rs`), `threadfold.test.ts`, and `Thread` folding/lazy assertions; updated `docs/ui.md`.

**Normalize relative `pool_dir` / LoomFS mount paths lexically (2026-12-29, t1858)** fixes `loomfs-mount-helper` rejecting unnormalized relative `workspaces.root` paths (e.g. `c:\Dev\warmstart\../warmstart_loomfs_workspaces`): (1) Added pure-Rust `normalize_lexical_path` in [`fspath.rs`](crates/warmstart-os/src/fspath.rs) (re-exported from [`lib.rs`](crates/warmstart-os/src/lib.rs)) that collapses `.`/`..` (clamping rooted prefixes, preserving relative leading `..`), normalizes separators to `\` on Windows (`/` on POSIX), preserves drive/UNC/extended-length prefixes verbatim, and never requires the leaf path to exist. (2) Applied it in `mount_workspace`, `ensure_pool_mount`, and `ensure_slot_mount` ([`loomfs.rs`](crates/warmstart-vcs/src/loomfs.rs)) and in `project_pool_dir` ([`projects.rs`](crates/warmstart-daemon/src/rpc/projects.rs)). (3) Added unit tests covering the exact regression path, mixed slashes/`.`, fake `loomfs-cli` forwarding, and `project_pool_dir`. Verified on Windows (2026-12-29): `warmstart-os` (6/6 fspath), `warmstart-vcs` (6/6 loomfs), `t1856_loomfs_pool` (3/3), `wave8_auto_land` (16/16 serial after 5s parallel timeout flake), `wave8_e2e` (3/3), remaining workspace crates (0 failed), `typecheck`, `lint`, `npm test` (136/137 files, 1,483 passed, 1 skipped), and `build`.

**Add 7d quota usage saw-tooth history graph in Statistics (2026-12-29, t1859)** adds time-series visibility into how each worker's 7-day quota rises and resets: (1) [`quotapace.rs`](crates/warmstart-core/src/quotapace.rs) adds `detect_window_resets` (`scheduled`, `early`, `drop`) and peak/cliff-preserving `downsample_quota_history`, sharing reset-detection constants with `summarize_window_resets`. (2) [`workers.rs`](crates/warmstart-daemon/src/rpc/workers.rs) and [`mod.rs`](crates/warmstart-daemon/src/rpc/mod.rs) expose `quota.history` (filtered strictly to 7d windows, grouping `window_group` aliases continuously, keeping active workers with no readings honest with `series: []`). (3) [`protocol.ts`](src/shared/protocol.ts), [`prefs.ts`](src/renderer/src/lib/prefs.ts), [`QuotaHistory.tsx`](src/renderer/src/components/QuotaHistory.tsx), [`Statistics.tsx`](src/renderer/src/components/Statistics.tsx), and [`app.css`](src/renderer/src/styles/app.css) add the **7d Usage** tab with `6h` / `24h` / `7d` / `14d` / `30d` / `90d` / `all` ranges, **By worker** / **Combined** views, interactive crosshair tooltips, reset pills, and missing-worker notices.

**Add opt-in native LoomFS pool backend (Mode A/B) & storage diagnostics (2026-12-29, t1856)** adds zero-FFI `loomfs-cli --json` integration under `workspaces.loomfs` ([`loomfs.rs`](crates/warmstart-vcs/src/loomfs.rs), [`pool.rs`](crates/warmstart-vcs/src/pool.rs), [`projects.rs`](crates/warmstart-daemon/src/rpc/projects.rs), [`projects_ext.rs`](crates/warmstart-daemon/src/rpc/projects_ext.rs), [`ops_ext.rs`](crates/warmstart-daemon/src/rpc/ops_ext.rs), [`prompt_dispatch.rs`](crates/warmstart-daemon/src/runtime/prompt_dispatch.rs), [`auto_land.rs`](crates/warmstart-daemon/src/runtime/auto_land.rs), [`warmstart-agent`](crates/warmstart-agent/src/tools.rs), [`warmstart-mcp`](crates/warmstart-mcp/src/tools.rs), [`tasks.ts`](src/shared/tasks.ts)): Mode A `ensure_pool_mount`, Mode B `ensure_slot_mount`/snapshots/fsmonitor, and read-only `project.poolStorage` diagnostics.

**Fix WebView2 renderer freeze from ReDoS in markdown link regex (2026-12-29, t1852)** replaces the nested-quantifier markdown link alternative in `INLINE` ([`markdown.ts`](src/renderer/src/lib/markdown.ts)) with a linear non-backtracking `scanMarkdownLink` scanner and `pushText` coalescer. A truncated closing reply on `t1852` (`task_messages.id = 23509`, ending mid-URL inside a truncated `design.md` `file://` markdown link) pegged the WebView2 JS thread at 100% CPU (`2^45` backtracks), freezing all keyboard/mouse input. Added regression tests for `MSG 23509`, adversarial unclosed links/brackets, adjacent-text merging, and angle-bracketed/space+paren destinations in [`markdown.test.ts`](src/renderer/src/lib/markdown.test.ts); updated [`docs/ui.md`](docs/ui.md). On Windows (2026-12-29): `typecheck`, `npm test` (136/137 files, 1,483 passed, 1 skipped), `lint`, and `build` passed.

**Fix `landing` ↔ `landing_queued` spin loop on missing target branch / auto-land error (t1853 ← t1852)** fixes `t1852` looping ~2–3×/s (4,653 `WARN auto-land failed` lines in `orchestratord-2026-12-29.log` from `keylease`'s unborn `master` HEAD with `landing.target: "main"`): `land_completed_task_guarded` propagated `landed_ref`/`commits_only_on` `Err("neither main nor origin/main resolves")` instead of calling `hold_task`, and `land_completed_task_inner` left `landing_queued` untouched while calling `nudge_scheduler()` on `Err(_)`. Now `landed_ref`/`commits_only_on` errors hold at `awaiting_human` (`landing.failed`), `hold_if_still_queued_on_error` guards `load_project_for_task`/`land_completed_task_guarded`/`spawn_land_completed_task` `Err` paths, and `nudge_scheduler()` is skipped on `Err(_)` ([`auto_land.rs`](crates/warmstart-daemon/src/runtime/auto_land.rs)). On Windows (2026-12-29): `wave8_auto_land` (16/16), `t1717_fixes` (5/5), and `t1761_delegation_and_aggregate_landing` (8/8) passed.

**Fix `agent.projectAdd` ignoring top-level `workspaceLocation`/`workspaceRoot` (t1844)** merges top-level `workspaceLocation`, `workspaceRoot`, and `poolSize` with nested `params.policy` in `rpc_agent_project_add` ([`ops_ext.rs`](crates/warmstart-daemon/src/rpc/ops_ext.rs)), with top-level `workspaceLocation: "managed"` overriding nested `policy.workspaceRoot`, so `warmstart-agent project_add --workspace-location custom --workspace-root <path>` persists `workspaces.root` in `.warmstart/project.json` and creates pool slots at the custom root. On Windows (2026-12-29): `t1791_project_settings_update` (4/4 incl. `agent_project_add_persists_custom_workspace_root_and_honors_pool_setup`), `wave6_ops` (6/6), and `wave6_projects` (5/5) passed.

**Add recurring task support across daemon, MCP, CLI & UI (t1827)** adds zero-token recurring schedules (`daily`, `weekly`, `monthly`, `interval`, and 5-field `cron`) with `timezone` (`local`/`UTC`/offset), `overlap_policy` (`allow` | `skip_if_active`), `missed_policy` (`run_once` | `skip`), and optional `max_runs`: (1) pure-`std` engine in [`recurrence.rs`](crates/warmstart-core/src/recurrence.rs), Migration 108 in [`migrations.rs`](crates/warmstart-db/src/migrations.rs), and `RecurringTask` CRUD in [`repositories.rs`](crates/warmstart-db/src/repositories.rs). (2) Zero-token scheduler firing with CAS on `next_run_at` in [`runtime/recurring.rs`](crates/warmstart-daemon/src/runtime/recurring.rs) and [`scheduler_loop.rs`](crates/warmstart-daemon/src/scheduler_loop.rs), plus `recurring.*` and worker-tier `agent.recurringList` / `agent.recurringCreate` / `agent.recurringUpdate` RPCs in [`rpc/recurring.rs`](crates/warmstart-daemon/src/rpc/recurring.rs) (mandate-scoped; delete is human-only). (3) Exposed `recurring_list`, `recurring_create`, and `recurring_update` in [`warmstart-mcp`](crates/warmstart-mcp/src/tools.rs) (worker + controller) and [`warmstart-agent`](crates/warmstart-agent/src/tools.rs) CLI (`FieldType::StringOrJson` accepts both shorthand strings and JSON objects). (4) Added shared TS types ([`recurrence.ts`](src/shared/recurrence.ts)) and a collapsible **Recurring** panel inside [`Tasks.tsx`](src/renderer/src/components/Tasks.tsx) ([`RecurringTasks.tsx`](src/renderer/src/components/RecurringTasks.tsx)).

**Fix false green sidebar project completion dots after `completedLimit: 0` (t1820)** fixes previously completed projects (e.g. `warmstart`'s `t1809` from `00:24:31`, 7h before `orchestratord` pid 21488 started) lighting green (`project-dot--completed`) when switching/viewing projects: `t1717` switched `App.tsx` startup `task.list` to `completedLimit: 0`, leaving historical `completed` tasks out of `ProjectCompletions.statuses`; subsequent lazy `observeTasks` reads (`Tasks`, `Flow`, `TaskThread`) and `task.changed` updates called `observe(..., false)` and treated first-seen historical completions as unread. All three `App.tsx` `observe` calls now pass `knownTransitionsOnly = true` (removing unused `completionSnapshotLoaded`) so only transitions from a known non-`completed` status light a project green ([`projectcompletion.ts`](src/renderer/src/lib/projectcompletion.ts), [`App.tsx`](src/renderer/src/App.tsx)).

**Fix patch-equivalent `MergeBranch` landing queue & `landing_queued` composer controls (t1809 ← t1803)** fixes `t1803` appearing stuck after clicking **Land** while its parent (`t1792`) held `ws3` with `t1803`'s patch already cherry-picked (`1c6eac8cb` vs `2b9b21b72`, `git cherry -v` `-`): (1) Added conservative read-only `branch_commits_equivalent_to` ([`git.rs`](crates/warmstart-vcs/src/git.rs), skipping merge commits and requiring `-` with zero `+` lines) and `merge_branch_empty_reason` ([`auto_land.rs`](crates/warmstart-daemon/src/runtime/auto_land.rs)) run before `workspace_contention_reason` in `land_completed_task_inner`, `eligible_queued_landing_ids`, and `spawn_land_completed_task` (and after `unique == 0` in `land_completed_task_guarded`), plus `effective_unlanded_commits` in [`tasks_ext.rs`](crates/warmstart-daemon/src/rpc/tasks_ext.rs), so already-present patches hold immediately with `empty_commit_guard` instead of queueing on a busy parent slot or claiming a fake landing. (2) Added `'landing_queued'` to `STOPPABLE` ([`taskview.tsx`](src/renderer/src/lib/taskview.tsx), already in `CANCELLABLE`), added `queued?: boolean` to `task.land` / `task.setFinishPolicy` in [`protocol.ts`](src/shared/protocol.ts), and stopped `Decide.tsx` from treating `queued: true` as an error.

**Fold Artifacts disclosure by default (t1808)** wraps `TaskArtifacts` in a collapsed-by-default `<details className="diff-panel-artifacts">` with a `<summary className="diff-artifacts-label">` and rotating caret matching `SideTimeline`, preventing long artifact lists from crowding the right status pane ([`DiffPanel.tsx`](src/renderer/src/components/thread/DiffPanel.tsx), [`app.css`](src/renderer/src/styles/app.css), [`docs/ui.md`](docs/ui.md)).

**Fix CPU/IO thrashing, restore file logging & prune data artifacts (t1806)** removed single-threaded software-raster flags (`--disable-gpu`, `--disable-software-rasterizer`, `--in-process-gpu`, `--num-raster-threads=1`) from [`tauri.conf.json`](src-tauri/tauri.conf.json); raised SQLite `cache_size` to `-16384` (16 MB) in [`lib.rs`](crates/warmstart-db/src/lib.rs), added Migration 107's `runs_completed_tokens` index, and cached `hist_median_tokens` on `RpcState` in [`scheduler_loop.rs`](crates/warmstart-daemon/src/scheduler_loop.rs) (5 min max / 30 s min refresh); added `Db::set_run_activity_json`/`set_run_note_if_null` (`turn_handler.rs`, `rpc/agent.rs`) to avoid spurious `pricing_epoch` rebuilds; and added `prune_data_dir_artifacts` (7 backups, 14 logs, 2 installers) + `DailyFileLogLayer` ([`lifecycle.rs`](crates/warmstart-daemon/src/lifecycle.rs), [`main.rs`](crates/warmstart-daemon/src/main.rs)) and `prune_old_installers` ([`updates.rs`](src-tauri/src/updates.rs)).

**Defer epoch rollover until next user message or dispatch (t1795)** removes the two eager parking-time `maybe_trigger_turn_end_rollout(..., requeue_after_rollout: false, ...)` calls in [`turn_handler.rs`](crates/warmstart-daemon/src/runtime/turn_handler.rs) so tasks no longer post `Epoch N started` right after finishing while waiting on the user. Queued follow-ups, delegation wakes, and pre-dispatch (`check_pre_dispatch_rollout`) still roll over cleanly (`docs/sessions.md`, `t1795_rollout_waits_for_next_user_message_instead_of_parking_turn_end` in [`t1728_epoch_rollout.rs`](crates/warmstart-daemon/tests/t1728_epoch_rollout.rs)).

**Remove duplicate landing progress line in Decide strip (t1794)** removes the duplicate `role="status"` `formatLandingProgress` note (plus unused `landingActive` and `now` prop) from [`Decide.tsx`](src/renderer/src/components/thread/Decide.tsx) and its call site in [`TaskThread.tsx`](src/renderer/src/components/TaskThread.tsx), since the thread's live `msg--landing` bubble already displays the progress directly above it (button stays `Landing…` and tooltips keep progress detail).

**Complete button for idle tasks (t1796)** restores the **Complete** button beside **Send** (and **Mark done** in the Tasks row menu) for `idle` tasks introduced by `t1785`: added `COMPLETABLE = new Set(['paused_user', 'idle'])` in [`taskview.tsx`](src/renderer/src/lib/taskview.tsx), wired it into `Compose` in [`TaskThread.tsx`](src/renderer/src/components/TaskThread.tsx) (keeping **Resume** scoped to `paused_user`/`failed`) and into `hasPriorActions` / **Mark done** in [`Tasks.tsx`](src/renderer/src/components/Tasks.tsx), and updated [`docs/ui.md`](docs/ui.md).

**Smart Route stickiness, pool resolution, unknown `context_window` & dispatch rationale (t1793 ← t1747)** fixes why reassigning `t1747` to Smart Route stayed on `CodexFirst` (`basis: "sticky"`) despite `Antigravity` scoring 11.19 points higher (`+3.999` vs `-7.191`), plus the Smart Route pool-lookup bug and stale cross-epoch rot: (1) `task.setWorker` (`workerId: null`) and explicit `task.setModel` (`smart`) set `constraints.stickyResetAt` (cleared on pin/dispatch); `scheduler_loop.rs` scopes `sticky_worker_id` and `warm`/`resumable_sessions_by_task` to the active epoch (and `started_at > stickyResetAt`), checks pin model/effort on resumable sessions, and resolves context windows via `resolve_session_context_window` without inventing `200k` (`scoring.rs` scores `context_window == 0` as `0.0` `contextRot`). (2) `collect_smart_route_context` reuses `pricing::resolve_model_pool` (pub(crate)) so discovered models and custom orchestrator presets resolve their own pool instead of inheriting an exhausted sibling pool. (3) Added `format_dispatch_rationale` (`scheduler.rs`) and optional `workerLabel`/`model`/`effort`/`dispatchWhy` on `SmartRouteDecision` (Rust + TS); post-dispatch persists `dispatchWhy`, appends it to `smart_route.decided`, broadcasts `task.changed`, and renders it in `TaskThread.tsx`. On Windows (2026-12-28): `warmstart-core` (39 unit + 5 golden, clippy `-D warnings`), `warmstart-scheduler` (22 unit + 16 integration, clippy `-D warnings`), `t1736_smart_route` (7/7), `t1728_epoch_rollout` (4/4), `t1729_quota_pacing` (3/3), `routing_e2e` (3/3), `typecheck`, `lint`, and `docs.test.ts` (6/6) passed; `warmstart-daemon` clippy reported 0 warnings in touched files.

**Fix agent/CLI project settings & landing verify check persistence (t1791)** fixes the
schema mismatch where `agent.projectUpdateSettings`, `agent.projectAdd`, and `project.setChecks`
wrote plural `"checks"` instead of singular `"check"` (leaving landing verify checks empty on
disk), wrote bogus `config.policy` / flat top-level keys without persisting `.warmstart/project.json`,
skipped `mandate.projectIds` and pool resizes, and omitted `reply`. Shared helpers in
[`projects.rs`](crates/warmstart-daemon/src/rpc/projects.rs) (`load_effective_project_config`,
`write_project_config_atomic`, `apply_project_policy_patch`, `sync_workspace_pool_size`) now back
`project.setPolicy`, `project.setChecks`, `project.setPostLanding`, `project.create`,
`agent.projectSettings`, `agent.projectAdd`, and `agent.projectUpdateSettings` — writing real
`.warmstart/project.json` schema (`check`, `checkGroups`, `landing.*`, `session.*` incl. `epoch`,
`workspaces.*` incl. `poolSize: 0..=32` & relative `workspaceRoot`, `quota.autoResume`,
`prompt.*`), stripping stale plural `checks`, keeping name-only renames DB-only, and exposing
`check` alias, `check_groups`, `epoch`, and `reason` fallback across `warmstart-mcp` and
`warmstart-agent`. On Windows (2026-12-28): `warmstart-agent` (26 unit + 6 loopback),
`warmstart-mcp` (21 unit + E2E), daemon suites (27/27 incl. `t1791_project_settings_update`),
clippy (0 warnings in touched files), `typecheck`, `lint`, `docs.test.ts` (6/6), and
`test:contract` (65/65) passed.

**Worker watches and idle replies (t1785)** add purple `waiting_workers` when splitting or
calling `wait_workers`, with progressive or batch settlement updates, optional periodic briefs,
and one alert after 60 minutes of inactivity per child and quiet period (Migration 106).
Ordinary replies and `turn_complete` keep the task open at `idle` with a per-desktop gray unread
dot. Explicit human questions and actionable holds still use `awaiting_human`.
On Windows (2026-12-28), subtask watch tests (6/6), turn lifecycle tests (5/5),
TypeScript (1,474 passed, 1 skipped), RPC contract (65/65), and browser smoke (12/12) passed.

**Fix cumulative `context_tokens` triggering spurious Codex epoch rollovers (t1782 ← t1747)** fixes
`t1747`'s `Epoch 2 started — rolled over at 2.0M tokens (threshold 500k)` banner when the actual
single-request context was **98,252** tokens (`model_context_window: 475,000`): Codex's
`turn.completed` emits only `final: true` cumulative turn usage (`86,931 + 1,943,506 = 2,030,437`),
and `turn_handler.rs` fell back to writing it into `sessions.context_tokens` whenever no non-final
step `Usage` arrived (inflating all 14 >500k Codex sessions, up to `20.1M` vs `248.6k` actual).
(1) `turn_handler.rs` no longer writes `final: true` cumulative `Usage` into `sessions.context_tokens`
or `latest_context_tokens`, while keeping `runs.*_tokens`, `tokens_since_compact`, `model`, and
cache-expiry updates intact. (2) Added `SessionContextReading` + `Adapter::read_session_context_tokens`
([registry](crates/warmstart-adapters/src/registry.rs)), implemented on `OpenAiCompatible`
([codex](crates/warmstart-adapters/src/adapters/codex.rs)) to read `last_token_usage` from
`$CODEX_HOME/sessions/**/rollout-*-<vendor_session_id>.jsonl` (tail scan + full-file fallback,
skipping `info: null`). (3) Added `refresh_session_context_from_adapter` (`transcript_tailer.rs`),
called beside `poll_session` in `lifecycle.rs` on `Result` and `SessionExit` (zero adapter-name
branching). On Windows (2026-12-28): `warmstart-adapters` (50/50, clippy `-D warnings`),
`t1728_epoch_rollout` (4/4), `t1768_epoch_brief_completeness` (2/2), `wave10_transcript` (7/7),
`warmstart-daemon` clippy (0 warnings in touched files), and `docs.test.ts` (6/6) passed.

**Stop queued-landing ↔ landing flapping race (t1772)** fixes `landing_queued` tasks (e.g. a
`MergeBranch` child waiting on a running parent's pooled slot) spinning between `"queued to land"`
and `"landing"`: `auto_land.rs` drops the `nudge_scheduler()` call on `AutoLandResult::Queued`,
adds read-only `workspace_contention_reason` so `eligible_queued_landing_ids` skips contended tasks
without starving siblings (and before `LandingGuard`/`landing: true`), and makes `queue_task_inner`
idempotent when `hold_reason` is unchanged (`t1717_fixes` 5/5, `t1761` 7/7, `t1770` 3/3,
`wave8_auto_land` 14/14).

**Live landing progress & unified manual landing (t1770 ← t1754)** adds `LandingProgress` (`preparing`..`pushing`, `active_check`, `queued_check_waiters`) on `RuntimeTracker`/`task.get`, fresh on-disk config and `jj` bookmark export in `auto_land.rs`, `land_completed_task_manual` routed from `tasks_ext.rs`, and inline `Landing…` status + `landed !== false` handling in `Decide.tsx` (`t1770` 3/3, `t1764` 4/4, `t1761` 6/6, `wave8_auto_land` 14/14, `test:contract` 65/65).

**Epoch brief completeness & cold-start contract (t1768 ← t1754)** fixes gutted/truncated Epoch
briefs affecting both the UI disclosure (`epoch.rolled_over`) and the actual prompt sent to Epoch
N+1 (`runs.prompt`): (1) `warmstart-vcs` adds read-only `recent_branch_commits` (`git log
--no-merges`, newest-first). (2) `epoch.rs` replaces the blind tail `truncate_chars(..., 8_000)`
with Markdown-safe `12_000`-char budgeting (`truncate_markdown_safe`, `demote_markdown_headings`,
multi-line blockquote `format_recap_message`), adds `build_workspace_state_section` (branch,
unlanded commits, modified/untracked files, recent run notes/activity), orders messages by
`coalesce(sort_order, id)` to capture backfilled opening prompts in `## Task Objective`, excludes
undelivered triggering messages (e.g. `Resume`, `Land the work`) from `## Prior Thread Context`,
protects `## Rollout Instructions` and `## Live Orchestration Snapshot` in both daemon and
combined briefs, and writes monotonic `sort_order` on `epoch.rolled_over` rows. (3)
`prompt_dispatch.rs` extracts `build_workspace_contract_section` shared by cold starts and
`build_epoch_cold_start_prompt_for_caps` (avoiding duplicate orientation-file lines); `app.css` adds
`overflow-wrap: break-word` to `.epoch-divider-brief-body`. On Windows (2026-12-28): `warmstart-vcs`
(4 unit + 19 integration, clippy `-D warnings`), `t1728_epoch_rollout` (3/3), `t1744_debate_fixes`
(4/4), `t1768_epoch_brief_completeness` (2/2), `typecheck`, `lint`, `npm test` (1,470 passed, 1
skipped), and `test:contract` (65/65) passed.

**Hide Land during orchestration (t1767 ← t1755)** prevents accidental mid-orchestration landings
that would retire/rotate a parent branch out from under in-flight subtasks: (1) `rpc_task_get`
(`crates/warmstart-daemon/src/rpc/tasks.rs`) now exposes `subtaskBriefAlarm` (matching
`SubtaskBriefAlarmState` in `src/shared/protocol.ts`), `rpc_agent_subtask_brief_alarm` (`rpc/ops_ext.rs`)
and `check_subtask_brief_alarms` (`runtime/subtask_brief.rs`, silent `open == 0` disable) broadcast
`task.changed` for the parent, and `TaskThread.tsx` refreshes on child `task.changed` events.
(2) `isTaskOrchestrating` (`src/renderer/src/lib/finishlevel.ts`) returns true when any non-deleted
child is non-terminal or actively landing, or when `subtaskBriefAlarm.enabled` is true (never gated
on `spawn_tasks`, which stays on by default). While orchestrating, `settleControls`, desktop
`Decide.tsx`, and mobile `decisionsFor` hide **Land** and **Retry landing** while keeping **Commit**,
**Resolve & retry**, errors, and `waitingLine`; they return automatically once children settle and
the alarm disarms. On Windows (2026-12-28): `typecheck`, `lint`, `npm test` (1,469 passed, 1 skipped),
`cargo clippy -p warmstart-daemon --all-targets` (0 warnings in touched files),
`t1762_subtask_brief_wakeups` (5/5), `t1764_conversation_landing` (4/4), and `test:contract` (65/65)
all passed.

**Conversation landing, conflict reporting & error surfacing (t1764 ← t1761)** unified `task.landConversation` and `agent.land` on `land_conversation_task` (`auto_land.rs`): fresh config, `mandate`/`origin_refusal`, untracked-tolerant cleanliness, canonical `is_same_checkout`, rebase conflict reporting, structured `{ ok: false, landed: false, reason }` refusals (with `hold_reason` + `landing.failed`), no post-merge `jj new`/`jj git import`, `Decide.tsx` error surfacing (`role="alert"`), and aligned `isTrunkBlockedReason` (`cargo test --workspace` 611 passed, `t1764` 4/4, `npm test` 1,459 passed).

**Stale `jj` pooled-slot recovery (t1781)** adds `jj workspace update-stale` + single retry for pooled-slot mutating ops (`rescue_dirty`, `switch_branch`, `catch_up_empty_branch`, `detach_workspace`) in [`jj.rs`](crates/warmstart-vcs/src/jj.rs), leaving read-only queries and trunk untouched (`warmstart-vcs` 4+18, clippy `-D warnings`, `t1752` 5/5).

**Tauri/Rust seams & test coverage recovery (t1771)** fixes live regressions uncovered by reviewing
post-`620d3ebb` Tauri/Rust code paths and restores zero-token contract, E2E, L3 UI, shell, edge,
and perf coverage: (1) `controller.rs` records human prompt before no-controller/spawn refusals
(`test:daemon` green); `src-tauri` extracts `{ error: { message } }` & `{ error: "..." }`;
`scheduler_loop.rs` wires all 10 severed scheduler inputs plus pure `prepaid.rs` and live
`rate_limit_samples`; `debate.rs`/RPC/prompt dispatch fix citations, flip reports, convergence
validation, attachment/lens inheritance, parked `task.message`, `discuss` verdict retention, and
`DebateBoard` live seat refresh + singular/plural warning; `review_runner.rs` runs cross-adapter
peer reviews (Windows `.cmd` spaced-path quoting fixed). (2) Runtime wire validation caught and
fixed 10 drifts across `doctor.run` (`path`/`version`, `tailscale`), capability-driven
`worker.unattendedAuthority`, `fleet.list` (`unavailable`/`atCapacity`/`reservedSlots`),
`project.config.schema_version`, `task.estimate`/`estimatePreview`, canonical `CancelRecord`,
`question.answer` normalization, and `DaemonEvent` (`settings.changed`, `approval.ruleChanged`,
`approval.ruleRemoved`). (3) Added golden parity fixtures, `routing_e2e`/`debate_e2e`/
`runtime_lifecycle_e2e`, `rpc-contract.test.mjs`, headless-CDP `ui-l3.test.mjs`,
`rust-performance.test.mjs`, `shell_integration.rs`, upgraded `tauri-smoke.test.mjs`, recovered
8 adapter fixtures (`adapters_suite.rs`), `cost_edge_cases.rs`, `workflow_edge_cases.rs`, 4 Vitest
suites, and CI gates (`ui`, `contract`, `perf`, `WARMSTART_REQUIRE_DAEMON=1`, `coverage`). On
Windows (2026-12-28): `typecheck`, `lint`, `npm test` (136/137 files, 1,454 passed, 1 skipped),
`src-tauri` clippy `-D warnings` (0 warnings), `cargo test --workspace` (670 passed, 0 failed,
1 ignored across 94 targets), `src-tauri` with `WARMSTART_REQUIRE_DAEMON=1` (63 unit + 2
`shell_integration`), `test:rust:phase1`, `test:daemon` (57/57), `rust-rpc-coverage` (6/6),
`test:contract` (65/65, 61 RPCs + 26 WS events), `test:ui -- --require-browser` (12/12, 0 JS
errors), `test:perf` (6/6; 500t/5kq seed 27ms, p95=79ms, `/health` p95=4ms, rebuilds=1), and
`tauri-smoke` (11/11) all passed. Workspace clippy reports 0 warnings in `t1771` files (16
pre-existing warnings in untouched `warmstart-daemon` code under `rustc 1.99.1`).

**Prior milestones (t1724–t1763):** `t1763` opening `task_messages` + Migration 105 backfill; `t1762` `subtask_brief.rs` wakeups + `delegation::on_task_settled`; `t1761` `MergeBranch` + `task_split`/`delegation_status` parity; `t1753` Muse auth gate; `t1752` claim/slot settlement cleanup; `t1746` UTF-8 slicing + `TASK COMPLETE:` fallback; `t1745` `migrateVcs` slot preservation; `t1744` `runtime/debate.rs` + `PromptToolCaps`; `t1743` `workspace held` recovery; `t1741` `session.streamlog`; `t1740` unborn-HEAD `jj` workspaces; `t1736` Smart Route; `t1735` unified pickers/tokens ([UI](docs/ui.md#5-styling)); `t1734` `runtime/controller.rs`; `t1729–t1733` quota pacing, history, per-pool efforts, DPI restore; `t1728` Auto Rollout / Epochs (`500k`/`65%` cap); `t1724–t1727` Auto Model, utility tabs, themes.

## Remaining work — ordered by payoff

Each needs a real signed-in account, a macOS machine, release credentials, or a human product
judgement. Do not replace the missing evidence with a unit test.

0. **Fly fork-home for real (t903).** On Optiscaler-Client (migrated by hand): land t905 (one docs commit on `general`; the project is `commit-and-merge`, so it merges locally and pushes nothing) and confirm nothing reaches upstream; open **Propose upstream…** on it, read the preview, and confirm nothing is sent until the button (then close the PR if it was only a test). Separately, clone a throwaway public repo with the fork box ticked and confirm the real `gh repo fork` + rename leaves `origin` = fork with the trunk tracking it — L1 faked `gh` and used `insteadOf` rewrites.
0a. **Fly fork-only paths and Sync on Optiscaler (t907.2).** Set *Fork-only paths* to `AGENTS.md`, `HANDOFF.md`, `fork/**`; open Propose upstream on a task that touches one of them beside real code and read *Kept in your fork*; press Sync from upstream with the checkout on `general`. Neither the dialog nor the settings rows has been driven in the app. Still open: splitting the upstream PR base from `landing.target`, which today names both.
1. **Fly a real delegation (t704).** In a conversation, send `/delegate` for a small change and check the chip, the pieces filed with no card, the `delegation.settled` wake, the agent merging the piece branch, and `land_work` refusing before that merge. Then let an agent delegate unprompted and confirm the card. Drive the Delegate pill and the slash menu in the packaged app.
2. **Run a real trunk task beside worktree tasks.** File a trunk task that pulls `main` and resolves a conflict while a worktree task finishes under `commit-and-merge`; confirm the worktree task sits at `landing_queued` and lands by itself when the trunk frees, and drive the Flow trunk row, composer pill and Project Settings row in the packaged app. Drive the UI manually.
3. **Run one more live Plan & Split.** Exercise a `merge-branch` landing while a sibling is genuinely mid-run, and an organizer resolution turn where some pieces fail.
4. **Run a real debate and record its measurements.** Compare total tokens/cost against a strong single-agent answer; record cache reads, resolved/unresolved citations, and whether the organizer changed the operator's decision. The evidence format is in [`transient_docs/debate_mode_2026-09-12.md`](transient_docs/debate_mode_2026-09-12.md) §7.
5. **Run human-in-the-loop, `commit-and-merge`, cross-task reuse and an inherited directory grant with a real agent.** The code and L1–L3 checks exist; none has been demonstrated in flight. For the grant (t462/t470): attach a second repository to a **planner**, let it file one piece that must edit there, and watch a sandboxed codex **commit** in it — proven only by a throwaway-repo probe so far. Then, on `claude-code`, have an agent call `request_directory` for an unattached folder and confirm the restart resumes warm.
6. **Pair two real machines over Tailscale (t419).** Generate a desktop code on one, pair from the other, then drive a terminal, add a worker and file a task remotely. Confirm notifications from both computers, a revoke on the host cutting the client off, and the ±1 version warning.
7. **Post-launch, in the order the t392 debate ranked them:** a first-class OpenCode adapter (the generic declarative adapter cannot meter, gets no MCP tools and cannot reap orphans); CI watch after `gh pr create` ([`crates/warmstart-daemon/src/runtime/auto_land.rs`](crates/warmstart-daemon/src/runtime/auto_land.rs) ~l.1391); an update-available check that keeps `publish: null`; a full data-directory export (isolation roots, attachments); and a clone-per-worker or container backend, the only thing that closes both the host-authority gap and the shared common-`.git` grant. ⚠️ Not on this list: GitHub/Linear/Slack intake, agent messaging, kanban, voice, cross-machine sync.
8. **Give Antigravity a real per-worker isolation root.** It shares `~/.gemini` today; changing `HOME` must first be proven not to disturb the OS-keyring credential. See [`docs/adapters.md`](docs/adapters.md).
9. **Finish the metering and calibration measurements.** Meter PTY-hosted Codex from rollout data; compare small and large quality-review models on the same five tasks; verify the Claude credits gauge against one real invoice; decide whether preempted runs should contribute to estimates.
11. **Drive t423's live views in the packaged app, with a real run behind them.** Watch a dispatched Claude task narrate its tool calls into the thread peephole and the Session TUI; open **Open a real terminal** on it and confirm the fork holds the context while the run carries on; turn `liveNarration` to `streaming` and see whether the typing is worth ten times the stream lines. ⚠️ Drive the project tab manually.
13. **Fly `warmstart-agent` on a real agy task (t1137)**, then run the agy spike against muse and set its `agentCli` from the result (`docs/adapters.md`).

## Open questions and quiet-worker measurements

| Item | Evidence needed | Consequence |
|---|---|---|
| R1: Claude auto-mode classifier cost | Run the same shell-heavy task on a quiet subscription worker in `auto` and `default`; compare quota delta with transcript tokens. | If billed, `auto` cannot remain a free default. |
| R2: tokens per quota percent | Sample `/usage` around known transcript work for each worker/model/tokenizer. | Lets quota gates work in tokens rather than percentages. |
| R4: end-to-end compaction cost | Record a known-size compaction's transcript delta and duration. Six samples exist; `post_tokens` is still null. | Tunes the T+53-minute deadline. |
| Does a warm-up turn end a `Currently unavailable` streak? | t723: after a Muse window resets, the next sweep's log should read `warming up … (automatic)` and then `probed`/a reading; record whether the panel published (the prompt goes after an Escape that dismisses the drawn panel, t689). | The feature rests on an inference; if it is wrong each streak costs one turn and buys nothing. |
| R8: controller reply shape | Designate a controller, file a `plan`, drain once, then record whether the validator accepted an answer or used its fallback. | Proves the one M4 path L1 cannot reach. |
| Vertex/Antigravity cache price | Find a published vendor price; do not infer it experimentally. | Keeps `cache.kind: "unpriced"` honest. |
| Expected-idle estimator | Gather real queue data first. | No honest design exists without it. |
Record results, CLI versions and dates in [`docs/cost-model.md`](docs/cost-model.md), then remove the row.
