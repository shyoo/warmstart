# Warmstart — Session Handoff

Warmstart now builds the Tauri desktop host, Rust daemon, native agent CLI and native MCP server.
Vite builds the desktop and phone frontends. Migration 105 normalizes legacy `task_messages.role = 'user'`
to `'human'` and backfills missing opening prompts at `sort_order = 0` (after Migration 104's
`workers.default_efforts_json`, Migration 103's `workers.quota_pacing_json`, and Migration 102's
`task_epochs`, `runs.epoch_id`, and `tasks.epoch_policy_json`). Older schemas need the v0.3.18
migration step documented in [Data model](docs/data-model.md).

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

**Conversation landing, conflict reporting & error surfacing (t1764 ← t1761)** fixes why clicking
**Land** on `t1761` appeared to do nothing with no action item: (1) `rpc_task_land_conversation`
(`crates/warmstart-daemon/src/rpc/tasks.rs`) bypassed the landing pipeline and returned JSON-RPC
`Err(...)` without setting `hold_reason` or appending `landing.failed`, ran `jj bookmark set`
(failing when `main` had moved) and `jj new main` (detaching Git `HEAD`, causing `t1762`'s
`detached HEAD` hold), and `agent.land` rejected canonical policies (`inherit`, `commit-and-merge`,
`commit-and-verify`, `commit-and-push`). Both now share `land_conversation_task`
(`crates/warmstart-daemon/src/runtime/auto_land.rs`): fresh on-disk checks/config, `mandate` and
`origin_refusal` gates, untracked-tolerant worktree cleanliness (`docs/landing.md` §1), canonical
`is_same_checkout` matching for Windows 8.3 paths, rebase with `collect_conflicted_files` +
`format_conflict_reason` before `--abort`, `branch_unit` advancement preserving untracked files,
`task_commits`/`landing.landed` recording, structured `{ ok: false, landed: false, reason }`
refusals (with `hold_reason` + `landing.failed` on `task.landConversation` so **Resolve & retry**
appears), and no post-merge `jj new`/`jj git import` on `root`. (2) `Decide.tsx` (`runSettleAction`)
no longer swallows rejected RPC promises or `{ landed: false }` / `{ started: false }` responses,
clears errors on task switch, and marks alerts `role="alert"`. (3) Aligned `isTrunkBlockedReason`
(`src/shared/tasks.ts`, `rpc/tasks_ext.rs`) to match Rust trunk-blocked phrasings and switched
`resolve_trunk_cause_inner`'s `jj` hint from `jj new` to `git switch`. On Windows (2026-12-28):
`typecheck`, `lint`, `npm test` (1,459 passed, 1 skipped), `cargo clippy -p warmstart-daemon --all-targets`
(0 new warnings), and `cargo test --workspace` (611 passed, 1 ignored across 91 targets, including
`t1764_conversation_landing` 4/4) all passed.

**Stale `jj` pooled-slot recovery (t1781)** fixes `awardtracker` `t1779`'s `workspace held` stall
(`could not prepare workspace slot ws4: jj log @ failed ... The working copy is stale`): when another
workspace or `auto_land.rs::best_effort_sync_jj_bookmark` (`jj git import`) rewrites a commit that
an idle `jj` slot's `@` pointed to, Jujutsu marks that slot's working copy stale. `JjBackend`
([`crates/warmstart-vcs/src/jj.rs`](crates/warmstart-vcs/src/jj.rs)) now runs `jj workspace update-stale`
and retries once for pooled-slot mutating operations (`rescue_dirty`, `switch_branch`,
`catch_up_empty_branch`, `detach_workspace`), leaving read-only queries and trunk untouched; `jj`
0.46 snapshots uncommitted edits onto the prior commit before updating `@`. On Windows (2026-12-28):
`cargo test -p warmstart-vcs` (4 unit + 18 integration, including
`jj_recovers_stale_pooled_slot_on_prepare_and_park`), `cargo clippy -p warmstart-vcs --all-targets
-- -D warnings`, `cargo test -p warmstart-daemon --test t1752_workspace_held_and_summary` (5/5), and
`test/tooling/docs.test.ts` (6/6) all passed.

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

