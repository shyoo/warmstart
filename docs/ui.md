# The renderer

Settings → Auto model shows each model/effort pair as a wrapping, full-text pill without
parentheses, with a visible × button to remove it from that tier. The **+ Add model** pill opens
the shared model/effort menu; choosing an effort (or an effortless model) saves the pair, and Escape or an outside click dismisses it. Above the tier cards, **Smart Route** exposes the opt-in enable switch with live Judgment model readiness, quota pressure behavior (`Rule-guided` / `Availability-first` / `Strict capability`), fallback & default delegation tier selects, separate hourly cap/timeout inputs, editable general rules, **Reset to defaults**, and a per-tier **When to route here** rule field on every tier card. When enabled, `WorkerModelPicker` in New Task, mobile New, and Thread/Reassign offers **Smart Route** (or **Re-route (Smart)**) under `Auto worker`, the thread ledger displays the decision rationale, and the Controller ledger shows `Smart route` consult rows with tier, feature tags, delegation guidance, and hourly cap usage.

React 19 under `src/renderer`. What it may and may not do, how it is routed, and where its
conventions live.

> **Audience:** anyone changing a screen.
> **Authority for:** routes, the component map, styling tokens and renderer-side state.
> ⚠️ Read [`testing.md`](testing.md) § *A suite that never reaches your change* before trusting a
> unit tests on anything under a project tab.

---

Settings → Workers exposes **Custom subscription pricing (experimental)** in each account row.
A plan label and positive monthly USD amount apply to future runs and prepaid routing; clearing it
restores automatic plan resolution. The provider's identity and quota readings remain visible.
Each row also exposes a **Quota pacing** selector (`Steady` default, `Front-loaded` `√t`,
`Aggressive` `t^0.35`, applied to long windows `≥ 24h` while `5h` stays linear) beside a read-only
90-day observed early-reset summary from `quota.resetSummary`. `FleetStrip` and mobile `Quota`
draw the vertical pace tick at `targetPct` and show both `early target` and `elapsed` in hover
tooltips when non-linear.

### Epochs & context policy (t1728)

- **Thread divider (`epoch.rolled_over`):** renders a horizontal `.epoch-divider` separator with the
  rollover summary pill, timestamp, and an expandable **Epoch brief** disclosure rendered via the
  closed `Markdown` subset (never raw HTML).
- **Task ledger:** when a task uses the `epoch` strategy, the `context` row displays an inline
  `.epoch-meter` gauge against `effectiveThresholdTokens` (stating honestly when `contextWindow` is
  `null`). The `epoch` row displays `Epoch N` and a content-sized **New epoch…** button that opens
  the in-app `EpochRolloutModal` (hybrid / daemon snapshot / custom brief, disabled while running).
  The `context policy` picker unifies `epoch` / `compact` / `off` with an inline **Configure…**
  disclosure for per-task threshold, `%` cap, vendor-compact trigger, brief mode, and instructions.
- **Timeline (`RunRow`):** shows `epoch: Epoch N` for runs linked to a `task_epochs` row.
- **Settings:** Fleet settings (`FleetSettings.tsx`) and Project settings (`ProjectSettings.tsx`,
  written under `session.epoch` in `project.json`) expose rollout mode, token/`%` thresholds, brief
  generation mode, vendor auto-compact rollout toggle, and default rollout instructions.

## 1. What the renderer is allowed to be

