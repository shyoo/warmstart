# Warmstart — Session Handoff

Warmstart now builds the Tauri desktop host, Rust daemon, native agent CLI and native MCP server.
Vite builds the desktop and phone frontends. Migration 104 upgrades version-103 databases cleanly with `workers.default_efforts_json` (after
Migration 103's `workers.quota_pacing_json` and Migration 102's `task_epochs`, `runs.epoch_id`, and
`tasks.epoch_policy_json`). Older schemas need the v0.3.18 migration step documented in
[Data model](docs/data-model.md).

**Muse browser sign-in (t1753).** Firefox's Meta visits on 2026-12-28 coincided with Muse quota
PTYs in the t1744/t1746 integration test profiles. The desktop Muse worker was disabled and its
latest recorded session was from 2026-10-07. Screen probes now check local prerequisites before
launch; Muse needs a nonempty `config/muse/auth.json`. The debate fixtures keep synthetic workers
disabled when injecting runner events. On Windows (2026-12-28), the quota suite passed 8 tests
(1 ignored), the debate suites passed 10, and the release smoke test passed all 8 checks. The new
quota regression failed with the guard removed and passed after it was restored. The daemon L2
suite still fails its controller chat-history assertion on both installed `c054036d` and this build.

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
**Workspace-held self-deadlock & summary-vs-narration rendering (t1752 ← t1747)** fixes both
defects observed on `awardtracker` `t1747`: (1) `settle_conversation_stream_result` gated claim
release and `close_session` on 6 resting statuses, leaving an ended run's `Conversation` session
holding `ws2` indefinitely when the operator replied quickly (`ready`) or `agent.complete` entered
`landing_queued`, causing `workspace held: ... ws3: <branch> is already held by ws2`. Ended-run
`result` settlement now always releases claims, closes the session, and nudges the scheduler (only
releasing trunk leases when no other open run or active landing exists). `requeue_resting_for_message`,
`task.resume`, `question.answer`, and `task.setWorkspaceMode` call `close_ended_sessions_for_task`;
`handle_session_exit` nudges the scheduler when freeing claims; and `claim_worktree_workspace_with_guard`
checks branch holders before trying other slots (pruning invalid ghost entries, closing ended own
sessions with a clear wait reason, naming active holders accurately, and safely `park()`ing free
out-of-pool slots via `WorktreePool::park`). (2) Closing markdown replies arriving after `await_human`
or `task_complete` appended to `task_messages` without broadcasting `task.changed`, `consume_run_activity`
wiped pre-tool `peephole.replies`, `runs.activity_json` duplicated trailing closing-reply lines,
`rpc_agent_await_human` ignored `--state`, and `AgyDecoder` emitted `thought_delta`/`thought` as
`AssistantText`. `AgyDecoder` now emits `StreamEvent::Thinking`, `PeepholeBuffer` tags
`note_assistant_activity` lines and keeps `replies` until `forget_reply`, `turn_handler.rs` promotes
substantive pre-tool reports (not brief transition narration), strips trailing reply lines from
`runs.activity_json`, and broadcasts `task.changed` on closing-reply appends, and `agent.awaitHuman`
persists `handoff_note` and returns reply guidance. On Windows (2026-12-28): `typecheck`, `lint`,
`npm test` (1,440 passed, 1 skipped), `cargo clippy --workspace --all-targets` (0 new warnings), and
`cargo test --workspace` (559 passed, 1 ignored across 81 targets, including
`t1752_workspace_held_and_summary` 5/5) all passed.

**Debate seat stall panic & terminal completion fallback (t1746 ← t1737/t1738/t1739)** fixes both
Round 2 failures in LoomFS debate `t1737`: (1) `t1738` (`antigravity-cli`) had finished its 23 KB
rebuttal, then panicked in `debate.rs` byte-index slicing (`split_at` / `[..4]` / `[..14]` / `[..15]`)
inside a 3-byte UTF-8 en-dash when `prose_for_reply` called `parse_debate_round_terminal` on a
non-arbitrating seat task; `lifecycle.rs` caught the panic, discarded the whole `TurnTracker` via
`std::mem::take`, and logged nothing to `orchestratord-YYYY-MM-DD.log`, leaving `agy` idle until the
stall watchdog closed it and lost the reply. `debate.rs` now uses UTF-8-safe `.get(..n)` checks (as
does `muse.rs`), `prose_for_reply` only parses debate terminal blocks for arbitrating organizers,
`lifecycle.rs` keeps `TurnTracker` behind `Arc<Mutex<_>>` and writes panic/lag details to the daily
daemon log, and `turn_handler.rs` accumulates delta fragments and reads `peephole.closing_reply`
before `consume_run_activity_json`. (2) `t1739` (`openai-compatible`, `StreamPrompts::Once`,
`mcp: true`) ended with `**TASK COMPLETE:** ...` and was parked as missing `task_complete` because
terminal contract settlement only ran on `mcp: false` `Conversation` streams and required strict
plain-text prefixes. `turn_handler.rs` now uses markdown-tolerant, fence-safe end-of-reply contract
parsing (`TASK COMPLETE:` / `NEEDS DECISION:`) unified across both `Conversation` and `Once`
streams and `mcp: true`/`false` adapters (broadcasting unblocked dependents and nudging the
scheduler). `debate.rs` strips trailing `TASK COMPLETE:` trailers from peer positions and appends a
completion reminder to Round 2+ briefs; `prompt_dispatch.rs` clarifies report-only completion; and
`threadbubble.ts` deduplicates markdown-formatted contract echoes. On Windows (2026-12-28):
`typecheck`, `lint`, `npm test` (1,440 passed, 1 skipped), `cargo clippy --workspace --all-targets`
(0 new warnings), and `cargo test --workspace` (551 passed, 1 ignored across 80 targets, including
`t1746_debate_continuity` 6/6, `t1744_debate_fixes` 4/4, `wave13_tauri_runtime_parity` 5/5,
`wave8_turn_end` 6/6, `t1718_await_human_dependencies` 5/5, and `warmstart-daemon --lib` 75/75) all
passed.