**Opening prompt persistence & Migration 105 backfill (t1763 ← t1754)** fixes missing opening
regression where tasks filed without a separate `prompt` field or attachments (e.g. `t1747`, `t1753`,
`t1754`, `t1755`) omitted their opening `task_messages` row, leaving the Thread header blank and
pushing Run #1's prompt chip into the live bubble: (1) `rpc_task_create` (`task.create`/`task.plan`),
`rpc_task_debate` (parent with `attachmentIds` binding + seat tasks), `rpc_agent_create_task`, and
controller `decompose` children now unconditionally record an opening message and advance the
peephole anchor; `rpc_looseend_reclaim` / `rpc_looseend_delegate_all` now write `role = "human"`
instead of `"user"`; `rpc_task_update` supports editing the opening prompt via `prompt` while keeping
title-only renames untouched. (2) Replay-safe Migration 105 (`crates/warmstart-db/src/migrations.rs`)
normalizes `role = 'user'` to `'human'` and backfills missing opening prompts at `sort_order = 0`
(`ts = created_at`, `delivered_at = created_at` for tasks with runs or terminal status so active
conversations never re-deliver the prompt on resume). On Windows (2026-12-28): `typecheck`, `lint`,
`npm test` (1,440 passed, 1 skipped), `cargo clippy --workspace --all-targets` (0 new warnings), and
`cargo test --workspace` (575 passed, 1 ignored across 84 targets, including
`migration_105_backfill_opening_prompts_is_replay_safe` and `t1763_opening_prompt` 3/3) all passed.

**Subtask brief alarms & completion wakeups (t1762 ← t1755/t1760)** fixes why `loomfs` `t1755` was
never woken after its aggregate child `t1760` completed and landed despite an armed
`subtask_brief_alarm` (`enabled: 1`, `interval_minutes: 15`, `early_on_settle: 1`):
(1) Ported `subtaskbrief.ts` to [`crates/warmstart-daemon/src/runtime/subtask_brief.rs`](crates/warmstart-daemon/src/runtime/subtask_brief.rs)
with `get_subtask_brief_alarm`, `set_subtask_brief_alarm` (preserving existing fields and reported
settled IDs on partial updates), `build_subtask_brief`, `on_subtask_settled_for_brief` (CAS guards,
auto-disable on final settle, `delegation_of_child` deferral so `delegation.settled` never double
wakes, `paused_user` invariant), and `check_subtask_brief_alarms` (zero-token periodic sweep plus
recovery for already-settled unreported children like live `t1755`), wired into `scheduler_loop.rs`
and `rpc/ops_ext.rs`. (2) Unified `delegation::on_task_settled` and
`wake_parent_for_delegation_message` across all settlement sites (adding missing hooks in
`task.resolve`, debate verdict `complete`, `settle_leave_branch_queued_task`, and controller
`GateVerdict::Reject`) with live steerable stdin delivery, open-question and unmet-prerequisite
guards, `close_ended_sessions_for_task`, and `not_before` clearing. (3) Added `delegation.brief` to
`is_delegation_event` and stamped `delivered_at` on `delegation.*` system rows in
`prompt_dispatch.rs`; requeued parents in `turn_handler.rs` when a delegation/brief wake arrived
mid-turn without live delivery. On Windows (2026-12-28): `typecheck`, `lint`, `npm test` (1,440
passed, 1 skipped), `cargo clippy --workspace --all-targets` (0 new warnings), and
`cargo test --workspace` (571 passed, 1 ignored across 83 targets, including
`t1762_subtask_brief_wakeups` 5/5) all passed.