The shell shares one task snapshot with Attention and patches task/resource event rows. Project
membership/order is reconciled separately; run traffic does not reload historical sidebar rows.
`App` also reconciles fresher task snapshots observed by `Tasks`, `TaskThread`, and `Flow` (guarded
by a monotonic per-task `task.changed` sequence counter in `lib/refresh.ts`) and re-fetches on
daemon/WebSocket reconnect (`connectedAt`), preventing stale `landing: true` / `running` indicators
in the sidebar when a task is already `awaiting_human`.
Task pages scope invalidations to their project (including moves/deletions) and serialize reads
with one latest follow-up; threads do the same per task and retain visit/response guards.
**Settings → Status → Performance diagnostics** captures bounded local UI/daemon metadata and
exports JSON on a click. It never exports task content or credentials; see
[`external-task-debugging.md`](external-task-debugging.md#investigating-responsiveness).

⛔ **It holds no daemon token and no port.** Every call goes `window.agentyard.rpc(method, params)` →
`ipcRenderer.invoke('daemon:rpc')` → main → orchestratord. The renderer is the surface that displays
**untrusted agent output**; it does not get a credential to a service that can spawn processes.

⛔ **Agent output is rendered as text, never as markup.** `task.activity` — the live peephole — is a
bounded in-memory tail, not persisted, and gone when the daemon restarts. That is the correct lifetime
for *what is happening right now*; the thread is what a person reads afterwards.

⚠️ **One tail row is one row on screen, and how the daemon cuts those rows is the adapter's call** —
`AdapterCapabilities.outputFraming`, because the bytes do not say. On a `message` adapter (claude-code,
openai-compatible) one event is a whole assistant message: it settles on arrival and its own linebreaks
become rows. On a `delta` adapter (muse-code, antigravity-cli, local-llm) one event is a handful of
tokens: a fragment without a trailing newline extends the open row instead of pushing a new one, so
streamed prose reassembles rather than reading one word per line, and `append` on the event carries the
whole line so watchers replace their last row rather than extending it. Getting this backwards has cost
both directions once each — one word per line on muse (t272), and Claude's messages concatenated with
their linebreaks gone (t284).

The live task thread splits activity around saved replies. New activity rows carry the id of the
last saved thread message when they began; saving a reply closes any open streamed row before the next
one starts. `lib/threadbubble.ts` uses that boundary to keep new narration below the reply, even if
wall-clock timestamps tie or shift. Older activity events without the boundary use timestamps.
Activity chunks break only between consecutive mid-flight human replies; activity preceding an agent or
system message belongs to that completed turn and stays in its disclosure rather than drawing redundant
live bubbles. Mid-turn live activity lines fold into a collapsed disclosure chip (`Agent is working in X steps…`,
`.msg-live-disclosure`) backed by a 2,000-line task/run peephole buffer (`DEFAULT_TASK_KEEP` /
`DEFAULT_RUN_KEEP`, `ACTIVITY_TAIL_CAP`). `task.get` seeds both `activity` and `activityCount`,
and `task.activity` carries `totalCount` so late watchers show the true total immediately and merge
in-flight events (`useActivity({ taskId })`, while `Tasks` uses `useActivity({ cap: 1 })`). If a run
ever exceeds the 2,000-step cap, the disclosure displays an omission notice (`… N earlier steps
omitted`). The live bubble's `.msg-meta` line shows the latest activity's local timestamp to the minute,
or the run's start before any activity arrives. The open run's elapsed time updates in whole minutes.
Once a work run has a session `cwd`, the task status pane's `WORKSPACE` row (`.fact--workspace`) renders the
full workspace path and suppresses a duplicate `DIRECTORY` row when equal. Requeuing a task for continuation
clears the live tail so a resumed turn starts with a clean pane.

Durable thread messages use their database causal order (`sort_order`/insertion order, with pending queued
follow-ups last), not their wall-clock timestamp. A newly saved reply remains below the message it answers
if the host clock moves backwards; the row id also identifies the opening prompt when it is edited. Within
a single run, `lib/threadbubble.ts` anchors each run's folded step-activity disclosure (`runActivityAnchors`)
to at most one message (first prose agent bubble, else first agent event, else last system message),
deduplicates historical exact, truncated, or contract-tailed closing-reply echoes for the same run
(`dedupeThreadMessages`), and suppresses an active `landing.started` row while the live landing bubble is
shown (`suppressedLandingMessageIds`). Long threads (>40 messages) fold earlier epochs and middle turns
behind click-to-expand `.thread-fold` bars via `lib/threadfold.ts` (keeping the opening prompt, recent
tail, pending queued messages, and live tail visible, with `Show 25 more` and `Expand all`), and closed
`msg.detail`, `epoch.rolled_over` briefs, completed-run step disclosures, and `FoldedMarkdown` tails mount
lazily on expansion.

The renderer calls native functionality through the Tauri host.

⛔ **Desktop confirmations stay inside the app.** Browser `confirm` / `alert` / `prompt` are forbidden by `src/renderer/src/lib/native-dialogs.test.ts`; folder pickers remain
native. `ConfirmationHost` owns the asynchronous choice queue above the shell, including quit
requests from main. Cancel is focused first; Tab stays inside, Escape and backdrop dismiss safely,
and the shell is inert until the answer. Archive/delete, pool removal, fork setup, loose-end deletion
and review removal wait for that answer before their RPC. Scratchpad/task deletion retain their
existing in-app confirmations. Native confirmation left scratchpad fields without keyboard focus;
the archive recurrence was operator-reported, not independently reproduced with an OS dialog.

Events arrive as `DaemonEvent` over `daemon:event-push` (`shared/protocol.ts`). `session.data` is raw
terminal bytes and goes to xterm.js and nowhere else.

## 2. Routes

`App.tsx` holds a `Route` union — there is no router library.

```
{ kind: 'overview',   page: 'dashboard' | 'controller' }
{ kind: 'project',    id, tab: ProjectTab, taskId? }
{ kind: 'unassigned', … }   ⚠️ temporary; it removes itself once tasks.project_id is never null
{ kind: 'scratchpad', projectId: string | null }   null selects Global notes
```

`ProjectTab` (`components/ProjectTabs.tsx`): `flow · scratchpad · tasks · thread · conversations ·
sessionTui · settings`. The project tab bar gives each destination a pictogram in the tab's text
colour and scrolls horizontally when the window is narrow.

⚠️ **`taskId` rides on the route**, not on the Tasks list: the Thread tab is a destination, so Back
has to return to a *task* and not merely to a tab. The open task survives a tab change.

⛔ **Thread, not Conversation.** A *conversation* is the agent session you resume with `--resume` or
`--conversation`; it has an id and outlives the task that opened it. A task's messages are a different
thing entirely. See [`glossary.md`](glossary.md).

## 3. The component map

The title-row **Scratchpad** button opens the editor from any page, with a **Project / Global**
selector. Opening from a project preselects it; other pages start at Global. Global has no project,
uses `<dataDir>/scratchpads/global.md`, and has no **Change file…** setting. Its cards offer
**Move to project…**: the destination is saved against its current version before the source card
is removed. If destination saving fails, the source stays; if the source changes while saving, the
destination gets a copy and the newer source stays. An interrupted source save may leave a duplicate,
never lose the note. Pasted images must be filed or removed before moving, because they are not
stored in the note file. The title-row Scratchpad, When done and New task buttons share
`.titlebar-action` for height, padding, type and shape; New task uses the blue primary-button style.

| Component | Screen |
|---|---|
| `Flow` | project lifecycle map: 6-column kanban flow with ticket ↔ workspace ↔ worker bindings and read-only grading/landing runs. ⭐ The **trunk** is the first binding row of every git project, labelled with its landing target (`main`); a trunk held by a resting task is drawn *held* and a pool member held by a ticket waiting on a person is drawn *locked*, never *free*, and an inbound ticket is only ever drawn heading for the kind of tree it will get (`computeWorkspaceRows`). Refreshes serialize through `refreshGate()` with in-flight `task.changed` patch merging (`mergeFlowTaskPatches`), react to `session.exit`, `resource.changed`, `project.changed`, and daemon reconnects, and place `landing: true` tasks in **Running** (as a landing row rather than `workspace unknown` if unbound) |
| `FleetStrip` `Workers` `ModelTable` `FleetSettings` `WorkerStatusBadge` | the fleet: per-account quota with its **age**, reset countdowns, live sessions, and a vertical **pace indicator** tick (`bar-pace` on desktop, `m-quota-pace` on mobile, driven by shared `windowPace` in `src/shared/quotapace.ts`) showing how far each window's refresh timer has elapsed (`6px` bar in wide/narrow, `56×5px` in single row while keeping `.wcard--single` at `32px`). When pace is known, quota bar color follows pace alone (no fixed 90% red cliff): spare/on-pace green (`--state-ok`), hot orange (`--state-warn`, `used > elapsed + 5pp`), very hot red (`--state-danger`, `used >= elapsed + 20pp`); missing/expired resets hide the tick and fall back to fixed 70%/90% thresholds (`quotaPaceUrgency`). Hover tooltips include the pace reading (`20% used · 84% elapsed (+64% spare)`). each worker's **status** (t961, `workerStatus` in `src/shared/workerstatus.ts`, one derivation for both views) — a coloured glyph at the right of the card's head row, beside the refresh button, with its word, age and evidence on the tooltip, and glyph + word + age under the worker's name in Settings; the glyph differs per status so colour is never the only carrier, and it replaced the card's `expired` / `sign in` / `no work` tag. `fleet.list` serves `statusFacts` (the adapter's `quotaProbe` and login kind) so the derivation never reads an adapter name; one two-column settings card per worker with an inline model-routing/purpose table (`ModelTable`). An **MCP supported** field of its own, beside Adapter, reads *Supported* / *Not supported* off the adapter's declared capability (t706, own field t733) — never its name — with what a text-fallback worker loses spelled out in its tooltip; *unknown* until the adapter list answers. The Account field carries a **billing line** under the plan (t906, `billingLine`): *Paid through <date>* where the vendor publishes it (Codex), *Next billing ~<date> · inferred* where it is a monthly anniversary (Claude), *· passed* in amber for a published date behind us, and nothing where nothing local says (see [`cost-model.md`](cost-model.md) § *Billing dates*). Default is a radio choice and the one row that cannot be removed. Removing another purpose row clears that purpose too. Summary is one model/effort pair, never every effort row of one model. Since t1734, `ModelTable` exposes one shared **Judgment & summary** `ModelEffortPicker` that writes `judgmentModel`/`judgmentEffort` and `summarisingModel`/`summarisingEffort` together (with a note when legacy rows are split), and the Controller panel's **Who can be asked** table displays the resolved model for each eligible account. Selectable legacy efforts normalize to `medium`; `n/a` is reserved for a model with no effort levels. **Tags** (t1042, `TagControls.tsx`) replaced the one-of-three Label select: a button in the same cell, one line high with a content-sized width (capped at 13.5rem) — at most two ellipsized chips and `+N`, the full list as its accessible name and tooltip — that opens `Pill`'s portalled popover (out of the table's scroller, clamped to the viewport, own scroll, Escape closes and focus returns) with a checkbox per fleet tag (`fleetTags`: the built-ins plus every tag any pair carries — a tag exists because a pair carries it, there is no catalogue), an add box, and a Remove action per tag the pair has. ⛔ Opening it writes nothing: an untouched line is drawn with its built-in class as its one tag and stays unstored until a tag changes, and `setRowTags` then stores only that line with its `auto` as it was, so a tag edit can never opt a worker into Auto Model. Inside the popover busy disables the inputs; it never disables the pill, because `Pill` closes a disabled menu. Model edits apply the returned worker row immediately; `worker.changed` updates other windows. On adapters declaring `customOrchestrator: true` (t1451), `ModelTable` also renders a **Custom orchestrators** section where named planner + executor presets (`orchestrator:<slug>`) can be created, edited, and removed; saving refreshes `model.options` so presets immediately appear across Default, Auto model tiers, New Task, and Thread pickers, and `useFleet` syncs `preset.id → preset.label` into `modelname.ts` (`syncOrchestratorPresetLabels`, t1492) so renaming a preset updates every `modelLabel` site and open thread pill/dropdown without changing its stable id. Orchestrator models (`orchestrator:<slug>` and built-in `*-orchestrator*` slugs) never carry, inherit, or display a thinking/effort level (t1684). Eligibility, capacity, and order changes re-read `fleet.list`. The fleet strip header offers a right-aligned density switcher (`.fleet-density-toggle`, t1136) with pictogram buttons for single row (`single`, 32px height inline card with stacked quota windows in 2-row column grid), narrow (`narrow`), and wide (`wide`), persisted to `warmstart.fleetDensity` in `prefs.ts`. Workers omit the CLI **Sign in** action for `login.kind === 'external'` adapters (showing **External sign-in** guidance when signed out or needing re-auth, and omitting browser/isolation-root fields in **Add worker**) and surface a **CLI not installed** note row with the adapter-declared `installHint` (also shown in **Add worker** and **Doctor**) and **Re-check CLI** when the adapter binary is missing. |
| `Tasks` `TaskThread` `thread/*` `Dependencies` | the board, one task's thread, and prerequisite edges. The prerequisite picker (`candidatesFor`) never offers a completed, failed or cancelled task; the composer's menu colours each row's status by its attention tone and ticks a pick in place rather than lifting it to the top (t757). A task with a pending start time (`hasPendingSchedule`: `scheduled`, or `blocked` with a future `notBefore`) shows **Start now** on its `scheduled` fact and in the Tasks row menu; `task.startNow` clears the start time and re-admits, so prerequisites still hold (t759). Before `task.page` first answers, Tasks shows a spinning mark and *Loading tasks…* — never the actionable **No tasks yet** result, which is true only after an empty answer. ⛔ **Only the first ever answer, not every one.** `refresh` also re-runs on `task.changed`/`run.changed`, which the scheduler tick broadcasts every 10-20s; a `loadedOnce` ref keeps a later refresh from tearing the rendered table back down to the spinner, which used to blip a fully drawn board blank on a timer (t624, 2026-09-22). A project with open PRs renders a dedicated pending pull request banner (`.tasks-pr-banner`) above the filters with task links, PR URLs and an instant **Check merged PRs** action, and tasks with open deliveries carry a purple `PR #N` pill beside their title. Each Tasks table title cell leads with `TaskTypeIcon` ahead of the title text (`TaskTitleContent` in `src/renderer/src/components/Tasks.tsx`). Opening a task lands at the **bottom** of its thread, where the recent conversation sits above the reply box — once per navigation, never per render, so a thread growing under a running agent does not yank back a reader who scrolled up (`lib/threadscroll.ts`). ⛔ **A thread holds a detail only for the task its route names** (`lib/threaddetail.ts`, `TaskDetailStore`): a `task.get` answer is applied only if it was asked for the open task and no newer read of it has landed, `viewFor` draws *loading* for any state about another task, and `TaskDetail` is keyed by task id. Before t949 a slow read of the task you had just left could put its thread — composer, Stop, Complete — back under the new route, and t936's question was delivered to t948 twice. The durable `Thread` is memoized, with a stable empty activity tail: the page's one-second clock updates the ledger without rebuilding every message and parsing its markdown again. ⭐ **And stays there only when the whole page is at its bottom.** A scroll listener on `.content` tracks `isNearPageBottom`, and a dependency-free `useLayoutEffect` follows `.content`'s actual bottom after every render. It never follows the shorter thread anchor: the adjacent right pane can continue below the composer and must remain reachable. Scroll away to read and the page stops chasing you; scroll back to the bottom and it resumes. ⛔ A jump the page makes *for* you — pressing the ledger peek — releases the pin itself, not through the `scroll` event it causes: that event arrives a frame later, and a render inside that frame (or a hidden window, which is not reliably handed scroll events) re-pinned the reader to the bottom they had just left (Windows CI, 2026-09-18). |
| `thread/DiffPanel` | **Changes in this task**: a file list with counts, drawn in the right-hand status pane (`.detail-side`, below the task ledger box) wherever the change resolves. ⚠️ Collapsed by default everywhere, including at the `awaiting_human` gate (2026-09-14) — it used to spring open on its own there, which read as a surprise rather than a nudge; the person presses it themselves. Changed markdown artifacts (both committed `.md` diff entries and dirty/untracked `uncommittedArtifacts` from the task's workspace, shown separately with an `uncommitted` badge) surface as a collapsible **Artifacts** chip strip (`TaskArtifacts`, `<details className="diff-panel-artifacts">`, folded by default as of t1808) directly above **Changes in this task** inside the right status pane (t1399 ← t1394 ← t1059) — outside both the main thread/composer column and the collapsed `<details className="diff-panel">` — opening each document directly in the Viewer pane in Rendered view. ⭐ Since t425 it draws **no patch**: a file row, or *Open in Diff pane*, opens the pane at that file. The two patch renderers (`PatchBody`, `SplitBody`) live in this file because its rule governs them: ⛔ every line is a **text node** — in `<pre>` for the single column, in a `<td>` for the split (`lib/sidebyside.ts`) — and the only thing derived from its content is a CSS class from the first character (`lib/diffline.ts`): no markdown, no highlighter, no linkified paths |
| `DiffPane` | the **Viewer / Diff pane**: one task's change or single file view, in a shell column right of the work (t425, file viewer t1059). A branch reads `task.diffSummary` + `task.diffFile`; one recorded commit reads `task.commitDiff` + `task.commitFile`; a single file reads `task.fileContent` with Rendered / Diff tabs for Markdown documents. ⛔ Owned by `App.tsx` as one `DiffPaneRequest` behind `DiffPaneContext` (`lib/diffpane.ts`) and it **follows the route**: it closes the moment the route stops naming its task, survives that task's tabs, and is never a history entry. ⚠️ `initialExpansion` opens files from the top until 12 files or 1,500 counted lines, one `git` call each; the rest open on a press. Between hunks a `… N unmodified lines` row is arithmetic on the `@@` headers (`lib/hunks.ts`), never a read of the file. Decisions: `transient_docs/diff_pane_2026-09-13.md` |
| `thread/SideToggle` `lib/threadside.ts` | the **side pane** of a thread (t1011): two pictogram toggles at the right of the title bar choose what stands beside the conversation — the status ledger, the project's scratchpad (`Scratchpad` with `compact`, in a sticky column that scrolls on its own), or neither. ⛔ **One at a time**: one stored value (`warmstart.threadSide`: `status` default, `scratchpad`, `none`), a click on the showing pane's button closes it and a click on the other swaps. ⚠️ The ledger is `hidden`, not unmounted, so its open disclosures and pickers come back as they were; the scratchpad is mounted only while it is the pane (its unmount flushes an unsaved edit). The scratchpad button exists only where the page knows the project — `Project.tsx` passes the node; Unassigned, Quality Review and Conversations threads get the ledger toggle alone. Under 1000px the grid is one column for every state. |
| `thread/LedgerPeek` `thread/SideTimeline` | the **ledger peek** (t477) and collapsible **timeline** (`SideTimeline`): the chronological timeline box (`▶ timeline · runs, compactions & reviews (N)`) starts collapsed by default so `.detail-side` stays uncluttered. The ledger's `CHILDREN` row (`ChildrenFact`, showing count and status breakdown) and the `commits in this task` box (`CommitsBox`, lazily mounting rows and diff summary fetches on expand) also start collapsed by default (t1868). Once the thread pushes the status box off the top of the page, a small box pinned at the top of the ledger column repeats the task, its status and its hold line — and, once the timeline box has gone too, the latest run (`#N Run`, account / model, fresh, status, usage). ⛔ A stand-in, never a second source: every value is read from the same `task` and `run` the rows use, and `latestRunEntry` names the *timeline's* last run with the timeline's own `#N`, not `runs[0]`. Pressing a half scrolls the box it stands in for back into view (and opens `<details className="side-timeline-disclosure">` if jumping to the timeline). ⚠️ Drawn only for a box that went out *upwards* (`lib/scrolledpast.ts`): geometry measured on the `.content` scroll event and re-checked after every render, ⛔ not an `IntersectionObserver` — a box jumped past in one frame (End, `scrollTo`) crosses no threshold and was never reported, and a hidden window is not reliably handed its scroll events at all (L3, 2026-09-16). The mount is a zero-height `position: sticky` child right after the ledger box, which is why `.detail-side` is `align-self: stretch`. |
| `SidebarFooter` `SidebarThemeSwitcher` | compact 3-button direct-navigation monochrome pictogram bar (`Analytics`, `History`, `Settings`) anchored at `.sidebar-bottom`, with sun, moon and monitor theme buttons below it, named Light, Dark and System for assistive technology (synced with Settings → App behavior → Appearance). Clicking any utility icon opens its unified tabbed page directly (no popover menus), preserving active highlight, the Workers `running/active/total` tooltip count, and the running indicator dot on `Analytics` when a quality review batch is active. |
| sidebar projects and their open tasks (`App.tsx`, `lib/projectorder.ts`, `lib/sidebartasks.ts`, `lib/taskview.tsx`, `components/TaskTypeIcon.tsx`, `components/ProjectMenus.tsx`) | project rows are drag-and-drop reorderable; the complete order is persisted by the daemon, so every window and restart sees the same order. Status colour answers *who is this waiting on* (`STATUS_ATTENTION` in `lib/taskview.tsx`, t668): **blue** = agent working (running, dispatching, queued, grading, landing, cancelling); **yellow** = human action needed (`awaiting_human` only); **purple** = waiting for subtasks (`waiting_workers`); **grey** = parked, needs nobody, a trigger moves it later (`paused_user`, `paused_quota`, blocked, scheduled, queued to land); green completed; red failed. Every task status pill carries a hover saying which. Project status indicators (12 px colored triangles on project rows that serve as fold toggles, t1319 and t1326; dots on non-collapsible rows such as Unassigned) use the same buckets with strict precedence: agent (pulsing blue) > human (solid yellow) > unseen completion (solid green) > `pending_pr` (purple) > parked (solid grey) > idle (grey hollow outline). A task entering `completed` after the initial snapshot marks its project green once no agent or human work remains; clicking the project row acknowledges all its completions and restores the underlying indicator. Notifications belong to this window session: initial history never lights them, repeated metadata updates never relight an acknowledged completion, and reopening then completing a task can notify again. **At all times** (both unfolded and folded, t1319), the project row draws right-aligned counts for non-zero buckets in the order `[running]/[human_waiting]/[waiting_workers]/[failed]/[idle]` (e.g. `1/2` for one running and two awaiting, or `1/0/1` if one is running and one failed), each number in its bucket's colour: blue (running), yellow (human action needed), purple (waiting for subtasks), red (failed), and grey (idle or held). Every **unfinished task** a project is in the middle of, of any kind, is listed under the project row (t479 for conversations, t901 for every kind), with its pictogram flush to the project name (padding + 12px triangle footprint + row gap, t904, t1319), newest activity first. At most `SIDEBAR_TASK_CAP` (8) rows are shown, then a `N more…` row that opens the Tasks board (operator's decision, t901). Plan pieces are listed flat. One press opens a task's thread (`tab: 'thread', taskId`), and the task, not its parent project, reads active while it is the route. Other project tabs, and a thread past the cap, keep the project selected. ⛔ *Unfinished*, not running: an idle conversation stays listed and shows a small gray unread dot after a reply. Viewing the thread acknowledges that turn on this desktop. Only `completed`, `cancelled` or deleted takes it off (operator's decision). Each row starts with a **type pictogram** (`TaskTypeIcon`, t901): ticked box = Single Task, fork = Plan & Split, bubble = Conversation, two bubbles = Debate. It is keyed by `taskTypeKey` beside `taskTypeLabel`, so the icon and the label cannot disagree. ⛔ It is drawn in `currentColor`, never in a colour of its own and never as an emoji (t671 removed a 💬 that ignored the theme and competed with the status dot). The colour comes from CSS: the row carries `data-attention` (`statusAttention`) and `.nav-item--task[data-attention=…] .task-type-icon` takes the status token — blue `--state-running` (agent), amber `--state-warn` (waiting on you), grey `--state-idle` (parked), red failed — and it keeps that colour on hover and when active; the row's hover text also names the status. One shape set serves dark, light and system themes; L1 checks for no hard-coded colour, and L3 measures stroke = text colour in both themes and the running colour against its token. The project indicator turns downward (`▾`) when unfolded and rightward (`▸`) when folded, acting as the fold toggle on click (t1319), eliminating the separate right-hand fold button. The folded set is a `localStorage` preference per project, default open. Its key keeps the t479 name, so nobody's folds reset. **Archive (t901).** A funnel beside `+` on the PROJECTS heading picks **Active / Archived / All** (per machine, `localStorage`, default Active). The funnel is accent-coloured while the choice is not Active. All lists active projects, then archived ones. An archived row is dimmed, cannot be dragged and lists no tasks, but it still opens, and its pages carry an *archived* notice with **Unarchive**. Archive and Unarchive are in both a right-click menu on the project row and the project's Settings header. Both call `toggleArchive`, so they ask the same confirm. ⛔ The daemon refuses `project.archive` while the project holds a task that can still dispatch, run or land (`holdsProjectOpen`: not terminal), and checks this before pruning the pool. The right-click item is drawn disabled with the count, and Settings shows the daemon's refusal. Every picker reads `project.list`, which never returns an archived project, and the composer opened from an archived project's Tasks tab opens unscoped. `project.listArchived` feeds the sidebar. Adding an archived project's folder again unarchives it (before t901 it stayed hidden). **Rename and Delete (t906)** sit beside Archive in the same right-click menu (Rename, Archive, then Delete in `--state-danger` red) and in the Settings header. Rename edits in place in the menu and changes only the row's name, never `project.json`. Delete is soft (`projects.deleted_at`, migration 86): refused like archive while a task can still run (even on an archived project), it prunes idle managed worktrees, leaves every list, and touches nothing in the repository; tasks and runs still resolve the row, and adding the folder again restores it. Both entry points share `confirmDelete`. A task row's right-click offers **Rename task…**, which calls `task.update { title }` like `TitleEditor`. Data is the `task.list` App already holds for the project dots. |
| `thread/TitleEditor` | the task page's heading, and the one place a task is **renamed** (t479): press the title or its pencil, type, Enter; Esc cancels, blur saves. Goes through `task.update { title }`, which trims, keeps the old title on an empty string and clears the controller's `titleSummary` so the typed name is what every list shows; `admit()` at its end leaves held and terminal statuses alone, so renaming a waiting conversation cannot re-dispatch it (`titlesummary.test.ts`). ⭐ **`.detail-head` — the back button and this heading — is `position: sticky` at the top of `.content`.** Unlike `LedgerPeek`, nothing here is a stand-in: the real back button and the real rename control keep working stuck as they do unstuck, so a long thread pushing the header off the top still leaves the way out, and the task's `t<seq> · title`, in reach without scrolling up. ⛔ Its `top` is `calc(-1 * var(--sp-5))`, not `0` — plain `0` sticks flush with `.content`'s *padding* edge, leaving that padding permanently visible above the header as an unfilled strip once stuck (t561, 2026-09-19); the negative offset lets it keep sticking past the padding so its own background reaches the fleet strip. The title truncates to one line with an ellipsis (`.title-editable-text`) rather than wrapping, so a long one cannot grow the pinned header taller — the full text is still the `title` attribute's tooltip, and unabridged as the thread's own first message. |
| `TaskSettingPicker` | ⛔ **one component, seven uses** — the thread's finish, conversation, completion, compaction, objective, worker and priority settings |
| `NewTask` `NewTaskModal` `Pill` | one shell-owned composer modal: the project and the prompt first, the rest as a row of **pills** under it — except the workspace, which is a joined `SegmentedControl` group (`Project · …` | `Worktree` | `Trunk`) with the answer pressed, because a two-way choice hiding one half in a menu is how a trunk job gets filed unseen; a project in view is selected but can always be changed |
| `Scratchpad` `HighlightEditor` | a project's **prompt scratchpad** (t994): one markdown file split on its own `---` lines into cards (`lib/scratchpad.ts`), edited in place with the markdown coloured (`HighlightEditor`: a transparent `<textarea>` over an `aria-hidden` layer of text-node tokens from `lib/mdhighlight.ts`; ⛔ both share one CSS rule for every property that moves a glyph, and the tint is colour only — no weight or italics — so the caret stays on its character) or drawn through `Markdown` via the toolbar's `Markdown | Rendered` toggle (no per-card Preview button). ⛔ **The file is the record**: every card action — reorder (drag to the marked before/after edge, or Move up/down, which step past folds), merge with next, split at the cursor or by typing `---`, tag, delete — is a text edit, an untouched file round-trips byte for byte, and `scratchpad.save` writes only over the version the page read; a file changed underneath (VS Code) stops the autosave and asks which copy wins. An idle page re-reads every 3 s and on focus. ⭐ Only `* New` cards show by default; filed, sent and completed cards fade into *N older prompts* after four seconds, while the file retains them. Untagged cards fold there too. ⭐ **No left status dropdown; one-click completion on the right (t1025, t1572, t1713)**: open (`* New`) and untagged cards show only the drag grip on the left, while an explicit **Complete** button sits on the right immediately before **File as task…** (enabled on open/untagged cards, disabled once completed/filed/sent). Settled cards show a static `Completed` tag or their `Filed t###` / `Sent t###` task link beside the grip, and `⋯` offers **Mark as new** on non-New cards to reopen them. The card's editor and filing show the text without the marker line, and *View original file* still shows every marker. The card head has no title line. ⭐ **Earlier prompts are always above the open ones (t1026, `settleAll`)**: every non-New card that sits after the first New one moves to just before it, in its existing order, on every edit and on every read of the file (so a hand-edited or older file is put in order and written back — the one case where opening writes). The only exemption is a card filed, sent or completed in the last four seconds (`filedTimers`), which stays in view until the confirmation ends and then moves; a page left mid-wait moves it on unmount. A card marked New again is put in order at once; the whole-document editor is exempt while typing and orders when switched off. Dragging a card across the boundary snaps back. ⭐ **Images**: pasting an image into a card's editor uploads it as the composer does (`usePastedImages`, chips under the card); **File as task…** seeds the composer with them attached (`ComposerSeed.attachments`) and **Send ▾** passes them as `attachmentIds` on `task.message`. They are not written into the markdown file and are lost if the card unmounts before use. **File as task…** opens the shell composer seeded with the card (`ComposerSeed`: no marker, no composer scratch read or written) and rewrites the marker to `* Filed t###` when the daemon accepts it; **Send ▾** posts to one of the project's open task threads of any kind (`task.message`) or seeds the composer as a Conversation, and marks `* Sent t###`. The private default file is `<dataDir>/scratchpads/<id>.md`; **Change file…** re-points it inside the project root. The project **tab label** carries the open count, `Scratchpad (3)`, amber (`--state-warn`, hidden at 0): `Project.tsx` re-reads the file every 10 s while the page is not open and the open page reports its own document (t1001). The only **+ New prompt** button sits at the bottom in both layouts; **Show previous prompts** reveals the folded cards. Filed and sent markers in the editor use the green of their pills. ⭐ Save status uses a fixed 16 px pictogram: a green check (`--state-ok`) for Saved, an amber pencil (`--state-warn`) for Unsaved, and a clock for Saving. Tooltips and accessible status labels carry the words; status changes reserve the same width (t1075). `compact` draws the same page in a thread's side column (below). |
| `Attention` `Questions` | the approvals/questions/quota-gate bar — one keystroke above the operator's work. A question card answers with options, prose, **and attachments**: the same [+] file/folder menu the composer has, because an agent's NEEDS DECISION lands here and "attach that folder" needs somewhere to happen (t521). A folder answered with is granted to the task exactly as a composed one; a folder alone, with no option or prose, counts as an answer. **`request_directory` cards (`t1606`)** render a dedicated directory-access layout showing the monospace path (plus `will create` when missing), reason, one-click **Yes, allow**, **No, reject…** (revealing an inline optional rejection-reason box with **Confirm reject** / **Cancel**), and local-only **Always trust** (switches `Settings.directoryAccessMode` to `'trust'` and allows; hidden on remote/mobile). Both question lists discard older RPC replies after a newer refresh, so an answered question cannot return when a delayed reply arrives. A `task_split` body renders in the thread's markdown subset, and long split instructions collapse past twelve lines behind *Show full instruction* (t693). Opening a task from the bar (Answer…/View…) lands on that task's own project thread — `routeForTask`, `lib/taskview.tsx` — never the Unassigned list; Unassigned is only for the genuinely project-less remainder (t699) |
| `Overview` `Controller` `Conversations` | dashboard, including a host-tool setup card when Git, GitHub CLI or Tailscale is absent; the controller chat; and conversation history |
| `Project` `ProjectSettings` `Projects` | the project routes and the policy tier. `App.tsx` wraps route views in `RouteErrorBoundary` (a recoverable alert panel that resets on navigation rather than blanking the shell), `Project.tsx` keys per-project tab views (`Flow`, `Tasks`, `Conversations`, `ProjectSessions`, `ProjectSettings`) by `project.id`, and `Tasks.tsx` clears its loading state and displays an error when `task.page` fails. All branching, workspace-pool, fork, and workspace-mode UI checks gate on `projectUsesGitBranches(project)` (`@shared/tasks`), so colocated `jj` projects receive the same branching, pool, trunk-mode, and landing controls as `git` projects (only `vcs: 'none'` disables them). **Change version control…** in `ProjectSettings` (`VcsMigrationModal.tsx`) opens an in-app confirmation modal calling `project.migrateVcs` to switch locally between `git` and colocated `jj` (`allowDirtyTrunk` off by default; `removeJjDir` off by default when returning to `git`), rendering daemon refusals inline inside `.alert` and reporting rebuilt workspace counts, `.jj kept` / `.jj removed`, and verbatim warnings via `formatMigrationSummary`. ⭐ `Project.rootExists` is read fresh on every `project.list` (t514): a directory moved or renamed outside Warmstart (`c:\Dev\magic_writer` → `c:\Dev\inkland`) shows a banner on the project header naming the missing path and lets the operator point the same project id at its new location (`project.relocate`), keeping its tasks and history rather than losing them to a re-add. The path field is `NewProject`'s shared `PathField` (t517): an OS folder picker beside the text input, typing still works, and the button hides on a remote target the same way it does in the add-project wizard. For pooled branching projects (`projectUsesGitBranches`), Settings → Policy fetches `project.poolStorage` to show each active slot's disk usage with its age (`ws1 · 1.9 GB · measured 3 min ago`) plus any retired `extraMembers` (`ws2`, …) numbered above `poolSize` with a **Remove extra workslots** button (`project.pruneWorktrees` `{ extrasOnly: true }`, also offered when shrinking `poolSize` leaves retired slots on disk) under **Workspace pool**, followed by **Prune on release** (`workspaces.pruneOnRelease`: comma-separated repo-relative ignored build directories, empty by default), **Shared dependency store** (`workspaces.dependencyStore`: `Off` / `pnpm` / `npm cache` / `Hook` with status/age, `storeDir`, install command required in Hook mode, and comma-separated lockfiles), and **Copy-on-write slot cloning** (`workspaces.cow`: `Re-probe` button calling `forceProbe: true`, measured volume capability + age, warning when enabled on an unsupported volume, and comma-separated `seedPaths` defaulting to `node_modules`), followed by **LoomFS workspace backend** (`workspaces.loomfs`: Mode A `pool` / Mode B `slot`, `fsmonitor`, `passthroughDirs`, `readonlyGlobs`, read-only `poolStorage.loomfs` status/CAS bytes/workspace ID with warnings when unreachable or unmounted, plus **LoomFS trunk mount** config and fail-closed `poolStorage.loomfs.trunk` diagnostics for `workspaceName`, `passthroughDirs`, `snapshotExcludes`, and `readonlyGlobs`) |
| `NewProject` | the add-project wizard: three steps, one modal, `lib/newproject.ts` holds its rules |
| `RoutingModel` `RoutingOverview` `QualityModel` `CostModel` `VelocityModel` `ModelsModel` `Math` | the routing model, written up as a paper: abstract, contents, five numbered sections, KaTeX for the arithmetic |
| `Statistics` | what finished tasks actually cost, took and scored — three tabs, one RPC, a window control — plus a fourth **7d Usage** tab (`QuotaHistory`, `quota.history`) drawing per-worker or combined saw-tooth 7-day quota time series over selectable ranges (`6h`–`90d`, `all`) with vertical dashed markers for scheduled, early, and drop-inferred resets. ⭐ `TradeoffPlots` draws the three-way trade-off as three flat scatters — quality vs cost, quality vs active time, cost vs active time (quality always *y*, active time always *x*, 2026-09-23) — replacing an earlier rotatable 3D plot reported confusing to read and hard to interact with (2026-09-14) |
| `LooseEnds` | work that exists and is going nowhere → [`landing.md`](landing.md) |
| `Doctor` | which required/conditional host tools and agent CLIs were found, who is signed in, how old each reading is, what is unverifiable, and which projects' directories are missing |
| `WelcomeTour` | a per-display, first-launch three-step guide with real screenshots (`src/renderer/src/assets/welcome/*.png`, captured over a fictional fleet) and prev/next onboarding navigation to introduce adding a project, adding a worker, and filing a task; completing or skipping it records `warmstart.welcomeComplete` in guarded `localStorage` |
| `Logs` | the daemon's log, live and filterable, ring-buffered so a late window sees the past |
| `Terminal` | the real agent TUI over xterm.js, not a reconstruction. ⚠️ Only a `pty` session has one — see below |
| `SessionStream` | the *decoded* stream of a dispatched agent: one row per tool call, thinking phase, rate-limit caution and message. ⛔ Openly a reconstruction, because there is no screen to mirror |
| `AppSettings` `SettingRow` `SettingButtonSelect` `PaneResizer` | chrome. `PaneResizer` is the one drag handle, specified per pane: `SidebarResizer` writes `--sidebar-w` from the left edge, `DiffPaneResizer` writes `--diffpane-w` from the right, both remembered per display in `localStorage` |
| `SettingsPage` `AnalyticsPage` `HistoryPage` (`UtilityPages.tsx`) | the three unified tabbed pages opened by `SidebarFooter`. `SettingsPage` holds seven flat tabs: `Workers` (with its `running/active/total` count), `Auto model`, `Fleet settings`, `App behavior`, `Remote connection`, `Notice`, and `Status`; `Workers` and `Auto model` render at full width, while the five fleet/global tabs keep the `.global-settings` 920px measure. `AnalyticsPage` holds three tabs (`Statistics`, `Routing Model`, `Quality Review`, with a running marker on `Quality Review`) preserving the inner tabs of `Statistics` and `Routing Model`. `HistoryPage` holds two tabs (`Conversations`, `Logs`). |
| `RemoteAccess` | the shown computer's listener: Tailscale state, project enablement, phone and desktop switches, pairing material and host-paired devices. It renders in Settings → Remote connection, with the per-project half in `ProjectSettings`. See [`remote.md`](remote.md) |
| `Root` `MachinePicker` `RemoteMachines` | which computer the window shows. `Root` keys `App` by the selected computer so a switch re-mounts everything, and owns notifications so they survive the switch; `MachinePicker` sits above Overview; `RemoteMachines` lists remotes and opens a modal to add one from Settings → Remote connection. `lib/target.ts` holds the id every `rpc()` names. See [`remote.md`](remote.md#remote-desktops) |
| `src/mobile` | fixed-tab phone PWA: project-scoped Overview (Attention + 200-entry timeline), quota gauges, paginated task cards with a `+` composer, and read-only Settings. See [`remote.md`](remote.md) |

⛔ **A thread setting is one component, and the menu behind it is a pure function.**
(`components/TaskSettingPicker.tsx` over `lib/threadview.ts`.) Finish, conversation, completion,
compaction, objective, worker and priority were seven copies of the same `useAction` + button + note;
what differs between them is a menu and an RPC, and both are now passed in. ⚠️ **`inherit` is
answered twice, differently, and that is the feature**: the menu entry reads `inherit (await human)`
so choosing it is informed, while the button reads `await human` alone — what is in effect, which is
what somebody scanning the pane is asking. ⛔ The write stays a typed `rpc()` call at the call site
rather than a method name assembled from a string, so a renamed RPC still fails the build.

⛔ **Adding a project is a wizard, and it is chrome rather than a route.** (`components/NewProject.tsx`;
its rules are pure functions in `lib/newproject.ts`.) The sidebar's Projects group carries a `+`, and
both it and the Projects panel's button open the same modal — the state lives in `App.tsx` so it
cannot be opened twice. Three steps: the **directory** and what `project.inspect` found in it (when no repository exists yet, Step 1 offers **Initialize repository** with **None (no repository)**, **Git**, or **jj (colocated)** — `jj` surfaces any missing CLI, version `< 0.46.0`, or >106-character path blocker via `inspection.jjBlocked` before leaving Step 1), then the
**workspace directory, the five policy tiers and the check list**, then the **starter files and a plain
list of every write**. ⛔ **Nothing touches a disk until Create**: `project.inspect` and
`project.docTemplates` are read-only, and `project.create` performs the whole sequence in the daemon,
so *registered but unconfigured* is not a state the renderer can produce. ⚠️ Every refusal is the
daemon's — already a project, a workspace directory another project owns, one inside the repository —
because deciding them needs a filesystem and the list of every other project's pool; `stepBlockers`
repeats the sentence rather than re-deriving it, and prints it in the footer beside the button it
disables. ⛔ The directory fields use `window.agentyard.pickFolders()`, the same bridge the composer's
*Add folder* uses, and typing a path still works.

⚠️ **Clone from GitHub is the one write before Create** (t897). Step one's source picker can be set
to clone. That shows a repository field, a destination (`cloneDestination` derives it from
`project.cloneReadiness`'s `suggestedParent`, the folder most projects share, until the operator
types their own) and a fork box. When `gh` is missing or not signed in, the box is disabled and
shows `forkBlocked` as its hint. **Clone** calls `project.clone`; its button says so, and Cancel
keeps the clone afterwards. `applyClone` then sets the landing target to the default branch,
`scaffoldingGit` to `local` and, after a fork, `upstreamRemote: upstream` with
`finish: commit-and-push` — the fork is home (t903; t897 set `pushRemote: fork` with
`finish: pull-request`, and that is what opened t902's PR upstream). Step two then shows a read-only
**Upstream** row in place of *Push remote*, and the cloned line says the fork is now `origin`. It
also bumps an inspection nonce, because the clone usually lands at the exact path already in the
box. The review step's *This checkout only* hides the starter docs and sends none. The **Name** field
sits below the Clone button, so until the clone lands it is disabled and empty (t900): the name is
seeded from the finished clone, and an editable field under the button read as part of the same step.

⛔ **The upstream is reached on a click, and only after the click has seen what goes** (t903).
A project whose fork is home shows **Upstream** in Project settings › Policy instead of *Push
remote*; a t897 project (a `pushRemote`, no `upstreamRemote`) gets **Make my fork home** there,
behind a confirm, which calls `project.makeForkHome`. Every task in a fork-home project has an
**upstream** row in its ledger with **Propose upstream…** (`thread/ProposeUpstream.tsx`). The
dialog loads `task.upstreamPreview` and shows the repository, base and sha, the fork head, whose
repository it is (`viewerPermission`, red when it is somebody else's) and every commit with its
files — each commit's `landing.forkOnly` files under *Kept in your fork*, and *nothing — not sent* when
that is all of it (t907) — with an editable title and description (suggested from the commits, never the prompt). Only
**Open pull request on …** calls `task.proposeUpstream`, with the preview's base sha and commit list.
A fork-home project's Policy panel also has **Fork-only paths** (one per line, `forkOnly` on
`project.setPolicy`) and **Sync from upstream** (`project.syncUpstream`), whose row says whether the
merge will be pushed under this project's finish policy (t907). All four methods are `deny`
remotely. ⚠️ *Not driven in the app* — L1 covers the daemon side against real repositories; no L3
check opens this dialog or these settings rows.

⚠️ **A starter template is regenerated when what it quotes changes, and never over text somebody
typed.** The three docs name the project, the landing target and the check list, so going Back and
changing any of them has to leave them agreeing with it — but `DocDraftState.edited` freezes a doc the
operator has opened and written in, because rewriting it would discard their work with no undo.

Tauri configures a frameless desktop window. The renderer draws the title bar, window controls,
navigation, zoom, **When done** and **New task**. The drag region and its buttons use the Tauri
window bridge. **When done** offers available power actions for the local computer and shows a
cancel countdown once work settles.

⚠️ **Overview and Projects grow from the top of the sidebar; Analytics, History and Settings
are three direct-navigation pictogram buttons (`.sidebar-footer`) anchored to its bottom**
(`.sidebar-bottom`, `margin-top: auto` + `position: sticky; bottom: 0`), with the one-click
icon-only theme switcher (`.sidebar-theme`) below them. Clicking Analytics, History,
or Settings opens that group's unified tabbed page directly (`Statistics`, `Routing Model`,
`Quality Review`; `Conversations`, `Logs`; `Workers` with its `running/active/total` count,
`Auto model`, `Fleet settings`, `App behavior`, `Remote connection`, `Notice`, `Status`), preserving
active highlighting and the quality-review running indicator without spending vertical sidebar space
or hiding destinations behind popover menus. When
projects use all available height the whole sidebar scrolls, preserving access to the footer bar.

⛔ **`margin-top: auto` on the anchored block, never `justify-content` on the sidebar.** The two are
indistinguishable while there is spare room and part company exactly when there is not: an auto margin
resolves to zero once the content no longer fits, so the groups fall back into normal scroll order,
where anchoring the *container* keeps pushing and puts them past the end of the scroll range. Exercise both a sparse sidebar and one filled with projects when changing this layout.

⚠️ **A project's Settings tab has a Cold start panel, and it only knows what is on disk**
(`ProjectSettings.tsx`). *Orientation docs* is a two-value `SettingButtonSelect` — `auto` names the
docs the project actually keeps, `off` says nothing about them — and under it the panel prints which
of `AGENTS.md`, `HANDOFF.md` and `README.md` `project.inspect` found there, so the choice is not made
blind: on a project with none of them, `auto` and `off` do the same thing and the panel says so.
Below it a multi-line *Seeding prompt* box goes verbatim into the same cold prompt, after the doc
line. ⛔ Neither reaches a warm session — see [`sessions.md`](sessions.md) — and the panel says that
too, because a setting whose effect is *sometimes* is one an operator will otherwise test by watching
a follow-up and conclude is broken.

⛔ **A thread message renders as a chat bubble, and who wrote it decides how its text is read.** Human bubbles sit right; agent, controller and darker system bubbles sit left, with no role column (`lib/threadbubble.ts`). Under each bubble — outside it, on the bubble's own side (`.msg-body` stacks the two; t374 took the clock out of the bubble, t378 put it back beneath) — a meta line carries the time, a `📋 1,475` `PromptChip` on the **request that caused the run** — the human message that asked, or the opening message of a task an agent filed (`promptAnchors`), falling back to the run's own last answer when a retry followed no new note, and to the live bubble when the run has claimed nothing — which opens the prompt in a dialog, and `InfoIcon` for a system line's `detail`. Intermediate activity is a monochrome sparkle `n steps` `.msg-chip-disclosure` chip above the message text (not sharing `.msg-detail summary`'s `20px` icon-button box, `t1432`). ⛔ No full-width *"Prompt sent for run …"* rows, anywhere in the thread. Every message this
codebase writes names refs, branches, shas and files in backticks — *"Landed as `98f200ab` onto
`main`"* — and `{m.text}` printed the backticks, which is the worst of both readings: punctuation to
ignore, and no distinction between `main` the branch and main the adjective. `lib/codespans.ts`
splits the text and `.msg-code` sets the fenced runs in the mono face. A span never crosses a
newline, so the worst an unmatched backtick can do is print itself.