**VCS migration skips broken pool slots (t1745)** fixes `project.migrateVcs` failing on repos like
`awardtracker` where an unregistered non-empty `ws1` (ACL-denied `.pytest-tmp*`) had already caused
t1743 to shift the pool to `[ws2, ws3]`. In `crates/warmstart-daemon/src/rpc/projects.rs`, both
`git -> jj` and `jj -> git` now acquire the per-project pool lock, sort `collect_pool_slots`
numerically, check cleanliness via `is_valid_workspace` (plus any valid `.jj` slot when `.jj`
exists), preserve unregistered non-empty slot directories with a warning while forgetting stale
registrations, rebuild through `WorktreePool::ensure`, persist the actual returned slot list in
`resources.members_json`, prune dangling worktrees on rollback, and record `rolled_back` in
`vcs_migrations` on rebuild failure (`git -> jj` also rolls back `.jj`). `WorktreePool::ensure` now
uses an explicit `match fs::read_dir` so unreadable directories are never treated as empty. On
Windows (2026-12-28): `warmstart-vcs` (3+17), `t1699_vcs_migration` (5/5, adding bidirectional
skipped-slot and pool-rebuild rollback tests), `wave4_integration` (3/3), `wave8_dispatch` (6/6),
and `cargo test --workspace` (544 passed, 1 ignored across 79 targets) all passed.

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
pool slot is unregistered or corrupted (`VcsBackend::is_valid_workspace` / `prune_stale_workspace`,
`WorktreePool::slot_index` skipping bad `wsN` slots up to `size + 32`, dispatch preference for the
branch's free slot, active-slot tracking in pool pruning, and **Retry now** / **Run in trunk** /
**Stop** UI actions). **Session TUI stream rendering (t1741)** fixes `seq` crashes by formatting
`StreamEvent`s into bounded `SessionStreamLine` records (`STREAM_LOG_LINES = 500`) broadcast as
`"session.stream"` and served by `session.streamlog`.

**Debate start & unborn-HEAD `jj` workspaces (t1740)** lets `JjBackend::resolve_revision` fall
back from unborn `HEAD`/`@` to the snapshotted `@` commit object (keeping plain unborn Git repos
guarded), serializes per-project `WorktreePool::ensure` and scheduler ticks in `RuntimeTracker`,
and fixes `agent.debateRound`, `question.answer` verdict persistence, and `kind: "debate"` routing.

**Smart Route (t1736)** adds an opt-in (`smartRouteEnabled`, default `false`) two-stage routing
layer with zero schema migration: before first dispatch with `modelPolicy: 'smart'`, the tool-less
Judgment & summary model picks `{ tier, featureTags, delegationTiers, why, summary? }` while the
zero-token scheduler chooses `(worker, model, effort)`, with `controller_notify` wakeup, `60/hr` cap,
`45s` timeout, `complexity.rs` fallback, `[tier:low]` delegation hints, and Smart Route UI/ledger.
**Assignment & visual refresh (t1735)** unifies worker/model/effort pickers across desktop and
phone with updated theme switcher and design tokens ([UI](docs/ui.md#5-styling)). **Controller loop
(t1734)** restored `crates/warmstart-daemon/src/runtime/controller.rs` (30s `ControllerLoop`, 20/hr
cap, closed-set JSON validators, `controller.drain`, warm `chat.send`, and shared Judgment &
summary `ModelEffortPicker` in `ModelTable.tsx`).

**Fleet settings epoch layout (t1733)** moved epoch brief/auto-compact/instructions rows out of
`.setting-row-extra` into flat full-width `.setting-list` siblings, guarded by
`FleetSettings.test.tsx`. **Conversation history (t1730)** restored `conversation.list` work
sessions and run timelines. **Per-pool default efforts (t1732)** persist independently in
`workers.default_efforts_json` across DB, RPC, scheduler, and `ModelTable.tsx`. **Window bounds
restore (t1731)** restores `window-state.json` synchronously across mixed-DPI monitors via Win32
`SetWindowPos`. **Aggressive Early Quota Pacing (t1729)** adds per-worker `quotaPacing`
(`steady`/`front_loaded`/`aggressive`) on long windows (`≥ 24h`) in `quotapace.rs`/`quotapace.ts`,
`quota.resetSummary`, and pace ticks/UI. **Auto Rollout / Epochs (t1728)** covers same-epoch
resume, `epoch.rs` policy resolution (`500k`/`65%` cap), Live Orchestration Snapshot, hybrid
wrap-up, and `autocompactCeiling` flags. Earlier highlights: Auto Model tier/availability filtering
(t1726–t1727), unified tabbed utility pages (t1724), and Light/Dark/System theme switcher (t1725).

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