**Aggregate/delegation landing & delegation RPC/prompt parity (t1761 ← t1757/t1760)** fixes why
`awardtracker` `t1757` (and `t1756`/`t1758`/`t1759`) stopped at `origin_refusal` instead of merging
into `t1747`'s branch, why `loomfs` `t1760` demanded the trunk checkout sit on `t1755`'s branch, and
why `t1747`/`t1755` fell back from `warmstart-agent task_split` to `task_create --aggregate`:
(1) Added `LandingStrategy::MergeBranch` (`crates/warmstart-workflow/src/landing.rs`,
`crates/warmstart-daemon/src/runtime/auto_land.rs`, `rpc/tasks_ext.rs`): non-trunk aggregation/split
targets now use trunk-free compare-and-swap `git update-ref` (auto-parking idle pooled slots holding
the target, queueing when busy/leased, syncing colocated `jj` via best-effort `jj git import`, and
never calling `origin_refusal`). Parent-aggregation children with `finish_policy: "inherit"` on
`pull-request` projects now resolve to `MergeBranch` while standalone tasks keep `origin_refusal`.
(2) Fixed delegation end-to-end: `warmstart-workflow/src/split.rs` accepts `spawn_tasks`, flexible
tier/model mandate formats, worker labels, `summary`, and `modelTags` (writing scheduler-matching
`workerId`/`adapterId`/`modelTags` constraints and `delegation.filed` notes); `/agent` routes through
`AgentAuthHandler::handle_agent_rpc_async` so `agent.split` awaits approvals instead of failing sync;
`agent.delegationStatus` returns `enabled`/`token`/`tiers`/`allowedTiers`/`allowedModels`/`reply`;
`agent.split` defaults `delegation` on `work`/`conversation` tasks, supports both wire shapes, and
auto-approves valid tokens or `/delegate`; `task.create`/`task.update` handle `delegationPolicy`
(`delegation.toggled`); `task.message` records `command.delegate`; and `runtime/delegation.rs` fires
single-shot `delegation.settled` parent wakeups across `auto_land`, `agent.complete`, `turn_handler`,
`task.land`, `task.update`, and `task.cancel`.
(3) Updated `prompt_dispatch.rs` to emit capability-driven `delegation_status` → `task_split`
guidance (preferring `task_split` over `task_create --aggregate`), wrap `command.delegate`, list
missing `warmstart-agent` tools, and deliver `delegation.settled`/`delegation.toggled` events. On
Windows (2026-12-28): `typecheck`, `lint`, `npm test` (1,440 passed, 1 skipped), `cargo clippy
--workspace --all-targets` (0 new warnings), and `cargo test --workspace` (565 passed, 1 ignored
across 82 targets, including `t1761_delegation_and_aggregate_landing` 6/6) all passed.
**Prior milestones (t1724–t1753):** `t1753` gated Muse quota screen probes on nonempty
`config/muse/auth.json` and kept debate-fixture synthetic workers disabled; `t1752` released claims,
closed ended `Conversation` sessions, and pruned ghost slots on settlement while keeping pre-tool
`replies` and `handoff_note`; `t1746` fixed UTF-8 panic slicing in `debate.rs`/`muse.rs` and
markdown-tolerant `TASK COMPLETE:` fallback; `t1745` made `project.migrateVcs` preserve broken pool
slots; `t1744` added shared `runtime/debate.rs`, `PromptToolCaps`, and `discuss` → `conversation`;
`t1743` fixed `workspace held` stalls (`is_valid_workspace`, slot recovery); `t1741` added bounded
`session.stream` / `session.streamlog`; `t1740` fixed unborn-HEAD `jj` workspaces and debate
serialization; `t1736` added opt-in Smart Route; `t1735` unified model/effort pickers and tokens
([UI](docs/ui.md#5-styling)); `t1734` restored `runtime/controller.rs`; `t1729–t1733` added quota
pacing, conversation history, per-pool default efforts, and mixed-DPI window restore; `t1728` added
Auto Rollout / Epochs (`500k`/`65%` cap); `t1724–t1727` covered Auto Model filtering, tabbed utility
pages, and theme switching.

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