⭐ **An agent's completion bubble is its summary, then its closing reply whole** (t734): t731's answer
had reached the operator only as two 400-character rows under the `⚙` chip. Past `COLLAPSE_AFTER_LINES`
(40) the bubble shows the first 30 and folds the rest behind *Show more* (`FoldedMarkdown`,
`lib/collapse.ts`), never inside a fenced block.

⭐ **And an agent's, a controller's and this codebase's own lines are read as markdown, while a
person's are not** (t369, 2026-09-11). The risk that kept markdown out — *an agent's own prose
reaching this path* — arrived anyway when conversations did: an agent's reply is written by a CLI
whose house style is markdown, and the thread printed `**So the order is:**` and `## Yes — macOS`
as literal asterisks and hashes down the page. `lib/markdown.ts` parses a **closed** subset —
headings, fenced code, lists, quotes, rules, **pipe tables** (t908 — a header row, a `---|---` delimiter
row of the same width, then rows until a blank or pipe-less line; `:--`/`:-:`/`--:` align a column; `\|` is
a literal pipe; short rows are padded, long ones cut; the table scrolls sideways inside its own wrapper;
`foldAt` never cuts through one), and inline code/strong/em/strike/link — and
`thread/Markdown.tsx` draws it with elements written in that file. ⛔ No raw HTML, no
`dangerouslySetInnerHTML`, and the only attribute a message can reach is a link's `href`, which is
whitelisted to `http`/`https`/`mailto`/`file`/`vscode` **at the parse** so an unsafe scheme is never a link at all.
Links carry `target="_blank"` and are caught by `setWindowOpenHandler`, which denies the navigation
and hands the URL to the real browser or default OS application (with URL fragments stripped from `file:` URLs for clean OS handler opening, t1330). Markdown links are parsed with a linear, non-backtracking scanner so truncated or unclosed links cannot stall the renderer. Link labels and formatting spans (`**strong**`, `*em*`/`_em_`, `~~strike~~`) parse nested inline spans cleanly (`t1443`), ignoring intra-word underscores (`snake_case`) so snake-case identifiers neither split nor swallow adjacent links, while suppressing nested links/artifacts inside an outer link. ⭐ A **bare** `http(s)` URL is a link too (t401): the PR a
`pull-request` landing opened was printed as text nobody could click. Trailing sentence punctuation
and an unmatched closing bracket are trimmed off it. References to `.md` files in thread messages (plain text, code backticks, or markdown links) are auto-linked as clickable artifact buttons with document icons, opening the Viewer pane at that file (t1059). ⚠️ A construct the parser does not know renders as the
characters the agent wrote. ⚠️ A **person's** message keeps the inline-code-only reading: they typed
those characters into a box and reinterpreting a `*` they meant literally changes their own words.

