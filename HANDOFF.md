# Warmstart — Session Handoff

Warmstart now builds the Tauri desktop host, Rust daemon, native agent CLI and native MCP server.
Vite builds the desktop and phone frontends. Migration 104 upgrades version-103 databases cleanly with `workers.default_efforts_json` (after
Migration 103's `workers.quota_pacing_json` and Migration 102's `task_epochs`, `runs.epoch_id`, and
`tasks.epoch_policy_json`). Older schemas need the v0.3.18 migration step documented in
[Data model](docs/data-model.md).

**Debate arbitration, `warmstart-agent` prompts & seat position extraction (t1744 ← t1737)** fixes six
defects that prevented non-MCP debate organizers (like `t1737` on `antigravity-cli`) from
arbitrating: adds shared `crates/warmstart-daemon/src/runtime/debate.rs` as the single source of
truth for seat lookup, round-grouped substantive seat position extraction (fixing `t1738`'s short
`task_complete` summary overwriting the 25 KB critique and `task.debateState` inflating 1 round to
2), markdown-tolerant `stated_confidence`, `DEBATE ROUND CONTINUE:` / `DEBATE ROUND CONVERGED:`
parsing, and unified `apply_debate_continue` / `apply_debate_converge` (requiring non-empty
`dissent`, closing the organizer run as `blocked`, and releasing trunk leases without killing HTTP
callers); adds capability-driven `PromptToolCaps` (`mcp`, `agent_cli`) to `build_task_prompt_for_caps`
and `build_epoch_cold_start_prompt_for_caps`, including `warmstart-agent debate_round` + terminal
fallback and preserving `## Debate Arbitration` / `## Debate Verdict` across warm resumes; wires
terminal debate fallback in `turn_handler.rs` for both `StreamPrompts::Conversation` and `Once`
while closing sessions cleanly on `run.ended_at.is_some()` for `blocked` / `awaiting_human` /
`paused_user`; grants debate parents the standard root mandate (`spawn_tasks`, `maxChildren >= 5`);
and transitions `discuss` verdicts cleanly to `conversation` (`ready` with follow-up text, else
`paused_user`). On Windows (2026-12-28): `typecheck`, `lint`, `npm test` (1,440 passed, 1 skipped),
and `cargo test --workspace` (542 passed, 1 ignored across 79 targets, including
`t1744_debate_fixes` 4/4, `t1740_debate_routing` 4/4, and `wave6_ops` 6/6) all passed.

**Workspace-held deadlock & recovery (t1743)** fixes permanent `workspace held` stalls when a
pool slot directory is left unregistered or corrupted (e.g., half-removed Git worktree missing
`.git` after an ACL-restricted leftover directory): `VcsBackend` adds `is_valid_workspace` and
`prune_stale_workspace` (`GitBackend` checks `.git` and runs `git worktree prune`; `JjBackend`
checks `.jj` and runs `jj workspace forget`), `WorktreePool` adds `slot_index`, validates
membership with `is_valid_workspace`, recovers empty unregistered dirs, and skips non-empty
unregistered or corrupted `wsN` slots (never deleting them) up to `size + 32`. Dispatch parses
real `wsN` indices, prefers free slots already holding the task branch, and falls back across
free slots on non-branch-contention `prepare` errors. `ensure_workspace_pool`,
`update_workspace_resource`, `project.poolStorage`, and `project.pruneWorktrees` track active
registered slots so shifted slots (e.g., `ws2`/`ws3`) are never pruned as `extraMembers`, and
`task.setWorkspaceMode` clears `workspace held:` holds and nudges the scheduler. `QuotaDecide`
and `Tasks` now show **Retry now**, **Run in trunk** (when eligible), and **Stop** for workspace
holds without agent-reassignment prose.
**Session TUI stream rendering (t1741)** fixes `Cannot read properties of undefined (reading 'seq')`
in `SessionStream`: `crates/warmstart-runner/src/streamlog.rs` now formats decoded `StreamEvent`s
into bounded wire `SessionStreamLine` records (`STREAM_LOG_LINES = 500`) with monotonic `seq` and
post-exit retention; `RunnerEvent::SessionStream` is renamed to `"session.stream.raw"` for internal
consumers while `RunnerEvent::SessionStreamLine` broadcasts `{ type: "session.stream", sessionId,
line }` over `/events`; `session.streamlog` serves the matching structured buffer (returning `[]`
for unknown sessions); and `streamview.ts` / `SessionStream.tsx` validate incoming lines and merge
backfill without dropping live events. On Windows (2026-12-28): `typecheck`, `lint`, `npm test`
(1,438 passed, 1 skipped), `npm run build`, and `cargo test --workspace` (529 passed across 78
binaries, including `streamlog::tests::*`, `runner_integration`, and `t1741_session_stream`) all
passed.