⛔ **The thread's timeline is ordered on when each entry *finished*, not when it started**
(`byEndThenStart` in `lib/taskview.tsx`). Runs, compactions and reviews nest rather than queue — a
compaction happens *inside* the run that asked for it — so the two always share a start and never
share an end. Measured on t231, 2026-09-05: run 2 ran 16:44:24–16:55:19 and its compaction ran
16:44:26–16:47:06, so start-time order printed a compaction that had visibly finished at 16:47
*below* a run still going at 16:55. ⚠️ An entry that has not finished sorts last, which is not a
fallback but the answer — it has not ended, so it ends after everything that has. The start time
breaks ties, so two open entries still have a stable order. A dead ask a newer landed sibling on
the same session supersedes reads *superseded* rather than *failed* (`lib/compactionstatus.ts`) —
t446's preemption ask died unhonoured at 17:14 while the clock's 17:18 retry landed at 17:21, and
"failed" alone read as though the session had never been compacted.

⛔ **Analytics holds three pages, and they answer different questions.** *Routing Model* explains a
choice: every number on it is shrunk toward a prior, blended or clamped, because it is about to be
acted on. *Statistics* (`components/Statistics.tsx`, one `statistics.report` call for all three tabs)
describes what happened: nothing on it is smoothed. Price, Velocity and Quality each fold finished
tasks into an agent → model → effort tree, **re-folding the raw samples at every level** rather than
averaging the level below, and every table prints `n` beside its percentiles. ⭐ **How far back it
reads is the reader's choice** (t361, t1015): the *Window* control in the head reads the last 200 finished
tasks (the same ceiling `paceFactors` uses, so the two surfaces agree about which tasks exist), the last 25%,
the last 50%, or *all* of them, remembered per display in `localStorage` (`readStatisticsWindow`, `prefs.ts`) and
sent as `{ window }`; the report echoes `window` and a `sampleLimit` of `null` for the unbounded
read, and the daemon reads the default for anything but a known window choice. ⭐ **Whether
conversations count is the reader's choice too** (t695): the *Include conversations* checkbox beside
it folds conversation-kind tasks out of all three tabs together when off — chat is not work, and one
long evening of it once billed a whole task's cost to its model (t667). On is the old answer
(`readStatisticsIncludeConversations`, default `true`, sent as `{ includeConversations }` and echoed
by the report), so nobody's numbers move who never asked. The two pages will
disagree — a shrunk pace factor is not a measured p50 — and the page says so rather than reconciling
them quietly. Price additionally names its basis per row: `subs`, `API rate` or `mixed`, since
averaging an amortised share of a flat fee together with money billed on top means nothing — and the
model level (with the effort levels under it) is split one row per basis, so a model billed both ways
gets a row per basis while the agent row above still folds everything.
⚠️ An `unknown` renders `n/a`, never `$0.00`, and the benchmark prior and fitness columns are drawn
on **model** rows only — a prior is published per model, so there is no prior for `high` alone.
⭐ Quality draws the same chart as the other two tabs, over each row's `distribution` of **clean**
composites (`QualityStatRow.distribution`, whose `average` *is* `cleanComposite`); a row nothing
clean has graded has an empty distribution and no bar — an ungraded model has no distribution, not
a short one.

⭐ **Statistics also has a trade-off section, `TradeoffPlots`** (`Statistics.tsx`), above its three
tabs: three flat scatters — quality against cost, quality against active time, and cost against
active time, with quality always the vertical axis and active time always the horizontal one
(2026-09-23) — each plotting only an adapter/model pair with measured price, active time and clean
quality evidence, so a missing value is never drawn as a deliberate coordinate. ⭐ This replaces an
earlier single rotatable 3D scatter (retired 2026-09-14, reported confusing to read and hard to
interact with); a flat scatter has a position a reader can recover without dragging anything. This is
a comparison aid, not routing input, and the tabular distributions remain the authoritative evidence
behind every point. Model rows group the stable display identity, so dated Claude ids such as
`claude-haiku-4-5-20251001` fold into the same *Haiku 4.5* row; missing model ids remain in the agent
total but have no phantom child. Each mark draws the agent's own `AgentIcon` rather than a plain dot,
so the Claude, Antigravity and Codex marks are told apart at a glance without reading the tooltip. An
**Exclude API rate & mixed** checkbox in the head (`measuredModelPoints(report, excludeApiMixed)`)
drops price rows billed outside the flat subscription fee from the cost axis only — the same
two-kinds-of-dollar distinction the price tab already makes — and a model left with no
subscription-only price simply drops out of every scatter rather than being priced from the wrong
dollars; the section itself keeps showing (with the checkbox still reachable) as long as *something*
measured has ever qualified unfiltered. ⭐ The checkbox is a per-display preference
(`readStatisticsExcludeApiMixed`/`writeStatisticsExcludeApiMixed` in `lib/prefs.ts`), so it survives a
page change or an app restart rather than resetting to off. ⭐ A **Show effort level** checkbox beside
it (t812, `measuredModelPoints(report, excludeApiMixed, byEffort)`, remembered by
`readStatisticsShowEffort`) splits each model into one mark per effort it ran at, labelled
*Opus 5 High*. It folds the report's `effort` rows, including the ones marked `sole`: the daemon
emits a model's only effort row with `sole: true` rather than dropping it, because that row is the
one place the effort is named, and `withoutSoleEfforts` removes those rows from all three tabs
because there they would just repeat the model row. ⛔ `sole` also requires the row to cover every
task of its model (t814): before t838 vacated its clean reviews, gpt-5.6-terra's lone *Med* row
was its 10 newest tasks of 109 (Codex effort went unrecorded before 2026-09-23), graded 9.4
against the model's 8.1, and a table hiding it left
the mark's number nowhere on the page. A model is split on every axis or on none. A model with no recorded effort
keeps its model-level mark, and a task with no recorded effort is left out of every effort mark. Every
mark's hover (and the legend under the plot) prints `n=` — the fewest samples on any axis — and an
effort mark adds its model's task count (`sampleNote`), e.g. *n=10 · of the model's 109 tasks*. ⛔ A model whose weakest axis rests on
fewer than `MIN_TRUSTED_SAMPLES` (5, the same floor the price table dims its `n` column at) is dropped
from all three scatters entirely — a mark has no column to dim a thin count in, so it is excluded
rather than drawn as a confident point over a guess. ⭐ **Every axis is better away from the origin (2026-09-14)**, and its
title says so by position — *right is better*, *top is better* — since "higher" read as a claim about
the number on an inverted axis. Cost and active time are measured such that a *smaller* number is the better outcome,
so `axisPosition` plots them on an inverted position (`max + min - value`) while the tick labels and tooltip
still show the real dollar/duration — a mark further from the origin is always the better outcome, on
every axis, without needing to reverse quality too. ⭐ **The quality axis is zoomed to 5.0–10.0
(t778)**, ticked at whole rubric points, because measured models cluster between 7.5 and 9 and a
0..10 axis flattened the differences the plot exists to show; a grade below 5 holds at the axis edge
rather than plotting off the chart. Cost and active time still run 0 to the worst measured point. ⭐ **The hover legend is a reserved-height strip
below each chart, not a line in the head.** The head used to grow the tooltip inline and push the
chart down on hover; `.scatter-plot-legend` always renders (a non-breaking space when nothing is
hovered) so its height never changes and the chart above it never moves.

⛔ **The chart names the harness as well as the model, and the table does not have to.** Its bars are
model rows, which in a table are indented under the agent row that owns them; a chart has no such
parent, and `claude-sonnet-4-6` is served both by Claude Code and by Antigravity out of different
subscriptions at different prices. So `graphLabel` prints *Antigravity · Sonnet 4.6*, read off the
agent rows in the same report rather than off the adapter registry — the chart names only what the
table beneath it is folding. The subscription rows and the API/mixed rows are drawn in separate
charts with separate axes: an overage must not flatten the subscription distributions it is meant to
be compared against. ⛔ A bar carries its basis in parentheses (*Opus 4.6 (mixed)*) **only in a chart
that holds more than one basis** — under a title that already reads *Subscription*, *(subs)* said the
same thing twice and took the width the model name needed (t361). The label column is sized to the
longest label by `labelColumn` — the type steps down from 12 to 11 to 10 before anything is cut —
because a chart whose labels cannot be read is not a comparison, whatever its bars say.

⭐ **Routing Model is a paper, and is set as one** (t361; `components/RoutingModel.tsx`, `.paper` in
`app.css`). It is the page where an operator decides whether to trust the scheduler, and a scoreboard
invites a glance where a paper invites checking: a title (*Routing Model v{ROUTING_MODEL_VERSION}*, the constant in
`@shared/routing.ts`), a summary, a contents strip, and five numbered sections — §1 the
introduction, motivation and the model itself, §2–§4 one per axis, §5 models — in a single measured
serif column with captioned, booktabs-ruled tables and the arithmetic typeset by **KaTeX**
(`components/Math.tsx`: `<M>` inline, `<Eq>` display with a caller-set number). ⭐ **The setting
(t378):** the face is `--font-serif` in `tokens.css` — Sitka Text on Windows, Iowan Old Style on
macOS, system fonts only, ordered by width because a wide serif reads better on a screen than a book
face (Georgia is kept out of the front of the stack for its old-style figures); the ink is
`--color-paper-ink`, one step below `--color-text` on the dark theme, so a column of serif does not
glare; the measure is 80ch (764px on Windows, up from 570px). ⭐ Every section heading — the summary's
own `h4` and each `.doc-section h3` — is set in `--color-accent` rather than the paper ink, so a page
of otherwise all-prose column reads its own structure at a glance instead of as one undifferentiated
block of text. Tables are content-width and centred
in the column, every column but the first centred (the Statistics convention) and a prose column
(`.tbl-wide`) left; and each section ends in a **Previous / Next** pager (`.paper-pager`) that
turns to the neighbouring section from its top. ⛔ **Only program
constants reach KaTeX** — TeX literals in components, or `WEIGHT_FORMULAS` run through `lib/tex.ts` —
never agent output or operator text; `trust` is off. ⛔ **Table 1 is not typed twice.** The weight
formulas, their signs and the balanced column come from `WEIGHT_FORMULAS`, `WEIGHT_SIGNS` and
`evaluateWeightFormula` in `@shared/routing.ts` — the strings the scheduler stamps on every stored
decision, checked against `weights()` by `cost.test.ts` — and `tex.test.ts` typesets every one of them
with errors *on*. ⚠️ The section tabs keep their one-word labels (the UI suite clicks them by text);
the `§n` is a CSS counter, which `innerText` does not include. ⚠️ Every measured figure the prose
quotes names its page and date, because a motivating example that invents its numbers teaches the
reader to distrust the real ones underneath. ⚠️ A shell heredoc on this platform drops one backslash
from every `\` — `tex.ts` was written that way once and `\mathrm{cost}` typeset as six italic letters
without complaint; `tex.test.ts` now pins the backslash, and TeX-bearing files are written with the
Edit tool.

⛔ **The scored table on Routing Model › Quality is grouped by agent, not ordered by score.**
(`groupKeys`, `QualityModel.test.tsx`.) One head row per agent — *Claude Code · 2 models · 7
reviews* — with its models beneath it, agents by label and models by label within each, so a row
does not move when a grade lands; the number to compare on is in the row and the order is for finding
the row. The flat list ordered by composite put *Opus 5 · Claude Code* three rows from *Sonnet 5 ·
Claude Code* and left the reader to regroup it by eye (t361).

⚠️ **A task can be taken out of all of it, from its own thread.** The `statistics` row in the thread's
right pane toggles `Task.excludedFromStats`, and an excluded task leaves Statistics, the pace factor
the router reads, and every quality aggregate at once. ⛔ It is for a *measurement* that is wrong, not
a result somebody dislikes, and the estimator deliberately still reads its tokens: a task excluded
for an impossible duration spent exactly what it spent.

⛔ **Quality Review is the coverage page, and it is not a second scoreboard.**
(`components/QualityReview.tsx`.) *Statistics › Quality per Task* holds the distribution — how each
agent and model scores — and duplicating it here would leave two tables of the same numbers folded
two ways and no way to tell which was authoritative. This page answers what that one cannot: which
finished work carries **no** grade, exactly one, two or more, or **cannot be graded**; who has already graded each task;
and whether both an exact diff and a peer remain so it can still be graded. The 0/1/2+ tiles and tab
badges count only gradable work; **Non-gradable tasks** is disjoint, so a permanent refusal is never
claimed in both totals. A "Filter out cannot be graded" toggle
persists in operator preferences. Confirmed refusals are printed beside **no** when shown.
Unchecked ranges remain visible as **Checking eligibility**, including with the filter checked;
they are neither confirmed gradable nor non-gradable. Coverage reports their pending count separately.
The two link to each other in both
directions rather than repeating each other. ⛔ **It is also the only place a review is commissioned in bulk** —
the *Grade up to five* button that used to sit on Routing Model › Quality is gone and links here,
because two buttons spending turns on the same accounts under different caps is a way to empty a
quota window by pressing the wrong one.

⚠️ **Candidate reads do not wait for Git.** `reviewread.ts` batches lightweight metadata and peer
facts across all finished history, without the former 1,000-task cap or full task hydration.
Range verdicts persist for at most 60 seconds with an evidence fingerprint and checked time;
hover a confirmed row's eligibility to see its age. Two background checks run at most, prioritising
the visible page, with a four-second process abort budget. Unavailable repositories/timeouts stay
unknown and retry after 30 seconds. Task range/commit and project root/target changes invalidate
evidence; peer eligibility uses current workers, authors and grades on every read. Review execution
always resolves current Git state again. Totals exclude pending checks and say when incomplete.
The table loads independently of batch/coverage reads, rejects obsolete selection responses, and
queues one refresh for the latest selection. A five-second delay surfaces a Refresh instruction.
The open view polls every three seconds for pending checks or grading, otherwise once a minute
to recheck external repository changes. **One steady mark beside Refresh tracks grading.**
While a batch runs the page polls every three seconds; a spinner bound to the fetch therefore blinked
on and off across both the Refresh button and the "Filter out cannot be graded" label, at a cadence
that described the poll and nothing an operator cares about. The mark is drawn for as long as
`batch.state === 'running'` and the button keeps its label and stays clickable throughout. The same
mark rides the sidebar's own **Analytics → Quality Review** link (`useQualityBatchRunning` in
`lib/daemon.ts`, its own 3s poll of `quality.batch`), so a batch grading in the background is visible
without opening the page.

⛔ **A poll may not stack on itself, and this page is where that rule was learned.** The in-flight
flag here was once argued away — *"the fetch is over in well under the three seconds between
polls"* — and measured false on 2026-09-09: `quality.queue` took **2.4s** against 322 finished tasks
with the daemon idle, and this page fires it from the 3s interval *and* again on every
`task.changed` / `run.changed`, which during a batch is most seconds. Because `orchestratord` is
single-threaded the calls do not overlap, they queue: 40 deep, `/health` took 78s and the UI's own
connection was reset out from under it — the *"TypeError: fetch failed"* badge. ⚠️ A ticking poll
that finds one in flight is **dropped, not queued**: the next is 3s away and asks for current state
anyway, so a refresh that waited its turn could only paint something staler. The daemon owes the
other half — see [`architecture.md`](architecture.md) §1.

⛔ **Batching is a queue, not a call.** `quality.batch.start` returns as soon as the queue exists and
the reviews run in the background (`daemon/gradebatch.ts`), because ALL over a backlog is hours of
grading and an RPC held open for it would be lost by the first window reload. Progress is read back
from `quality.batch`, and the reviews themselves are ordinary runs on ordinary tasks — the Tasks
table and the task threads are where they are watched. ⚠️ **Concurrency is not a number written
anywhere**: `requestReview` synchronously claims an account before its first await, the driver starts
everything that can start, and `reviewCandidates` refuses an account
that is already reviewing — or past the gate on **any** window of its grading model's pool, the 7d
included (`poolVerdict`; t778, where MuseFirst kept grading from 94% to 99% of its week) — so a two-account fleet grades two tasks at once and a one-account fleet
grades one. ⛔ **The count is what is *attempted*, not what is graded** — a task that is skipped stays
visible as a skip with its own reason rather than being silently replaced by the next one, because
*no peer left* and *the branch is gone so there is nothing to diff* are the fleet facts the page was
opened to find. A split child's recorded range remains valid after its planner branch is retired by
proving the commits reached the project's trunk. Stopping a batch stops the queue and never a review already in flight; that one is
stopped by name on its own task.

⛔ **No agent grades the same task twice.** Once an adapter has produced a *scored* grade for a task
it stops being a candidate for it, everywhere — the batch, the per-task Review button and the
reviewer picker alike (`gradedAdaptersOf`, `reviewCandidates`). ⚠️ By adapter, like authorship: two
Claude accounts are one judge. ⚠️ Only a grade that produced a number burns an adapter — a review
that timed out, refused, or answered with no JSON never answered, so its adapter is asked again, and
that is the same rule `tasks.quality_review_count` counts by. A task with nobody left reads *no
eligible review agent* with every candidate and its reason on hover, and a batch skips it.

⛔ **Every agent on the quality pages is named by its *model*, never by its adapter id alone.**
(`lib/agentname.ts`, `components/AgentLabel.tsx`.) `openai-compatible` is a transport, not a judge:
it is Codex CLI on one account and whatever a local endpoint is serving on another, and *graded by
openai-compatible* names neither. So *Work by*, *Graded by*, the batch's paired *Work by* and
*Grader* columns, and the *Graded on* table on Routing Model › Quality all lead with the model and
put the adapter's own label
beside it — *GPT 5.6 Terra · Codex CLI* — and the scored table there groups models under the agent's
label for the same reason. ⚠️ The labels come from the adapters
themselves (`ReviewQueuePage.adapterLabels`), not from a vendor table in the renderer that would go
stale the day one shipped, and the exact `adapter/model` slugs are in every `title`, because the
operator who needs the id is the one debugging a routing mistake. ⛔ A review that never recorded its
model reads *not recorded* rather than borrowing whatever Settings would pick today — the default now
is not evidence about a run that is over. ⚠️ *Graded by* names both halves while eligibility is still
burned by **adapter**: seeing that two different models graded does not mean a third behind the same
adapter may.

Quality review is otherwise a field on a task rather than a place to go. It appears in three further
places: a `Quality` column in `Tasks`, a `#N Quality Review` row in
`TaskThread`'s timeline (⚠️ the underlying run is filtered out so it draws once, not twice), and the
request box in that thread's facts column, whose every disabled state names its reason. The request
box offers **Auto**, which randomly chooses an available account and uses that adapter's small review
model selected on that worker, plus each routable peer by name. Transient account state (login,
health, quota, or another review in flight) does not make a configured peer vanish from the picker;
the daemon revalidates availability immediately before starting it. New built-in workers start with
the adapter's smallest configured model; the Workers card can change it or opt the account out of
grading. A pending review overlays **grading** in Tasks, TaskThread and Flow without changing the
task's stored lifecycle status or claiming a worktree. Accounts on any adapter that authored the work are absent;
the daemon revalidates a named choice when the button is pressed rather than trusting the menu.
The same thread ledger also offers **Your review** after completed or cancelled agent work: an operator
selects an integer 0–10 and must add a brief explanation. ⛔ **One rating per task, and it stays
editable**: once saved the box shows it with **Edit** (the same select and textarea, pre-filled,
saving through `review.manual.update`) and **Delete**, and a second save is refused by the daemon
rather than averaged in — one person twice is not two opinions. The rating counts in the task's
headline quality — the Tasks **Quality** column and the thread's *quality review* score line, whose
tooltip and denominator say when it is included (*Your rating*, or *N grades (… and your rating)*) —
and in the Analytics aggregate alongside peer grades, but never masquerades as the seven rubric
dimensions or as an agent reviewer; a mixed-authorship rating is kept but excluded from clean model
comparison.