**Debate start & unborn-HEAD `jj` workspaces (t1740)** fixes LoomFS debate tasks failing with
`HEAD does not resolve to a commit` on colocated `jj` repos whose files live in `@` before the first
Git commit: `VcsBackend::resolve_revision` now lets `JjBackend` fall back from unborn `HEAD`/`@` to
the snapshotted `@` commit object (verified in Git, guarding `root()` all-zero SHAs), and
`WorktreePool` delegates base resolution through the backend. Plain unborn Git repos keep the
worktree invariant with an actionable hold suggesting an initial commit or `trunk` mode. Also
reuses `project_pool_dir` in dispatch, materializes `jj` pools in `ensure_workspace_pool`, updates
`build_task_prompt` for `report-only` seats and debate arbitration/verdict turns, fixes
`agent.debateRound` (`rounds` cap, `roster_len` slicing, 1-based `seat` brief matching, and
`exchange: "full"` peer positions), persists `debate_json["verdict"]` in `question.answer`, and
keeps `kind: "debate"` organizers from scoring `Low` in `complexity.rs`. Also serializes
per-project `WorktreePool::ensure` calls and scheduler ticks in `RuntimeTracker` so concurrent
dispatches or `project.setPolicy` cannot race inside `jj workspace add` / `git worktree add`.

**Smart Route (t1736)** adds an opt-in (`smartRouteEnabled`, default `false`) two-stage routing
layer with zero schema migration: before a task's first dispatch with `modelPolicy: 'smart'`, the
tool-less Judgment & summary model receives editable per-tier and general rules
(`smartRoutePolicy`), task kind/attachments, and a catalog-filtered live per-tier bucket/pace
snapshot, then returns a closed-set `{ tier, featureTags, delegationTiers, why, summary? }`
verdict while the zero-token scheduler still selects the exact `(worker, model, effort)`.
Includes immediate `controller_notify` wakeup, separate `60/hr` cap and `45s` timeout, zero-token
`complexity.rs` fallback, soft `[tier:low]` delegation prompt hints on `Med`/`High` tasks,
**Smart Route** rules UI in Settings → Auto model, `WorkerModelPicker` / Reassign (with
**Re-route (Smart)** dirty tracking) / mobile New integration, and `smart_route` rows in the
Controller ledger. On Windows (2026-12-28): `typecheck`, `lint`, `npm run build`, Vitest
(1,433 passed, 1 skipped), `cargo test --workspace` (516 passed across 76 binaries, including
`t1736_smart_route`), `npm run build:rust`, and `rust-rpc-coverage` (6/6, 191 RPCs) all passed;
`npm run test:daemon` stopped at a pre-existing t1734 `send_chat` assertion (`chat.history` expects
a `human` row when no controller is available, untouched by t1736).

**Assignment and visual refresh (t1735)** brings worker, model and effort into one panel on
desktop and phone, including the thread ledger, next reply, quota handoff and debate seats.
Plan executors keep a multi-worker allowlist and per-account overrides in one panel. The sidebar
theme switcher uses icons with accessible names. Shared tokens now give tabs, task tables,
navigation, cards and forms clearer hierarchy and focus states. The design references are in
[UI](docs/ui.md#5-styling). On Windows (2026-12-28), lint and both frontend builds passed, Vitest
passed 1,430 checks (1 skipped), and the Tauri package passed all 8 headless smoke checks.
Chromium 159 with fixture RPCs exercised filing at 1360×900, executor overrides, debate seats,
the thread ledger, theme switching, and touch filing and reassignment at 390×844.

**Controller judgment loop & shared Judgment/summary picker (t1734)** restored the controller
runtime deleted with the TS daemon (`620d3ebb`): `crates/warmstart-daemon/src/runtime/controller.rs`
now runs the 30-second background `ControllerLoop` (one consult in flight, 20/hr cap, soonest
deadline first, TTL fallbacks, tool-less `agent_url: None` stream sessions using
`read_only_permission_mode`), closed-set JSON validators (`decompose`, `triage`, `gate`, `route`,
`title`), `summariseTitles` sweep, `request_pull_request_summary`, real `controller.drain` (via
`dispatch_rpc_async`), and warm `chat.send` streaming `chat.message` events (`{ message }`).
`controller.report` now publishes each eligible worker's resolved `judgmentModel`/`Effort` and
`summarisingModel`/`Effort`, `ModelTable.tsx` restores a single shared **Judgment & summary**
`ModelEffortPicker` writing both fields together (no DB migration), and `Controller.tsx` shows the
resolved model in **Who can be asked**.

**Fleet settings epoch layout (t1733)** moved `Epoch brief generation`, `Roll out after vendor
auto-compact`, and `Default epoch rollout instructions` out of the `Auto rollout (Epochs)`
`SettingRow` children (`.setting-row-extra`, capped at `360px` for compact sliders) so they render
as full-width flat siblings in `.setting-list` matching every other row, with a scoped top border
and padding on `.setting-list > .epoch-settings-instructions`. Added `FleetSettings.test.tsx` to
guard against nested `.setting-row` elements and `.epoch-settings-instructions` inside
`.setting-row-extra`. On Windows (2026-12-28), `npm run typecheck`, `npm run lint`, and `npm test`
(1,428 passed, 1 skipped) passed.

**Per-pool default efforts (t1732)** now persist independently in `workers.default_efforts_json`
(matching `default_models_json`) across DB, `worker.create`/`worker.update`, `resolve_model_choice`
(Rust & TS), `scheduler_loop`, `modeltable.ts`, and `ModelTable.tsx`. Changing one quota pool's
effort (e.g. Gemini `med → high`) no longer leaks onto another pool (e.g. Claude/GPT `Opus 5.5`),
and legacy scalar `defaultEffort` values only apply to the matching `defaultModel` pool.

**Window bounds restore (t1731)** now restores persisted `window-state.json` bounds synchronously
across mixed-DPI monitors via `windowstate::restore_window_bounds` and Win32 `SetWindowPos` (no
`SWP_ASYNCWINDOWPOS`), preventing `WM_DPICHANGED` from rescaling the window on restart and keeping
`rcNormalPosition` accurate when restoring maximized windows. On Windows 11 (2026-12-28),
`cargo test --manifest-path src-tauri/Cargo.toml` passed 62 checks (including 6 new cross-DPI /
maximized / retry / drift tests), and a live 6-case probe across 150% primary and 100% secondary
monitors restored every window pixel-for-pixel.

**Conversation history (t1730)** now returns work sessions and their run timelines through
`conversation.list`, fixing the render crash in both History and the project Conversations tab.
On Windows (2026-12-28), `npm test` passed 1,422 checks with 1 skipped, and
`cargo test -p warmstart-daemon --test wave6_ops --test wave12_tauri_routing_bugs` passed 9 checks.

**Aggressive Early Quota Pacing (t1729)** is now implemented across Rust, SQLite, and React:
per-worker `quotaPacing` (`steady` default / `NULL`, `front_loaded` `α = 0.50` `√t`, `aggressive`
`α = 0.35`) applies concave `targetPct = 100 × (elapsedPct / 100)^α` to long windows (`≥ 24h`)
only (`5h` strictly linear) in shared `quotapace.rs` / `quotapace.ts` locked by golden fixtures;
raises `quotaRisk`'s soft floor on front-loaded long windows to `min(85%, max(50%, targetPct))`
without changing hard `92%` / `97%` gates or mid-run preemption; adds `quota.resetSummary`
(90-day early vs scheduled resets from `quota_samples`, excluding 0% sliding clocks, glitches, and
large gaps); moves desktop/mobile pace ticks to `targetPct` with `early target` tooltips; and adds
the **Quota pacing** selector + observed reset summary to Settings → Workers.

**Auto Rollout / Epochs (t1728)** covers same-epoch resume, `epoch.rs` three-tier policy resolution
(`500k` / `65%` cap, enabled by default for `conversation` tasks), zero-token Live Orchestration
Snapshot, hybrid warm graceful wrap-up, capability-driven `autocompactCeiling` flags, and UI
controls. Earlier highlights: Auto Model tier/availability filtering (t1726–t1727), unified tabbed
sidebar utility pages (t1724), and two-tone Light/Dark/System theme switcher (t1725). On Windows 11
(2026-12-28, t1729), `npm run typecheck`, `npm run lint`, `npm test` (1,422 passed, 1 skipped),
`npm run build`, `cargo test --workspace` (including `golden_quotapace`,
`migration_103_worker_quota_pacing_is_replay_safe`, `scoring` & `scheduler_engine` front-loaded
tests, and `t1729_quota_pacing` 3/3), `npm run build:rust`, `node test/rust-rpc-coverage.test.mjs`
(191 RPCs), `cargo test --manifest-path src-tauri/Cargo.toml` (56 passed), and `npm run test:daemon`
(57 checks) all passed.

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