⛔ **The project is the composer's first control, in its head row, not one of the pills.** It is the
only setting with no usable default — it decides the workspace, the branch and the policy every other
control inherits, and Send stays disabled until it is answered — so it sits beside the dialog's title
with the close button at the other end of the same row. On the pill row it read as one more remembered
preference at the far end of a line the eye has already left. ⚠️ **A pill's menu is portalled to
`<body>`, which makes it a sibling of a dialog's shade rather than a descendant**, so `.pill-menu`
sits above the shade's z-index and not merely above the page: underneath it, every dropdown in this
modal opened behind the dialog that owns it and read as clipped away (t354 → t356).

⭐ **Neither the pill row nor its buttons wrap to a second line — both scroll or overflow instead**
(2026-09-17). `.composer-bar`, the ordinary row of pills under the prompt, was `flex-wrap: wrap`: a
window narrower than that render's pill total, or a longer worker or project name shifting where the
row happened to break, folded it onto a second or third line at an unpredictable point — visually the
same "buttons are wrapping" complaint the Plan & Split and Debate rows had already been fixed for by
scrolling their table instead (`.composer-bar--plan`, `.composer-bar--debate`, above). The ordinary row
now takes the same answer: `flex-wrap: nowrap` and `overflow-x: auto`, so it is always exactly one line
tall regardless of window width or any single pill's label — `.pill` already caps a label at 22ch with
an ellipsis, so no pinned account or project name can grow the row on its own; a fleet with more pills
than fit on one line scrolls it, the gesture already asked of the two table variants beside it. `.btn`
carried no `white-space`, so a *button's own label* could separately wrap onto two
lines inside itself when `.composer-send`'s row ran short of room; `.composer-send button` is now
`white-space: nowrap` and the row itself `flex-wrap: nowrap`, so a button holds its label on one line
and the row overflows rather than folding one in half. The modal is also wider (`1020px`, up from
`860px` once `DelegateSplitPill` and model tags joined `.composer-bar`) so the ordinary Single Task row fits on desktop without scrolling, and `.split-pill` keeps `flex: 0 0 auto` in `.composer-bar` (shrinking only inside `.compose-assign-row`) so overflow never crushes the Delegate pill into `"O"`.

⛔ **The attachment picker lives inside the prompt it enriches, beside Send and the
schedule clock.** Those actions apply to all four kinds, in the order the kind pill offers them:
Single Task, Conversation, Plan & Split and Debate (and a `WorkflowShape` schematic diagram below
compares those four topologies). Single Task and Conversation carry `DelegateSplitPill` on the row to
enable delegation (`spawn_tasks`) and narrow allowed capability tiers/models up front. The same `[+]` attachment menu
(file, image, folder) is also offered by the thread composer at the bottom of the task view, so notes
into a live or resting task can attach files and grant folders directly (t527). ⚠️ That row
(`.compose-row`) is the one composer that *does* wrap, deliberately: the thread pane keeps it near
400px, its controls are fixed widths that reach ~240px with Linux fonts, and the box has a 150px flex
basis — when the two no longer fit side by side, Send drops under the box rather than the box shrinking
beneath the button (Linux CI, 2026-09-18: 133px box beside a 152px Send). At Windows widths nothing
wraps; the UI suite reads both states, since a horizontal overlap check alone would call a stacked
Send an overlap.
In Plan & Split the composer draws two labelled rows of pills, and this is decision D5. The first is
**Planner** — priority, dependencies, reuse, finish, worker, model and effort — which is what the
*planning turn* runs as. The second is **Executor**, plus a fan-out pill, which is what every subtask
it files inherits. "Plan with one model, build with another" is the case Plan & Split exists for, and
one row would have forced them to be the same. The kind pill starts the Planner row; the table scrolls
rather than truncating the executor's `Commit·Verify·Merge Branch` landing policy.

⚠️ Until t182 **every one of those controls was hidden** whenever the kind pill said Plan. That was
honest while a plan task was never dispatched — nothing would have read them — and wrong the moment one
is. A plan is a task like the other kinds at filing time, so it can now be scheduled
before it reaches the planner.

⚠️ The captions are not decoration. Two identical rows of pills with nothing to tell them apart is the
failure they buy, and it is worse than one row. The fan-out pill's number is written into the task's
**mandate**, so the number shown is the number enforced — never a second, invisible cap.

⛔ **The accounts named on the Each piece row are a gate, and they reach the pieces.** The Workers
control there is a multi-select; separate Model and Effort pills set per-account choices. It sets `workerIds` on
every piece — read by `chooseTarget` as a *hard gate*, so a candidate not on the list is discarded rather
than scored lower. Measured on t197: the row was sent, stored and validated, and `applySplit` read only
the singular `workerId` beside it — so every piece was filed with no constraint at all, went through the
ordinary dispatcher, and was handed the largest model in the fleet for work whose whole point was that it
was small. A setting that is displayed and then not read is worse than one never offered.
The executor assignment opens one panel with allowed-worker checkboxes and model controls. A concrete
pick from the full fleet pins its compatible worker. An explicit subset can retain a model and effort
per worker. **Auto Model** clears manual overrides and files any selected capability tags as
`childDefaults.modelTags`. **Account default** clears overrides and files
`modelPolicy: 'inherit'`.

**Worker and model** opens a shared `WorkerModelPicker` in New Task, the planner and organizer rows,
debate seats, the thread ledger and composer, quota handoff and the phone UI. Browsing an account only changes
the catalogue in the open panel. Choosing a model and effort, an account default, or an Auto Model
tier applies the assignment together. **Auto worker** offers scheduler routing. **Auto Model** asks
the scheduler to choose within the selected scope, with capability tiers and feature tags where the
workflow supports them. **Account default** uses the chosen account's configured model. The model
list prefers an account-specific catalogue over the adapter catalogue and omits effort where the
model declares none. Narrow screens scroll the worker choices horizontally and show effort or
tier options with a Back action. Escape closes the panel and returns focus to its trigger.

⚠️ **An effort is not drawn beside a model that has no levels.** `resolveModelChoice` inherits the
account's default effort independently of the model — right, and on `claude-haiku-4-5`, whose cost
model declares `effort_levels: []`, it rendered *Haiku 4.5 Med* for a flag the CLI takes and that
model ignores. The thread, the Tasks column and the dispatch itself all drop it now, and all three
drop it only where the cost model actually describes the model: an unpriced id says nothing about its
levels.

**Auto Model offers capability tags.** New Task only accepts an effort when a model is pinned or
the account default resolves to one with levels (`showsEffortPicker` in `lib/composerprefs.ts`).
A remembered effort hidden by Auto Model is excluded from the filed constraints (t811): the remembered level
survived a switch from a pinned model to *Auto Model (med)*, and t809/t810 went out as `med` +
`high`. `filedModelChoice` is what all three submit paths file, and `filedReassignEffort` does the
same for Reassign, Decide and the handoff picker: under an Auto choice, a level the pill is not
offering is never written.

⛔ **A model the router has not chosen yet is not named anywhere.** The Tasks list's Worker column
stacks the model under the account, and for a task that has not run it shows what the next dispatch
would ask for — but on an account with a `routableModels` allowlist there is no such answer:
`chooseTarget` scores each allowed model as its own candidate and settles it on the tick that
dispatches. The column drew the account default through the whole of `dispatching` — the seconds
spent claiming a worktree and running `prepare` — so a row read *GPT 5.6 Sol* and then *GPT 5.6
Terra* the instant its first run was recorded, which reads as the model being switched underneath the
operator (t336). It now says **router picks**, with the count of routable models in the tooltip, and
`ranModel` / `ranEffort` still win the moment a run has one (t743). ⚠️ The thread's model row had this right first
(*chosen at dispatch from N routable models*); the fix was to make the list ask the *same* predicate
— `routerPicksModel` in `taskview.tsx` — rather than to write the test out a second time, because a
row and the page it opens naming different models is its own bug. ⭐ **Before any account is chosen,
the row says what was filed (t760).** An Auto-worker task has no account to resolve against, so the
list cell was empty and the thread's model row said *CLI default*. Both now read the composer's words
from `autoModelLabel` — *Auto Model*, *Auto Model (High + Audio)* (the tags joined), or *account default* for inherit —
and the list's account cell reads *Auto Worker* (or the pinned account) via `workerCellLabel`.
⭐ **The composer files the pin it draws (t969 ← t986).** The remembered assignment can name an
account switched off since; the pill then reads *Auto Worker* (its label comes from the pinnable
list) but the old submit paths still filed the stored id, and the task waited for a disabled
worker. `livePin` (`lib/composerprefs.ts`) is the one test — a remembered id counts only while the
account is in `pinnableOf` (on, role can work) — and `NewTask` files and remembers model choices
against `pinId`, never `prefs.workerId`. The stored id is kept, so re-enabling the account brings
the pin back on screen. The daemon is the backstop: `checkConstraints(…, { switchedOn: true })` on
`task.create`/`plan`/`debate`/`update` refuses a disabled or retired pin; reassigning is not asked.

**The ledger shows the latest run's worker and model as read-only facts.** Its **Next assignment**
control saves the worker and model for the next dispatch immediately and shows the cache impact
beside the control. The reply composer stages a new assignment until **Reassign** is sent.
Tasks without a run show **Assignment**. An absent model policy means Auto, and tags can be stored
without an explicit `'auto'` policy. Only `'inherit'` requests the account's default.

⛔ **The Conversation kind hides two pills, and hiding them is what it means.** A conversation is
`Reuse` + `await human`, and both come from the kind rather than from the row: `resolveFinishPolicy`
and `resolveSessionSharing` answer `await-human` and `on` off a conversation task **above the project
and the fleet**, so a project set to `commit-and-merge` cannot land a chat. The composer therefore
draws neither pill — a control offering a choice that is not on the table is worse than a missing one
— and files the task with both fields on `inherit`, which is the value that keeps the kind answering.
The thread shows the same two as read-only facts.

⛔ **No *your call* card (t669).** A conversation rests at `idle` after an ordinary reply, and
the card that used to sit above the composer on each of those turns — Finish, Stop, Reassign, three
selectors and a message box — made a chat read as a form. Its controls moved to where the reply is
typed:

- **Stop beside Send** at `awaiting_human` as well as mid-run (`STOPPABLE`). Stop parks the task as
  `paused_user`; nothing is destroyed.
- **Complete beside Send** once the task is `paused_user` or `idle` (`COMPLETABLE`; also offered as
  **Mark done** in the Tasks row menu alongside `awaiting_human`). It is
  `task.resolve`, which releases dependents where Stop does not; the tooltip (`completeTitle`) says
  so. Over uncommitted files it arms once (*Complete anyway*) before it will release the workspace.
  With nothing typed, the primary button on a stopped task reads **Resume** and on a failed task reads **Retry** (`task.resume`, which clears hold reason and assignee to re-enter `ready`), while an `idle` task keeps **Send**; the
  *Paused by operator* banner that held Resume and Mark done is gone.
- **Worker · model · effort pills under the box** (`thread/Reassign.tsx`, `useReassignChoice`). A
  pick that differs from the task's pin draws the row in the accent, shows *undo*, and turns Send into
  **Reassign**: one `task.setWorker` write, then `task.message` with what was typed, or `Continue.`
  when nothing was — `task.message` is the only RPC that continues a resting task and it takes a text.
  A refused write (or send) is drawn under the pills as `.compose-assign-error`, never dropped — t777's
  Reassign was refused at the door and only the daemon log said so. On a failed task, explicitly picking Auto worker sets `userPickedWorker` so the composer enables Reassign.
  The worker pill passes `selectedWorkerId` to `PillSelect` rather than `workerId`: when an unpinned task ran on a worker,
  the dropdown checkmark and focus match that running worker instead of checking Auto, allowing the operator to click
  Auto to reassign back to the scheduler (t763). `PillSelect` invokes `onChange` unconditionally on pick.
  The pills are read-only while a run is live, because the pin decides the next dispatch. They start
  where the box does (`.compose-assign`, `padding-left: --compose-attach-w + --sp-2`, t673), not
  right-aligned under Send. ⛔ A pill whose pin is left to the scheduler (Auto worker, an Auto /
  account-default model, no effort) names what the latest run **actually** used — `ranOn`, the
  session's or run's model, the session's effort — rather than reading *Auto model* under a thread
  that ran on Opus (`pillLabels`, t674). Only while the selection is untouched and the selected
  account is that run's: a reassignment that has not run yet keeps saying Auto, because the previous
  account's model says nothing about the new one's. When a task carries an explicit concrete model
  (and optional effort) pin without a `workerId` — such as a model-only pin filed by `task_split` —
  `pillLabels` and `AssignPills` show that pinned model and effort beside *Auto worker* rather than
  hiding it behind *Auto model* (t1548).
  The combined assignment picker browses enabled accounts and their catalogues. The Auto worker
  summary can show the latest run's worker and model prefixed with **Auto**, while opening it
  highlights the scheduler route. Direct model and effort picks stage a single next-run
  assignment. Auto Model tags must coexist on one routable pair (`unavailableAutoTags`,
  `tagsRoutable`), and a saved tag that lost its last pair stays visible with an explanation.
  A composer choice saved as `modelClass` is read back as that tag (`readByWorker`).
- **Delegation controls at the end of that row** (`thread/DelegatePill.tsx`, `DelegateSplitPill`), on
  work tasks and conversations. Rendered as a compact split pill (`.split-pill`: `ON`/`OFF` toggle beside
  `Delegate ▼`) inside `.compose-assign-row` (`flex-wrap: nowrap`) so the pill row stays single-line and
  ellipsizes when narrow, with errors/hints rendered below via `DelegateNotice`; the dropdown selects which
  capability tiers (`allowedTiers`) and concrete models (`allowedModels`) the agent may use when calling
  `task_split` (showing each model's configured tiers), with an empty selection allowing all tiers or
  models respectively. ⛔ Unlike the pills beside it, it is **authority applied at once**, not a next-run
  choice: `task.update { delegationPolicy }` writes `spawn_tasks`, `allowedTiers`, `allowedModels`,
  and rotates `delegationToken`, and turning it on past a parent that cannot delegate comes back as a refusal
  under the row. ⚠️ While it is on and the next-dispatch worker's adapter has neither MCP nor CLI tool helper
  (`agentCli`), a hint under the row says the agent cannot file splits by tool and to send `/delegate` for
  written-out pieces instead (t706, t1289). See `docs/mcp.md` §3.1.
- **Slash commands become a chip as they are typed** (`shared/commands.ts`, t704). A `/` at the
  start of the box opens the command menu (Enter or Tab picks the first); `/delegate ` turns into a
  **[Delegate]** chip in front of the box, and Backspace at the start of the box takes the chip off
  and keeps the words. ⛔ The command is sent as `task.message { command }` and stored as the
  message's `event` — the bubble draws its chip from that (`.msg-command-chip`), never from the text,
  because a person's own typed message is never reinterpreted. A chip alone is a message: the
  daemon reads it as *what you have just been discussing*.
- **Send / Queue split button in the thread composer** (`TaskThread.tsx`, `SplitButton.tsx`). Unless
  `Reassign` (worker/model/effort changed while resting) or empty-box `Resume`/`Retry` is shown, the
  primary composer button is rendered as `.compose-send-split` (`SplitButton` with `tone="primary"`,
  `align="right"`, and `<ChevronDownIcon />`): while running, **Send**'s menu hint follows the live
  session's adapter capabilities (`streamPrompts === 'once'` queues cleanly for the next turn;
  `promptDuringTurn === 'queued'` pauses and resumes the same conversation; otherwise it delivers
  into the running turn without cancelling). Mid-turn human replies preserve preceding thinking steps
  even after `agent`/`system` messages (`buildThreadItems` gated on `liveRunStartedAt`), evicted steps
  attach to the first non-empty activity chunk rather than double-counting on the live tail, and an
  empty live tail following an earlier chunk reads *Continuing…* (t1712). Picking **Queue** calls
  `task.message { delivery: 'queue' }`, leaving any running turn uninterrupted (`deliveredAt: null`),
  showing a `Queued` badge (`.msg-queued`) in `.msg-meta` on queued follow-ups below the active
  turn (`activity-live`) and any completed reply until delivered (`buildThreadItems`, `task_messages.sort_order`),
  and delivering or requeuing automatically as soon as the active turn completes (keeping the delivered
  prompt below the prior turn's reply in thread history). Pressing **Send** while non-folder follow-ups
  are already queued drains them together with the new message in FIFO order, and follow-ups queued
  while landing is in flight requeue once landing settles.
- **The send-outcome hint clears itself once it stops being true** (`outcomeHintStale`,
  `lib/composeoutcome.ts`, t673). *Queued — same thread, same session where it can.*, *Queued — waits
  until the current turn finishes.* and *Delivered into the running turn.* used to sit under the composer forever: the requeue they describe resolves
  on a scheduler tick the composer does not watch, so nothing ever cleared a hint the task's own
  status had already moved past. `Compose` now records the task's status at the moment it sets
  `outcome` and drops the hint the first time `task.status` differs from that recording.

⛔ **What is left above the composer is the settle strip, drawn only when it has something to say**
(`Decide`, `.decide--strip`, no frame, no head; indented by the composer's square `[+]`,
`--compose-attach-w`, so it starts where the message box does, with buttons a step smaller than Send — t672):
**Commit ▼** and **Land ▼**, decided by git rather
than by the task — `task.pendingWork` reads the workspace; `hasDiff` counts **uncommitted** files only,
because an unlanded commit is already safe on the branch. The two are **independent**, and both can be
drawn at once — see `settleControls`. While a task is actively orchestrating subtasks
(`isTaskOrchestrating`: open or actively landing children, or an armed `subtask_brief_alarm`, t1767),
**Land** and **Retry landing** are hidden so partial mid-orchestration work is not landed out from
under in-flight subtasks, and return automatically once they settle and the alarm disarms. Then *Resolve & retry* and *Retry landing* after a failed landing
(Resolve & retry hands the repair to the worker the pills name; automatic one-shot Resolve & retry on
failed landings is toggled in `Settings → Fleet settings → Auto resolve & retry failed landings` via
`Settings.autoResolveRetry`, t1505; directory-access request handling is toggled in `Settings → Fleet settings → Directory access requests` via `Settings.directoryAccessMode` (`Confirm` default vs `Trust (auto-approve)`), t1606; all four settle buttons disable while
`task.landing` is true as well as during local `busy` RPCs so navigating back or background landings
leave them unclickable until landing settles), and one short `.decide-note` each for
what protects work: the uncommitted-file count Complete would release (*⚠️ 3 uncommitted files — press
Complete again to complete anyway* once armed), a workspace that could not be read, a refused commit or
landing, and how many tasks wait on this one. Each button's full explanation is its `title`. ⛔ **The
▼ level menus answer to where the task's work sits**: on the trunk the merge level and the
pull-request level are not offered, and the Land fallback is push rather than the merging fleet
default (t583).

The Tasks table hides Type along with From and Quality below an 850px table container, giving
the title the width those fixed columns would otherwise consume.

`QuotaDecide` keeps preemption, quota holds, and general task holds (t868) in a framed card above the
composer, with the older button-beside-paragraph rows (held `ready` tasks surface their hold reason, offer one-click **Probe** for held-out accounts, and the gate override). ⛔ **It has no Reassign of its own (t938).** It had a second worker/model/effort picker and a *Message to send with the reassignment* box, beside a composer that already had both. Reassigning is the composer's: the pills under the box choose the next run, a changed pick turns Send into **Reassign**, and what is typed goes with it as `task.message` (`Continue.` if empty), which requeues a `paused_quota` task itself and rides along undelivered into a `ready` one behind the gate. The card only points there, and its line turns accent-coloured (`data-armed`) once the pills differ from the pin, as the pills do (`ReassignChoice.changed`, passed in as `choice`). During a quota preemption warning, a titled group shows the three choices that
take effect when the countdown expires, each button beside its own explanation. Immediate actions
sit below a separate heading. `Hand off & reassign` offers destination worker, model and effort;
  the worker list excludes the preempted account. The operator must choose a destination explicitly,
  including if that destination is Auto; pressing the button while it reads *Choose destination…* sends nothing and
  says so. ⛔ The standing choice (and the saved destination) is drawn pressed (`aria-pressed`), never `disabled`
  — t918: Hand off & pause, the default, and Hand off & reassign both read as dead controls.
  The model and effort are
saved with the timed choice and applied atomically when the handoff finishes.
If the vendor refuses the turn on quota during the warning or wrap-up, the reassignment applies
immediately rather than stranding the task on the exhausted account.
⛔ A reassigning hand-off goes **straight to `ready`** (`redirectHandoff`, t762), never through
`paused_quota`: that detour drew this card's paused state for one tick and came back as *"the quota
window has reset"*, which it had not. The wrap-up ends as soon as the agent has called `handoff`
**and** its turn has ended (`settleWrapUp`), else at the two-minute deadline the prompt now states;
the slot is released before the task is queued. The thread reads *Preempted … wrapping up until
HH:MM, then moving to X* → *Rescued …* (once) → *Back in the queue for X* → *Worker switched*.

⛔ **Neither Commit nor Land ends the conversation, and neither writes a level.** Both used to write
the chosen level onto the task, which took it out of `isOpenConversation` for ever — so pressing either
one, once, turned a chat into an ordinary work task that the next `task_complete` would complete. Only
**Complete** and **Stop** end a conversation. Press Land as often as there is something to land; each
press leaves the thread open on the next numbered branch ([`landing.md`](landing.md)).

- **Commit ▼** — uncommitted files. The ▼ offers the finish ladder minus `await-human` (which is
  what the conversation is already doing) and `custom` (an instruction about the project's own finish,
  not about this commit). The agent is asked — in the same session, so it still has the context — to
  commit and then land on the level picked, by calling `land_work`; on an adapter with no MCP it is
  asked to say the commit is ready and stop, and ⭐ **the tool lands it itself when the turn ends**
  (t581, `tasks.land_after_turn` → `landAfterCommitTurn`). `commit-only` asks for the commit and
  no landing. ⚠️ It asks rather than commits because the daemon never authors a commit; see
  [`landing.md`](landing.md). ⛔ **And a press that would re-ask for a commit already made is
  refused**, naming **Land** instead: t578's second press spent a whole turn asking its agent to
  commit work it had committed twelve seconds earlier.
- **Land ▼** — commits the landing target does not have. ⛔ **Two controls, not one
  that changes meaning:** committing costs a turn and landing does not, so `task.landConversation`
  lands the branch itself — rebase, the project's checks, merge — through the same `decideFinish` bar
  a first completion meets, and the thread comes back open on the branch it names. Its ▼ offers only
  the levels the tool acts on (`policyLands`: merge, push, pull request), because landing under
  `commit-only` would be a button that does nothing. ⚠️ It refuses while a turn is running — the
  agent is editing that tree — where `land_work` does not, because there the agent is blocked on the
  tool's own reply. This state used to have no button at all: Commit had nothing to ask for and
  *Retry landing* is drawn only after a landing has already failed. ⭐ **It no longer waits for a
  pristine tree** (t581, 2026-09-20). The condition was `!hasDiff && unlandedCommits > 0`, as though
  *something to commit* and *something to land* were alternatives; t578's operator had asked its agent
  to keep backups of the renders it was replacing, the agent rightly left those two untracked
  directories out of its commit, and from then on Land was never drawn over the squashed commit on the
  branch — leaving Commit as the card's only control, re-sending its instruction on every press. Both
  are drawn now, because both are true, and `settleControls` in `lib/finishlevel.ts` is where that
  decision lives so a test can reach it. ⛔ **No tree on the branch is not
  nothing to land** (t481, 2026-09-16): where no pool member has the branch checked out,
  `landConversationWork` borrows a free one (holder `land:<task>`), checks the branch out, lands and
  cuts the next branch there, then parks and releases it — the way *Retry landing* always has.
- ⭐ **Both are buttons with a second answer behind a ▼ — `SplitButton`, not a picker** (t283).
  They shipped as `SettingButtonSelect`s: the dark rounded control with a ✍ on it that every
  *setting* in this app wears, in a column beside a green Finish and a red Stop. The one row on the
  card that spends a turn was the one that did not read as pressable, and a picker has no default
  action — pressing it could only open a list. Now the main half acts and the ▼ chooses, Commit in
  `--warn` and Land in `--primary` (never `ok` or `danger`: those two are spoken for on this card).
  The ▼ half is a `Pill` wearing the button's colour, so the portal, the flip and the arrow keys are
  the same code every other menu uses.
- ⭐ **The level it starts on is the task's, else the project's, else the fleet's** — `defaultLevel`
  in `lib/finishlevel.ts`, and the button's tooltip says where the answer came from. ⛔ Deliberately **not**
  `resolveFinishPolicy`, which answers `await-human` for a conversation above every other tier: that
  is right for what happens when a task finishes on its own and useless for the button whose purpose
  is to overrule it. Before this the controls had no value at all, so their menus opened on the first
  level of the ladder — `commit-only` — and a project configured for commit·verify·merge was offered
  the one level that leaves the work on the branch. ⚠️ Where the tier below asks for something the
  button cannot do (`await-human`, `custom`), Commit falls back to `commit-only` rather than to the
  fleet default, because merging a trunk on behalf of a project that asked for a person is the
  expensive direction to be wrong in; Land falls back to `commit-and-merge`, because a Land that does
  not land is nothing.
- ⛔ **"I could not look" is not "there is nothing there".** When the measurement fails the Commit
  control is still drawn, carrying the reason. `pendingWorkFor` looks in three places, and the third
  is why: a conversation's claim on its workspace is released when its session ends, while the
  worktree keeps the branch **and every uncommitted file on it** — so the pool member that still has
  the branch checked out is searched by name (`workspaceOnBranch`, `unclaimed: true` on the answer).
  Without it, t280 rested with eight uncommitted files in ws2 while its own hold reason said *"use
  Finish, Stop or Commit below"* and no Commit was below. ⭐ And a branch **no worktree** has checked
  out is a reading, not a failed look (t1297 ← t1271): uncommitted files live in a tree, so it holds
  none, and its commits are counted from the refs (`branchCheckedOutAnywhere`, `commitsOnlyOn`) —
  zero draws nothing, more draws Land. Only a tree outside the pool, or git failing, still warns.

⛔ **A pill's menu is rendered into a portal at the document root, positioned by `lib/menuposition.ts`.**
It used to be an absolutely positioned child of the pill, which every scroll container between it and the
page could clip — and the Plan & Split row *is* one, because `overflow-x: auto` makes a box a scroll
container in both axes. Its menus were cut to a few pixels tall with their options unreachable. Out at
the root nothing can clip it; the placement flips **above** the pill when the window has no room below,
which is the ordinary case for a composer sitting near the bottom of the window.

⭐ **A task's thread says which kind of task it is, and a subtask says whose plan it belongs to.** The
facts column carries `type` (`Single Task`, `Plan & Split`, `Conversation` or `Debate`) first, because it changes what everything under it
means; `parent`, for a piece of a split — ⛔ **lineage is not a dependency**, the edge points the other
way, so neither the `depends on` nor the `blocks` list can ever name it; `children`, with how each one
turned out, failures included; and `executors`, which reads back the accounts and models the Executor row
set, resolved exactly as `applySplit` resolves them. A child also carries `planned` above its `worker`
picker: the worker and model its plan filed it with (`plannedAssignment`), kept apart because moving a
child rewrites the picker and would otherwise erase what the plan chose (t353).

⭐ **`landing` is a status word, not a status** (t353). While `landTask` is rebasing, verifying and
merging, the daemon sets `landing` and live `landingProgress` on every task it sends
(`landingstate.ts`, applied once in `events.ts` `emit` and on `task.list`/`task.page`/`task.get`),
and `statusLabel`/`statusToneFor` show it in the table, the thread and the phone. The thread's live
landing bubble, sidebar `landing` fact, status tooltip, disabled `Decide` tooltips, and phone task
header format `landingProgress` (`formatLandingProgress` in `src/shared/tasks.ts`) so queued check
slots name the project, task, and command holding the queue plus elapsed time. ⛔ It is never written
to the row: a landing belongs to one process, and a stored `landing` would outlive a daemon that died
mid-merge.

⭐ **`idleSince` is the same kind of fact for a turn that ended** (t950 ← t946). A running task whose
turn ended without `task_complete`/`await_human`/`ask_human` stays `running` for the idle-turn grace
window, while the session's own stream already says *Turn finished*; the pane used to animate *working*
throughout. `daemon/idlestate.ts` sets `idleSince` (same `withTransient` path as `landing`), a prompt or
a mid-turn stream record clears it, and `statusLabel` reads **turn ended**, `isWorking` is false and the
thread's live tail drops its animation (`turnEnded`, `taskview.tsx`). Landing and grading still win.

⛔ **The ledger's *wants* / *waiting on* row is a status, not a transcript** (t958 ← t946). `holdReason` once carried an agent's whole last message (t946: ~3,000 characters); the thread already shows those words. `parkForHuman` bounds what it stores to `HOLD_GLANCE_CHARS` and the idle-turn hand-over passes only its lead or the CLI's own question. The reader bounds too (`holdGlance`: 280 in the ledger, 140 in the peek, whole text in the tooltip), because stored rows predate the writer's limit; the row scrolls past 7.5em as a backstop. Draw `holdGlance`, never `holdLine`, on a surface that is not a table row.

⛔ **The title column takes the slack at every width.** `.tbl--tasks` has a fixed column budget:
ID, type, worker, active time, price, status and actions keep compact widths, and title receives what
remains. Type uses the thread's label and sorts by it. Responsive `@container task-table` rules are
computed dynamically from the checked columns (`src/renderer/src/lib/taskcolumns.ts`), reserving
`160px` for Title when enabled: unchecking columns immediately frees width for the remaining ones.
Secondary columns yield in order (`created` → `updated` → `from` → `quality` → `kind` → `dep` →
`took`); with all 12 enabled, `created` yields at `1139px`, `updated` at `1043px`, `from` at
`947px`, `quality` at `873px`, `kind` at `779px`, `dep` at `663px`, and `took` at `601px`. This is
a deliberate change of viewpoint, not a change to the operator's Columns preference — the **Columns**
menu marks any checked column currently hidden by width with a CSS-driven `narrow` hint, and
toggling/saving preserves canonical `<colgroup>` order. A long model id ellipsises inside Worker
rather than widening the table. ⚠️ `taskLabelShort` bounds the payload (a title is the prompt and
can be paragraphs), while CSS decides where its visible ellipsis belongs.

⛔ **A fixed column budget means no cell may size itself to its own content, and a date is wider on
some machines than others.** `Created` and `Updated` were drawn over `Status` on a 12-hour locale
(t376): `Sep 11 11:45 PM` does not fit a width set against `Sep 11 23:45`, and under `table-layout:
fixed` the overflow paints on the neighbour instead of widening anything. The stamp is therefore
rendered as two nowrap spans — `whenParts` in `lib/format.ts`, `Stamp` in `Tasks.tsx` — inside a
wrapping cell, so a narrow column costs a second line and never a collision, and neither the date nor
`11:45 PM` is ever broken mid-value. Today's stamp has no date and stays one line. While a task is
`running` or `assigned`, the `Updated` cell (and the `updated` sort) incorporates live in-memory
agent activity — `lastActivityAt` derived on read from the daemon's peephole plus any newer
`task.activity` timestamp streamed since the last fetch (`effectiveTaskUpdatedAt` in
`src/shared/tasks.ts`, `taskUpdatedAt` in `src/renderer/src/lib/taskview.tsx`) — so active progress
moves the stamp without writing `tasks.updated_at` in SQLite on every step or re-triggering
`updatedAt`-gated workspace/diff reads. Once a task leaves `running`/`assigned`, `lastActivityAt`
returns `null` even while the peephole tail is retained, so settled rows show `tasks.updated_at`.
⚠️ The L3 suite
measures both halves of this: that nothing overflows or reaches Status as rendered, and that the cell
still has room for the widest single line a 12-hour clock can draw, measured in the cell's own font
rather than assumed from the machine running the test.

⛔ **And the heading has to fit too, which is a separate measurement from the cell.** A column sized
for its values can still be too narrow for its own label: the headings are uppercase with 0.06em
tracking and the **sorted** one carries an arrow, so `TOOK ↓` needs 42px where *4m 12s* needs far less.
It was given exactly 42 — a zero-pixel fit, which folded into two lines on the operator's display and
not in the suite (reported 2026-09-13), and a folded heading makes the whole header row two lines deep.
⭐ Measuring every heading found three more already overflowing silently onto their neighbours, the
same fault as the dates above: `FROM ↑` needed 44px in 28, `DEP ↓` 32 in 26, `QUALITY ↓` 59 in 42.
Headings on this table therefore never wrap (`white-space: nowrap` on the cell, not only on the sort
button — `ACTION` has no button in it), the widths are the measured need plus padding plus a margin,
and the L3 suite clicks **every** heading and reports `[label, needs, room]` on a passing run so the
next rename can read its margin off the output.

⛔ **Every column of the task table sorts, and two kinds of column sort in two different places.**
`seq`, `title`, `status`, `quality`, `created` and `updated` are real columns: SQLite orders them and
the pager slices the result. `kind`, `from`, `worker`, `dep`, `took` and `price` are **derived on read** —
active time is folded from a task's runs minus every stretch spent waiting on a person, a price is
this task's share of an account's billing window, and type distinguishes two plan shapes — so no
`order by` can name them, and `pageTasks`
loads the whole filtered set, orders it and slices afterwards (`DERIVED_TASK_SORTS`). ⚠️ Ordering a
page by a number the database could not see would drop and repeat rows between pages, which looks
exactly like data loss. A name column opens A→Z and a measurement or status opens highest/most-active-first (`↓`); `null` sorts
last in **both** directions, because unpriced is not free and ungraded is not zero. `status` orders by semantic activity/attention rank (`TASK_STATUS_SORT_RANK` / `TaskStatus::sort_rank`), not alphabetically: descending (`Status ↓`) shows `running` → `assigned` → `landing_queued` → `cancelling` → `ready` → `awaiting_human` → `waiting_workers` → `paused_user` → `paused_quota` → `blocked` → `scheduled` → `idle` → `failed` → `cancelled` → `completed`, with `Status ↑` reversing that order.

The Rust daemon derives the **Took** column and the thread's agent time from recorded work runs.
The clock pauses during a linked question or approval and resumes when the wait ends. Rust
`task.page` sorts by total active time at the request's timestamp before taking the page, with
untimed tasks last in both directions.

⭐ **The task table's ID is fixed; its other columns are an operator preference.** The **Columns**
menu keeps the choice in guarded `localStorage`, scoped to the display like the task filters and page
size. It starts with every optional column shown, and an absent, malformed or old value does the same
so a browser preference cannot silently hide information. The ID stays because it is the compact,
stable reference shared by the table, the thread and row actions.

⭐ **The list comes back to the page you left it on, and the composer comes back with what you
typed in it.** Both were lost for the same reason: opening a task replaces the table with the thread,
which unmounts everything under it, so `← Tasks` mounted a fresh list on page 1 and a fresh, empty
composer. Neither is route state — there is no URL here — so both are held in `localStorage`.
⛔ The page offset is stored against a **signature** of what is being listed (project, buckets, sort,
direction, page size, trimmed search) and is ignored the instant any of it differs: the table already
resets to the first page when a filter changes, because page 4 of a filter with one page draws an
empty table under a chip reading `Done 3`, and a remembered offset has to obey the same rule.
⛔ The composer's memory is a **scratch**, and auto-filing half a sentence would put work in the fleet's table nobody asked to create. It holds
the prompt, the prerequisites, the schedule and the ids of attachments that were already uploaded;
it deliberately does **not** hold preview bytes, because one downscaled screenshot is over a megabyte
of base64 against a ~5 MB budget and evicting the prompt to keep a thumbnail gets the trade backwards
(a restored attachment shows its name instead). The Tasks page opens the composer already if a
scratch exists — a remembered prompt behind a collapsed button is the same as no memory at all — and
**Cancel** clears it, so what was typed is closable rather than immortal. The pill row is a different
memory: `composerprefs` is how this operator files *every* task, the scratch is the one they are in
the middle of.
⛔ The **thread's reply box** has the same memory, per task (`replydraft.ts`, t979): text, the slash
chip and attachment ids are written on every change under the task's id, restored when the thread
opens again, and removed when the box is emptied or the message is sent. Nothing but those two ends
it, and each task keeps its own, because a reply is a message to one agent.

⚠️ The first kind option is **Single Task**, not *Task*. Beside *Plan&Split*, which files several,
plain “Task” read as the category rather than as one of five shapes.

### The Debate row, and the three notices under it

⛔ **Two rows, like Plan & Split, and the split means the same thing.** The first is **Organizer** —
priority, dependencies, finish, worker, model, effort — which is what the *arbitrating* turn runs as,
because a debate task **is** its organizer. The second is **Seats**: a seat-count pill (2–5, which is
also the fan-out cap the task is filed with, so the number on the pill is the number that will be
allowed), a round-budget pill (1–5), an exchange pill (*Verbatim* or *Organizer's digest*, decision
D4) and the **roster**.

⛔ **The roster is not `ExecutorRouting`**, and the difference is the whole feature. That control
answers *which accounts may run a piece* — a closed list the scheduler picks from — and reusing it
would let three seats land on one account and still be called a debate. The roster answers *who sits
in seat 2*: an ordered list, one row per seat, each naming exactly one account, model and effort. A
duplicate triple is allowed, because a homogeneous debate is a thing a one-account operator may want.
⚠️ **Send is disabled until every seat names an account this fleet has** — filing a half-roster would
leave an organizer blocked on seats that were never filed, which is a task nothing can ever release.
⭐ When the preview reports **one model family** in every seat (`adapterSpread === 1`), each seat
row gains a **Lens** field — an evidence base that seat examines first, never a position to hold —
because prompt-level diversity is the only diversity left to buy there. With two families in the
room the field is not shown and a lens typed earlier is not sent: the roster already bought its
diversity, and an assigned role would re-introduce the penalty published work measures for one.

⛔ **The organizer's account picker is sorted by the fitness this fleet has measured, and says so.**
Published work finds a judge is what makes a diverse roster pay off, and that judges favour their own
generations — so the hint names the adapter beside the score. ⚠️ Advisory, never a gate: a weak
organizer is not refused, and an account with nothing measured keeps the fleet's own order, because
`null` is unknown and not a zero.

⛔ **Three notices sit between the settings and Send, and every one of them carries its basis**
(`src/renderer/src/lib/debatenotice.ts`). *Heterogeneity* is counted on the **adapter**, so two Claude
models read as one family. *Cost* comes from `task.estimatePreview` as a multiple of the same question
asked once, with `n/a` — never `$0.00` — where nothing could be priced, plus a fourth notice when the
fleet cannot run every seat at the same time (said out loud, never silently corrected). *Diminishing
returns* names what the literature found past 3–4 seats and rounds, that **none of it was measured on
this fleet**, and ⭐ the honest caveat: several published results find debate does not beat one strong
agent at the same token budget. That sentence is on the screen where the money is committed, and it is
the reason this feature can be trusted.

### The Plan rows carry one MCP notice (t706)

A planner files its pieces with the `task_split` tool, which only MCP-capable workers have
(`lib/plannernotice.ts`, pure and L1-pinned like the debate notices). Pinned to a worker whose
adapter lacks MCP — or on Auto with no MCP-capable worker in the fleet at all — a caution under
the Plan rows says the split cannot be filed by tool and points at the Workers table, where the
capability badge lives. ⛔ Advisory, never a gate: on the Debate row's rule, a fleet with no
MCP-capable worker still files. Unknown stays silent: a warning drawn from an adapter list that
has not loaded yet is a warning about nothing.

### The debate board

On the organizer's thread, above the messages: one column per seat, one row per round, the
organizer's own words between rows, and the verdict in the header once one has been chosen. ⛔ Every
cell is agent output, so it is **text** parsed by [`lib/markdown.ts`](../src/renderer/src/lib/markdown.ts)'s
closed subset — no raw HTML, no `dangerouslySetInnerHTML`. A debate is the one screen in this app
where several untrusted agents' words sit beside each other, which makes that rule more load-bearing
here, not less. Each position begins with a compact metadata table containing the confidence the
seat stated in its prose, or **Not stated** — it remains text rather than being normalised into a
number the system cannot justify, and its accent colour distinguishes metadata rather than grading
the claim. ⚠️ **Unresolved citations only**, beside the seat's name: a list of every path that
did resolve is a wall of text saying nothing happened, which is how a report stops being read. It is
a report, never a penalty.

⚠️ The **verdict card** is an ordinary `choice` question (origin `debate`), so it appears on the
Attention bar and is answerable from the phone, because `Question` already is.

⚠️ A subtask is marked in the task table with **➥**, not a `└`. A box-drawing corner claims to join the
row above it, and this table is sorted by whatever column the operator picked — one click on Updated and
the corner points at an unrelated task. The marker says *this belongs to something else*, which is the
only thing the row actually knows.

⚠️ `Conversations` is **one table, two scopes**. History lists work sessions across the fleet, and
the project tab lists work sessions and their task timelines for that project. The daemon derives
both from sessions and runs, including work sessions that never recorded a run. There is no
fleet-wide Resources table because each project's Settings already lists its pools.

The scratchpad card's explicit **Complete** button (before **File as task…**) and its **…** menu item **Mark completed** both write the same `* Completed` marker as its status pill. A scroll inside any portalled pill menu must leave its size and position alone; only scrolling the anchor's ancestors or resizing the window calls for repositioning.

## 4. Renderer-side logic lives in `lib/`, and is unit-tested

⭐ **The reason this directory exists:** the UI suite's worker has no credentials, so nothing it files
ever runs — any check against a session id, a token count or a quota delta passes against an empty
list. Logic extracted into a pure function under `lib/` is provable at L1 instead.

| Module | Holds |
|---|---|
| `daemon.ts` | the RPC/event client |
| `conversation.ts` | conversation grouping and outcome, as a pure function |
| `taskview.tsx` `threadview.ts` `fleetcard.ts` `fleetcounts.ts` | derived view state |
| `format.ts` `modelname.ts` `agenticon.ts` | display formatting |
| `live.ts` | `showsLiveOutput(status)` — which statuses get a peephole |
| `streamview.ts` | `mergeStreamLines(rows, line)` — one `session.stream` event folded into a live view. ⛔ Keyed on `seq`, because the backfill and the live feed **always** overlap: a pane asks for `session.streamlog` and starts receiving events in the same breath, so every line published in between arrives twice |
| `diffline.ts` | `patchLineKind(line)` — how a patch line is classified for display, from its **first character and nothing else** |
| `sidebyside.ts` | `splitPatch(patch)` — a unified patch as two-column rows. ⚠️ The pairing is **positional**: a removed run and an added run are zipped top-to-top and the surplus stands alone, so a line that moved across a large edit can sit opposite an unrelated one — which is what the single-column view beside the toggle is for |
| `notify.ts` | `notifiableTransition(before, task)` — when a task's movement is worth an OS notification. ⛔ A *transition*, never a state: first sight is always silent |
| `menuposition.ts` | where a pill's portalled menu goes: flip above, clamp to the window, never clip |
| `newproject.ts` | the add-project wizard's step blockers, its creation plan, the template signature, and what a finished clone decides (`applyClone`) |
| `prefs.ts` | saved views, fleet collapse and density (wide/narrow/single, t1136), page size, **which page of the list you were reading**, and which diff layout you read patches in (localStorage) |
| `uisettings.ts` `zoom.ts` | tray/Enter behaviour, colour theme, **keep-awake** and zoom, mirrored from main's `ui-settings.json` |
| `pasteimages.tsx` | paste-to-attach; downscales to 1568px (PNG, falling back to JPEG when needed to stay under 2.5 MB), handles empty-MIME file pastes, and uploads one attachment per call |
| `composerprefs.ts` | what the composer was last set to — ⛔ **last-selected beats inherited**, and model/effort are keyed **per account** |
| `scratchpad.ts` `mdhighlight.ts` | the scratchpad as cards — parse/serialize (round-trip exact, separators ignored inside fences), the card operations, `* New` / `* Filed t###` / `* Sent t###` tags and what is folded — and markdown source as coloured tokens whose texts concatenate back to the line |
| `replydraft.ts` | what is still half-written in a task thread's reply box, per task id (t979) — same rules as the scratch |
| `composerscratch.ts` | what is still half-written in the composer — ⛔ a **scratch, not a draft**: no task row is filed |

**Notifications are a window preference too**, for the same reason: `notifications` lives in
`ui-settings.json`, the renderer decides *when* (it already holds the fleet state) and main decides
*whether it can* (`Notification.isSupported()`) and owns the window a click raises. ⛔ Only three
transitions fire one — `awaiting_human`, `completed`, `failed` — and only as a change, because
attaching to a daemon that has been working while the app was closed would otherwise fire one per
resting task.

⚠️ `UiSettings` is **separate from fleet `Settings`** on purpose. Those live in the daemon's database
and change what the *scheduler* does; these are read by the main process and change what the *window*
does — including whether closing it leaves the daemon running, which main must decide when the daemon
is not answering.

**Appearance is a window preference:** Settings → App behavior and the left-bottom `SidebarThemeSwitcher` share System (the default), Light and Dark (`ui-settings.json`), and the Tauri host syncs `set_theme` to match. System follows live OS light/dark changes. The Light appearance (explicit or via System in OS light mode) is two-tone: `.sidebar` keeps the dark palette and `color-scheme: dark`, while the workspace, chrome, modals and popovers use the light palette. `TerminalPane` re-reads `--color-bg`/`--color-text` when the theme or OS preference changes.

**Keep this computer awake** (`preventSleep`) is the one switch on App behavior that **defaults to
on**. Main holds a `powerSaveBlocker('prevent-app-suspension')` while it is set, started at launch as
well as on change — the machine it matters most on is a host left running to take work, which nobody
opens the settings panel on. ⚠️ It asks the OS not to *idle*-sleep; it does not force the display on
and cannot override a closed lid, a deliberate Sleep or a flat battery. ⛔ Per-install, like every
other `UiSettings` field: driving another computer's fleet, the setting that decides whether the run
survives the night is the one on **that** computer, read by switching to it in the picker.

### The Session TUI tab is two things, because a dispatched agent has no terminal

⛔ **There is no screen to mirror, and none can be made.** Work runs on the `stream` transport
because `--print` refuses to start under a pseudo-terminal (`docs/adapters.md`), so a dispatched
session's output is a machine protocol on a pipe. The tab therefore draws whichever of two things is
true of the session in front of it:

- **`pty` session** — `TerminalPane`, the real CLI screen over xterm.js, with *take the keyboard*.
- **`stream` session** — `SessionStream`, the decoded records as rows, and it says on screen that it
  is not a terminal. Beside it, **Open a real terminal** (`session.attach`) starts the CLI itself in
  the same workspace holding a **fork** of the conversation — always a fork, even when it is resting.
  ⛔ `spawnSession`'s resume path reuses the *same row*, so a resumed conversation would come back
  marked `pty` while still reading `purpose: 'work'`, and `warmSessionFor` would then offer the
  terminal a person is sitting at to the next dispatch. ⚠️ Two processes, one worktree: the pane says
  so rather than implying otherwise.

⛔ **The keyboard switch is not offered on a pipe session, and that is a bug fix.** Measured
2026-09-13 on claude 2.1.270, raw keystrokes into `--input-format stream-json` stdin corrupt the next
message and **exit the CLI 1** — so *take the keyboard* on a dispatched task ended the run on the
first character. `writeSession` refuses it in the daemon too, because the RPC is reachable from a
paired desktop. Talking to a running agent is the thread composer, which delivers into the live turn.

## 5. Styling

`styles/tokens.css` supplies the desktop and phone palettes, type scale, spacing and component
radii. The UI uses tonal surfaces, fine borders and compact command-style selection panels, drawing
on the [Raycast](https://github.com/VoltAgent/awesome-design-md/blob/main/design-md/raycast/DESIGN.md)
and [Vercel](https://github.com/VoltAgent/awesome-design-md/blob/main/design-md/vercel/DESIGN.md)
analyses in Awesome DESIGN.md. Warmstart's own palette uses blue for actions and selection, with
semantic status colours for quota and task state.

- **Type scale.** Metadata 11px, dense rows 12px, body 14px, section headings 16px and page titles 22px.
- **Selection and focus.** Use `--color-selected` for selected rows and tabs, `--color-accent` for the
  focus ring, and reserve `--shadow-menu` and `--shadow-modal` for layered surfaces. Keep desktop
  actions content-sized and use 44px touch targets for phone pickers and primary actions.
- ⛔ `color-scheme: dark` is load-bearing, not a formality. Without it the browser paints every
  UA-drawn surface light — scrollbars first and most visibly, but also over-scroll, form-control
  internals and the caret. Styling `::-webkit-scrollbar` alone leaves all of that.
- UI (`--font-ui`) and monospace (`--font-mono`) faces bundle **Google Sans Flex** (`opsz` variable,
  `@fontsource-variable/google-sans-flex`, `font-optical-sizing: auto`) and **Google Sans Code**
  (`@fontsource-variable/google-sans-code`, normal + italic) locally under SIL OFL-1.1 with system
  fallbacks (`font-src 'self'`, zero network requests; `staticContentType` serves `.woff2` for mobile).

- **Agent UI components (`t1426`, 2026-11-22):** Shared monochrome stroke SVG icons (`UiIcons.tsx`)
  replace raw emoji (`📋`, `⚡`, `ⓘ`, `⚙`) and ASCII stream markers (`·`, `›`, `!`) across thread messages
  (`TaskThread.tsx`, `MessageCopyButton`, single-line `.msg-chip-disclosure > summary`), collapsible reasoning/activity disclosures (`Disclosure.tsx`),
  `SessionStream.tsx` (expandable tool/thinking cards with rotating chevrons and a pulsing live status dot),
  attachment cards (`pasteimages.tsx` with paperclip icon + formatted byte size), slash-command popovers
  (icon + two-line title/description + `↵` keycap), `Pill.tsx` (`CheckIcon` + `--radius-lg`/`--shadow-menu`),
  and `DelegatePill.tsx` (accessible `.ui-switch` pill toggles on native checkboxes). All L3 geometry
  invariants (`.msg-when` alignment outside `.msg-bubble`, `.compose-row` input width, `.pill-menu--model`
  380 px width) are preserved across dark and light themes.

- **`.panel` caps at 1100px; `.panel--wide` does not.** The cap is a reading measure for prose and
  forms. A panel whose content is a *board* — Flow, the task table — opts out, because squeezing the
  columns a reader is comparing while half the window stays empty is worse, not calmer. ⛔ Flow, Tasks
  and the thread are three views of one project, looked at one after another: they are all wide.
- **The task table responds to its panel, not the window.** Its fixed operational columns yield via
  dynamic `@container task-table` rules generated from the checked columns
  (`src/renderer/src/lib/taskcolumns.ts`), freeing width whenever optional columns are unchecked;
  viewport breakpoints cannot know how wide the sidebar is or which columns are checked. ⛔ A
  dropped column is `visibility: collapse; width: 0` on its `<col>`, never `display: none` (which
  left every cell drawn, and hiding the cells too laid the table out against stale slots on some
  runs). ⚠️ Not a `ResizeObserver` either: it never delivers in the suite's hidden window, so L3
  could not see it (2026-09-13). The same rules show a `narrow` hint in the **Columns** menu on any
  checked column hidden by width. ⛔ A narrow panel drops columns and never squeezes one: a column's
  width is its *sorted* heading's need on Linux, the widest of the three fonts, plus padding and
  margin (measured in CI, 2026-09-13), and a collapsed column still keeps its geometry — see
  [`testing.md`](testing.md) §3.
- **A paper table scrolls inside its own box.** `.tbl--paper` is a fit-content block with
  `overflow-x: auto`, because a table cannot shrink below its min-content and Table 12 ran past a
  narrowed column.
- **The status bar ends with the app version.** Its left fact is the live orchestratord process;
  worker/session counts, platform and the version are separate facts, so the daemon does not have to
  be restarted just to say which packaged app opened the window. A downloaded update is a link to its
  verified installer folder, never an install button.

⚠️ Reuse an existing class before adding one. The check-command textarea once borrowed `.ask-input`,
whose entire design is to be invisible.

## 6. Conventions

- **Size controls to their content.** Standalone actions and choice buttons must not stretch
  left-to-right across a desktop card. Use intrinsic width, a sensible viewport cap, and top-aligned
  sibling controls; reserve full width for content that needs it. Adapted from Tax Return 4 All's
  `docs/DESIGN.md` §3.5: proportional controls, calm density, and progressive disclosure.
- **Model, effort, and Auto Model tier are one choice.** Use `ModelEffortPicker` / `ModelEffortMenu` everywhere:
  worker defaults, orchestrator roles, Auto model tiers, new-task/planner/organizer/piece/seat choices,
  thread reassignment and next-run settings, handoffs, and mobile. A model with efforts — or **Auto Model**
  with capability tiers and optional feature tags — shows **›**; hover, click, or Right arrow opens its
  submenu. Choosing a model/effort pair or an Auto Model tier writes once (with no separate tags pill);
  feature-tag checkboxes stay open for multi-select. Auto Model displays **Auto Model · <tier>** (plus any
  feature tags) on the trigger and has no effort override. Models with no efforts select directly and clear
  effort. Up/Down/Home/End move within a menu, Left returns to models, Escape closes and restores focus. The portal is viewport
  clamped; narrow screens stack the submenu with touch targets. Nested portals retain their owner.
  Selected model/effort stays on the compact trigger with a monochrome filled downward-triangle SVG
  caret (`TriangleDownIcon`, `currentColor`) matching `Delegate ▼`, rather than a Unicode `⌄`/`v`
  glyph. Disabled options cannot be selected.
- **Discovery updates open pickers.** Catalogue reads follow changed worker discovery, availability,
  and custom presets; quota-only updates do not reload the catalogue. Discovery does not opt a new
  model into a capability tier or change a saved default.

- ⛔ **A quota reading is never shown without its age**, and a stale one is never shown as a current
  number. ⚠️ "Unknown" is not the whole answer either — never probed, no usage cache yet, stale, a
  failed probe, and `quotaProbe: 'none'` are **five** states with five different things to do about
  them. Collapsing them is what made a working Probe button look broken. See `quotaGap()`.
- ⛔ **A control that spends the operator's money says so before it is pressed, and is drawn only
  where it can help** (t570). *Warm up* appears on a worker's note row when that worker's adapter
  declares `usageRefresh.warmup` **and** its reading is the `no usage data yet` gap — never beside an
  account that already has a number, where the turn would buy nothing. Its sentence is the adapter's
  own (the renderer does not price another vendor's turn), it is repeated at commissioning by
  `AdapterFacts`, and `quotaGap`'s hint switches from *start a session and probe again* to the button
  only when one is on offer. ⚠️ Where a warm-up ran and the provider still published nothing, the
  daemon's sentence says a turn was already spent and not to send another — the one state in which
  "try again" is the wrong advice. Since t723 the probe sends one on its own, once per silent streak,
  behind the Fleet settings switch **Warm up accounts whose usage is unavailable** (default on); the
  button remains for a second turn past that bound.
- ⛔ **A window label names the window, not the card it is on.** Adapters name a quota window by its
  pool *and* its length — `Muse 5h` — because a reading has to be legible wherever it is quoted. On a
  worker card the pool half is the card's own title repeated down the rows, paid for out of the
  column the bars need, so `shortWindowLabels` (`src/renderer/src/lib/fleetcard.ts`) drops it and
  `.wcard-windows--terse` narrows the label column to match. ⛔ Dropped only when what is left still
  tells the rows apart: Antigravity displays multiple pools on one account, and `Claude/GPT 5h` beside
  `Gemini 5h` shortened would draw two bars claiming to be the same window. The full label is on
  every row's tooltip in both cases. Single density groups columns by the window's declared pool:
  Gemini 5h/7d beside Claude/GPT 5h/7d (Argon shares the Gemini Pro/Flash pool).
  All gauges remain present at every density; wide and narrow retain their vertical rows.
- ⛔ **The sessions divider counts slots, not sessions (t549, 2026-09-19; word fixed t560).**
  Every worker card draws `sessions ──── 1 / 2 in use` (narrow: `──── 1 / 2 ────`): slots in use against *Max parallel
  instances* — open `work` sessions, a warm idle one included, plus `reservedSlots` the daemon serves
  from `retainedReservations()` for tasks holding a slot with no live process. That is the same
  arithmetic as `slotsInUse`, so the card cannot read `0 / 1` beside a task held *at capacity*; it
  turns amber when full, and the tooltip splits working / idle / held (`instanceUse`, `fleetcard.ts`).
  Drawn on every card, sessions or none, so it never resizes the strip. Below it, the most recent
  three session gauges and nothing else — the `+N more` line this replaced counted every warm
  conversation the account had ever measured (`+59 more`) and said nothing an operator acts on.
- ⛔ **Money accrues in dollars, under the windows it is no longer bounded by.** A quota gauge is a
  share of a fee already paid; a usage-credit meter is a bill being run up now, so the fleet card
  draws it as its own row below the gauges rather than as a fourth gauge among them. ⚠️ Drawn where
  the vendor published an amount to draw — `creditGaugeVisible` in
  [`shared/credits.ts`](../src/shared/credits.ts): credits on, *or* credits the vendor cut off with
  real spend on the clock, where the label reads `spent` and the value dims. ⛔ Never on a
  credits-off account with no numbers: the vendor publishes no balance at all there, and `money()`
  would print `$0.00` for a purse that has merely not been shown. ⭐ The second case was measured
  2026-09-13 on `ClaudeFirst`, where testing `enabled === true` alone left the account with the
  largest bill in the fleet (`$20.57`) as the one card drawing no credit gauge — because the vendor
  had turned credits off *on account of* that spend.
- ⛔ **A checkbox that records an intention says so.** Settings › Workers › *Credits* does not turn
  usage credits on — the vendor reports `can_toggle: false` and `/usage-credits` opens a login chooser
  — so it is labelled with what the vendor currently says (`(on)` / `(vendor: off)`) and its tooltip
  names where the real switch lives. Presenting it as the switch would be the one lie the fleet strip
  exists to prevent: a control that appears to be on and does nothing.
- ⛔ **Credits off is four situations, and the row says which one.** `enabled: false` covers a spent
  monthly allowance, a switch somebody threw, an account never offered credits, and a vendor refusing
  without saying why — each with a different next move. `creditsMismatchNote`
  ([`shared/credits.ts`](../src/shared/credits.ts)) names the one that applies, with the numbers where
  the vendor published them, and the Doctor warning and the once-per-cause suppression in
  `CreditsIntent.reportedKind` read the same judgement so they cannot drift from the row.
  ⭐ Measured 2026-09-13 on `ClaudeFirst`: the operator had turned usage credits on at the vendor and
  the row still said *Vendor reports credits off.* — true, and useless, because the switch was on and
  the *allowance* was spent (`$20.57` of `$17.30`, refilling on the subscription anniversary). ⚠️ A
  spent purse is drawn in dim text rather than amber: it is a reading, not a fault, and amber sends
  somebody looking for a switch that is already thrown.
- ⛔ **A held task says *why*, and says *when* where the refusal has an end.** `ready` on its own is
  unreadable: it is the scheduler's word for *eligible*, and a person who just filed a task reads it
  as *waiting for me*.
- ⛔ **A completed task is not still waiting on its last hold.** `holdReason` is durable history and
  may survive a landing failure that was resolved separately; task rows and the detail facts suppress
  it after completion. Failed and cancelled tasks retain their reason because it can explain the end.
- ⛔ **An avoidable quota preemption warns before it acts, and quota holds surface at the prompt.** The running task's quota-gate fact and thread prompt area show the persisted countdown, its reason, and **Override preemption**; clicking it keeps the same session running until the measured window reset. The default action comes from the adapter: a compact-capable worker shows **Compact & pause** and **Hand off & pause**, with the active default highlighted, while a worker that cannot compact offers handoff only. Any task paused or held on quota renders the same `.decide--quota` card directly above the composer (`QuotaDecide`), and active holds appear in the top `Attention` bar so they are immediately visible rather than buried in the side pane alone. A vendor refusal records its own reason and reset time on the task; it offers a retry, never the percentage-gate override, because the turn has already failed. ⚠️ The `Attention` row also carries **Dismiss**, which is not an override: it silences that one alert and changes nothing about the task — still gated, still in the Tasks list, still released by the fleet when the window resets. It is held in `localStorage` (`lib/quotaalerts.ts`) rather than in component state because a park lasts hours and t288 reported the same banner, with the same clock on it, surviving a restart of the app. A dismissal is scoped to the gate state it was made about — status, `notBefore`, and the preemption deadline, deliberately *not* `holdReason`, which the quota poller rewrites with a fresh percentage every reading — so a new window, a new preemption warning or a move between gate kinds interrupts again, and an entry is dropped as soon as its task is no longer gated.
- ⛔ **`awaiting_human` must offer somewhere to answer.** It is the one status explicitly about the
  operator, and it was once the only resting state with nothing to press.
- ⛔ **A measurement outranks a prediction wherever both exist, and the label says which is which.**
  The thread's `model` row leads with what the transcript says answered each turn and demotes the
  resolution to *next run asks for …*. Leading with the resolution made the row disagree with the run
  list under it on any account with more than one model pool, where the dispatch resolves the pool
  against a live quota reading (`modelFacts`, `resolveModelChoice`).
- ⛔ **Price and tokens are two rows, never a number with a caption.** They measure the same work with
  two instruments that [`cost-model.md`](cost-model.md) §5 never reconciles, so stacking the token
  count under the price read as a gloss *on* the price. One labelled row each, unit in the label.
- ⛔ **A run's `completed` beside a task's `awaiting_human` is not a contradiction** — the UI has to
  say so, because that pair is what somebody reads as broken.
- ⛔ **A Flow ticket appears in one lifecycle lane only, and the pool row says what the tree is.**
  A workspace claim enriches Running only while its task is `running`, `cancelling`, or actively
  `landing`, where the binding says **locked** or **landing**; an `awaiting_human` ticket stays in
  Awaiting and names the workspace it still locks. A release still unwinding must not pin a completed
  or awaiting ticket under Running as a second copy, and an unbound `landing` task renders as a
  landing row rather than `workspace unknown`. ⭐ **But the *workspace row* for that retained tree is drawn `locked` too**
  (`isLockedWorkspace`, `Flow.tsx`): the ticket read `locks ws2` while ws2's own row read **free** —
  one fact with two answers, and the wrong one on the column an operator reads to find a tree that
  can take work. It is not cosmetic: a free row is a row `computeWorkspaceRows` pairs an inbound
  dispatch with, drawing a ticket heading into a tree it cannot have. The row shows the ticket, the
  tree and the account in the human tone, and the count under Running is unchanged — it counts
  *active* tasks, and this one is not one.
- ⛔ **Stop grading stops only grading.** A pending quality review has its own read-only session and
  metered run, so its Stop grading button records that review/run as `cancelled` and leaves the
  completed task, its workspace, and prior scores unchanged.
- ⛔ **Deleting a task requires an explicit Yes or No confirmation.** No is focused first and Escape
  declines; the task list must never turn the destructive row-menu click directly into an RPC.
- ⛔ **A control that cannot be used is still a control.** Where `selectableEffort` is false the New
  Task form renders **no** effort control rather than a disabled one, which would sit there implying a
  choice was being made.
- `rules-of-hooks` and `exhaustive-deps` are on and earn their place: the fleet strip and the terminal
  both subscribe to daemon events, and a missing dependency renders a stale worker list.
