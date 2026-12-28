# Architecture

How Warmstart is put together: four processes, three loops, and the invariants that are
not preferences. Read this before touching any code.

> **Audience:** anyone changing the daemon, the shell or the protocol.
> **Authority for:** process topology, loop cadences, the RPC/IPC surface, the data directory, the
> architecture invariants.
> Domain words are defined in [`glossary.md`](glossary.md); scoring lives in
> [`routing.md`](routing.md); the schema in [`data-model.md`](data-model.md).

---

## 1. Four processes

```
┌──────────────────────────────┐
│ Tauri 2 shell  src-tauri/    │  default desktop shell + tray + OS notifications + ONLY daemon client
│  (Electron backup: src/main) │  window.agentyard bridge (tauri-bridge.ts; preload CJS on Electron)
│      └ renderer src/renderer │  React 19 UI. No port, no token, displays untrusted agent output
└──────────────┬───────────────┘
               │ Tauri IPC (or Electron IPC on backup; src/shared/ipc.ts)
┌──────────────▼───────────────┐
│ warmstart-daemon  crates/    │  default detached Rust daemon (Node backup: src/daemon)
│   HTTP + WS on 127.0.0.1:<random>, bearer token in <dataDir>/orchestratord.json (0600)
│   scheduler · cache clock · controller · quota poller · PTYs · SQLite store
└──────────────┬───────────────┘
               │ spawns agent CLIs (pty or stream), and writes each one an MCP config
┌──────────────▼───────────────┐
│ warmstart-mcp / agent        │  spawned BY the agent CLI. Two tiers. Talks back over RPC
└──────────────────────────────┘
```

**Why a daemon and not all-in-Electron.** The premise is unattended progress across quota windows
that are hours long. If closing the window killed the fleet, this would be a nicer way to arrange
terminal tabs. `main/daemon.ts` spawns `process.execPath` with `ELECTRON_RUN_AS_NODE: '1'`,
`detached: true`, and unrefs it — so a packaged app needs no system Node and native modules already
match Electron's ABI.

**Startup order matters** (`daemon/index.ts` `main()`): acquire the lock (`daemon/lock.ts` records start time and executable/script metadata alongside the line-1 PID and verifies the holder's creation time and process identity rather than trusting bare `kill(pid, 0)`, recovering from OS PID reuse after forced shutdown/reboot) → open the DB (runs
migrations) → load cost models → load declarative adapters → log cost factors → reconcile orphans,
claims, tasks and consults → prune unbound attachments → start the server, poller, scheduler,
controller and transcript tailers → publish the endpoint file.

⛔ **Adapters load before the scheduler starts.** An adapter appearing under a running scheduler
means capabilities changed between the gate that admitted a task and the dispatch that acted on it.

⚠️ **The endpoint file is published last, so it is the whole startup that main is waiting on** — the
lock, the migrations against a database that can be tens of MB, and every reconcile above it.
`main/daemon.ts` `ensure()` polls for it for 20s; on a cold start of an unsigned packaged binary
being scanned, that is not always enough. ⛔ **A timeout must not be terminal**: it re-runs `ensure`
on a 2s → 5s → 15s → 30s backoff (last value repeating) rather than settling into `error` forever.
It used to settle — `scheduleReconnect` hangs off the WebSocket `close` event, and on that path no
socket was ever opened, so one slow start left the window showing an empty fleet until the operator
quit and relaunched. ⛔ **And a daemon that exits is reported as an exit, with its own reason.**
The child is spawned with `stdio: 'ignore'` so it can outlive the window, so main never sees its
stderr — but it still gets the `exit` event, and `daemon/index.ts` writes one `ERROR orchestratord
failed to start: …` line (including lock refusals before exit code 3) to the day's log before dying. `main/daemonexit.ts` reads that line back
(today's file and yesterday's, since the spawn time) and it becomes the status message, at once
rather than after the 20s poll. Measured 2026-09-15 on the first packaged `0.1.0-rc.1` install: the
daemon refused a v73 database (the build understood v71) five times in two minutes, one actionable
line each, while the window said *Starting orchestratord…* throughout. Pinned by
`src/main/daemonretry.test.ts` and `src/main/daemonexit.test.ts`.

### Talking to the daemon

| Caller | Path |
|---|---|
| Renderer | `window.agentyard.rpc(method, params)` → `ipcRenderer.invoke('daemon:rpc')` → main → HTTP `POST /rpc` |
| MCP server | reads `<dataDir>/orchestratord.json`, `POST /rpc` with `Authorization: Bearer <token>` |
| Tests | the same HTTP + WS surface (`test/lib/harness.mjs`) |
| Paired phone | a **second listener** on a second credential — see [`remote.md`](remote.md) |
| Another computer's window | main's `RemoteClient` over that computer's same second listener, with a **desktop** credential over HTTPS only — see [`remote.md`](remote.md#remote-desktops) |

⛔ **Remote access is a separate listener with a separate credential, and that is the point.** The
loopback endpoint above authorises spawning processes, so its token never leaves the machine.
`daemon/remote/server.ts` binds its own port only while the operator has switched remote access on,
authenticates a per-device token stored hashed, and reaches only the subset of methods
`daemon/remote/policy.ts` allows — which is a total map over `RpcMethod`, so a new method is denied
until someone decides otherwise. It is off by default and gated a second time per project.

Events flow the other way over a WebSocket: `DaemonEvent` (`protocol.ts`) → main → `daemon:event-push`
→ renderer. `session.data` carries raw terminal bytes; everything else is typed state.

Electron main owns the one-time **When done** power action (`main/poweraction.ts`). Only the local
window may arm it; a paired desktop cannot order another computer to shut down. While armed, main
reads `task.list` and `session.list` every 5 s without consulting a model. Ready, blocked, scheduled,
assigned, running, landing-queued and cancelling tasks (plus any task mid-landing via `task.landing`)
hold the action; human and quota holds (`awaiting_human`, `paused_quota`, `paused_user`) do not.
Work sessions with an open run (`!session.idle && session.state !== 'idle'`), as well as live consult
and review sessions, hold it; warm idle work sessions kept open for a reply do not. An empty fleet starts a 60 s cancel window;
new work clears that countdown, and main reads both lists again before issuing the OS command.
RPC failure cancels the action with an error. The action is one-shot and lives only as long as the
Electron process. Sleep and hibernate temporarily release the idle-sleep blocker and restore it on
resume. macOS offers shutdown and sleep; Windows and Linux also offer hibernate. On Windows, main asks
powrprof at startup (`probePowerActions`) and drops sleep or hibernate when this computer refuses
them. Sleep and hibernate go through `SetSuspendState`, not `shutdown /h`, which exits 0 when
hibernation is disabled (measured 2026-10-21, t1186). A failure names the action and the OS's own
sentence; a `shutdown.exe` output ending in `(<Windows error>)` is a failure whatever its exit code.
Windows shutdown uses `shutdown.exe /s /f /t 0` after the final queue read: `/t 0` alone does not
imply `/f`, and a locked workstation can refuse it with error 1271 ([Windows error codes](https://learn.microsoft.com/en-us/windows/win32/debug/system-error-codes--1000-1299-)).
`/f` closes applications with unsaved work; the menu warns before arming it. The 60 s countdown
remains in Warmstart, so cancellation never needs to abort a Windows shutdown already scheduled.

Quit confirmation uses main → preload → `ConfirmationHost`, with a request id and a closed set of
answers accepted only from the requested window. A renderer lost or reloaded cancels the request.
Without a tray on Windows/Linux, close waits for the choice while the window remains available;
Cancel keeps it open, Leave them running exits only the window, and Stop asks the daemon to shut down.

⛔ **The daemon is single-threaded and every handler is synchronous `node:sqlite`, so an expensive
RPC is not slow — it is a stall for everyone.** And node's socket reapers are timers: they do not
fire *during* a stall, they fire in a batch the instant it clears. Measured 2026-09-09 by stacking 40
`quality.queue` calls: `/health` answered in **78s**, and one poll came back `TypeError: fetch
failed` / `ECONNRESET` — node's 5s `keepAliveTimeout` had elapsed on a socket whose client, told
`Keep-Alive: timeout=5` and subtracting its own safety margin, still believed it reusable. The work
had succeeded; only the answer was destroyed in transit. Two rules follow:

- **`applyLoopbackTimeouts` (`server.ts`)** gives *this* listener a 75s keep-alive and disables the
  header/request reapers. They exist to stop a hostile client dribbling a request; on 127.0.0.1
  behind a bearer token, with our own main process as the only client, the sole thing they ever
  caught was our own slowness. ⚠️ **Not for `daemon/remote/`**, which is reachable from a tailnet.
- ⛔ **A polled RPC's cost is multiplied by its cadence: historical Git checks belong outside reads.**
  `reviewQueue` asked `isTaskGradable` for all 322 finished tasks, which built the reviewer *menu*,
  whose `typicalReviewMs` is a `runs` scan **per worker**: 2,576 scans and **5.0s of a 5.1s** call
  for a menu no caller read. `reviewread.ts` now batches metadata and current peer facts, with
  persisted, fingerprinted range evidence (migration 91). Two background Git chains at most
  validate ranges with a four-second abort budget; unknown is distinct from refusal. The display
  cache never authorises review execution, which resolves current repository state afresh.
  `QualityReview.tsx` keeps one request and one latest follow-up; see [`ui.md`](ui.md) for freshness.

The RPC method table is split across six domain files — `daemon/api/workers.ts`,
`projects.ts`, `tasks.ts`, `quality.ts`, `agent.ts` and `remote.ts` — that `daemon/api.ts` spreads
into one object. `RpcMethod`/`RpcParams`/`RpcResult` in `shared/protocol.ts` are derived from it, so adding a
method is one edit plus its types.

⛔ **A method belongs to exactly one domain, and the mapped type is what enforces it.** `Api` is
`{ [M in RpcMethod]: Handler<M> }`, each domain returns `Pick<Api, ItsMethodUnion>`, and `buildApi`
closes with `satisfies Api` — so a method no domain claims fails the build *by name*. That check is
the only reason splitting the table was safe, and nothing may replace it with a cast.
`daemon/api/support.ts` holds what the domains share: the RPC types, `ApiContext`, and the
`checkConstraints` / `checkWorkerDefaults` validators that refuse a bad request at the door.

## 2. Three loops

Performance sampling (`daemon/performance.ts`) adds no model calls: a five-second loop-delay/
utilization sample and bounded timing/count/size metadata around RPC dispatch, encoding, event
broadcast and pricing. `diagnostics.performance` is desktop-only; see
[`external-task-debugging.md`](external-task-debugging.md#investigating-responsiveness) for scope.
The shell and Attention share a task snapshot and patch event rows; task/run traffic never asks
the shell to rehydrate history. View reads keep one active request plus one latest follow-up.
Pricing remains synchronous and exact, with an interval sweep and binary anchors replacing the
full historical span scan; moving the single mutation owner is not part of this optimization.

| Loop | Cadence | Where | Spends |
|---|---|---|---|
| **Scheduler tick** | `TICK_MS` = 10s | `scheduler.ts` `tick()` | ⛔ **nothing** |
| **Controller drain** | `CONTROLLER_LOOP_MS` = 30s | `controller.ts` | tokens, on judgment events only |
| **Quota poller** | self-paced, `probeDemand()` | `quota.ts` | no tokens; opens a PTY per refresh. ⚠️ Reads **money** on the same pass — see below |

### The scheduler tick, in order

```
admitScheduled()        scheduled → ready when not_before passes
resumeQuotaPaused()     the ONLY thing that ends a paused_quota hold (clock or a measured reading)
escalateStale()         approvals past their deadline
askForTitle()           at most one title consult; free, changes nothing this tick
sweepTrunkLeases()      a trunk lease whose task has settled goes back
retryQueuedLandings()   ends a landing_queued hold when trunk frees (trunk free ⇒ land) or hands to human / wakes on undelivered reply (continueTask also accepts landing_queued)
runWatchdogs()          preemption, stall, runaway, finish-overdue, `running` with no open run
                        (past RUNLESS_AFTER_MS, over to a person — t708) — BEFORE new work
  for each ready task, in schedulingOrder:
    kind === 'plan'  → askForPlan(), never dispatch
    poolPressure()   → hold (before chooseTarget, so contention never costs a consult; asks the
                       trunk lease instead of the pool for a trunk task)
    chooseTarget()   → deferred/none → hold with a reason and a hold_until
    needsBaseline()  → hold one tick while the window is read
    dispatch()       → Contended ⇒ back to ready; anything else ⇒ failed
runCacheClock()         after dispatch, so a session just chosen counts as move 1
```

⚠️ The tick logs only when its conclusion *changes*. A loop running every ten seconds forever would
otherwise push a day of real events out of the buffer inside six hours. `nudgeScheduler()` wakes the
running scheduler loop immediately via microtask (or schedules one follow-up pass when a tick is
already in flight) on `task.resume`, quota-override resumes, and queued follow-up requeues — keeping
the 10s zero-token idle loop unchanged and remaining a no-op when the loop is stopped.

### What the watchdogs read as silence

⛔ **Every watchdog that judges a quiet run goes through `quietSince` (`stall.ts`), and the clock it
used to read only ticks when a turn *ends*.** `last_request_started_at` is written by `recordTurn` /
`creditStreamTurn`, so on an adapter that takes one prompt and then works for as long as the task
needs — `streamPrompts: 'once'`, and stream-metered ones generally — it does not move for the whole of
a long agentic turn. `quietSince` therefore fell through to its floors and dated the silence from the
run's dispatch: the number in the report was the run's **age**, not its silence.

⭐ **The missing input was a clock the fleet already kept.** `lastActivityAt`
(`lastRequestEvidenceAt`, stamped by every mid-turn stream record that is not `init` / `usage` /
`result`) is what `touchCacheClock` has read since t224 for the identical reason. `quietSince` now
takes it as one more floor, so it can only ever move the start of the silence *forward* — a genuinely
quiet run still reads as quiet. ⚠️ In memory: across a daemon restart the floor is absent, not wrong.

⚠️ **Measured on t366, 2026-09-11**, an `antigravity-cli` run: 60 steps and nine model responses in
its conversation, **no turn recorded at all** (`agy` writes one only on its terminal `result`), so the
stall watchdog announced *"no turn for 12m"* about a run that was working — its CPU check, the half
that does not read this clock, is what held the report back — and then *"no turn for 13m"* about a
silence roughly two minutes old. The same blindness reached `finishReplyOverdue`, where it **decides**
rather than reports: an agent asked to commit answers in one long turn, and a commit taking longer than
`FINISH_REPLY_AFTER_MS` would have been decided out from under an agent that was doing it.

⭐ **A stall is reported once and acted on twice** (owner's decision, 2026-09-11; session teardown
added in `t1469 ← t1438`, 2026-12-05). The first stuck verdict — twelve minutes without a turn, and
a process tree that gained under `max(1s, 0.3s × minutes between the samples)` of CPU between two
samples at least a minute apart (`IDLE_CPU_SECONDS_PER_MINUTE`; a flat 1s bar never confirmed an
idle tree, which ticks over at 0.1–0.17 CPU-s a minute — t962, t1007, 2026-10-09) — writes a thread
line and changes nothing, because a run blocked on a slow network call looks identical. CPU gain is
computed per-PID (`treeCpuGain`) and any process-tree turnover (`treeProcessTurnover` — a child
exiting or a new child spawning) counts as forward progress (`t1488 ← t1482`, 2026-12-13: sequential
LLM-calling subprocesses exited and spawned new PIDs while mostly waiting on network I/O, so
subtracting raw tree sums hid real CPU gain and falsely confirmed two healthy runs as stuck).
`STALL_CONFIRM_AFTER_MS` (12 min) later, `confirmStall` samples the tree again **against the sample
the report was written from**; if it is still flat, the task is handed over through
`parkForHuman(..., { closeSession: true })`: the run closes as `blocked`, the task rests at
`awaiting_human` carrying the evidence, run/session leases are released, and nothing is landed,
committed, discarded or graded. ⛔ **Warmstart closes only the live session it itself spawned**
(`closeAndWait`, then transfers the workspace claim to the task so uncommitted files stay intact),
never arbitrary external PIDs. Leaving the hung session live caused every subsequent reply or Land
commit ask to dispatch warm straight back into the deadlocked process (`t1438`: three 25-minute
stalls in a row on `pid 36812` until Warmstart restarted). If the hung session refuses to exit
within 15s, its workspace stays held, a warning is posted, and `isSessionClosing` prevents
`warmSessionFor`, `borrowCandidates`, and `deliverToLiveSession` from reusing it. A tree that did
real work replaces the baseline and the confirmation clock starts over, so the cost of a false
positive is one reply, and the cost of being right is that a hung child no longer wedges the task
across replies.

### The controller loop

`controller.ts` drains a queue of `consults`. Five judgment events (`judgment.ts`): routing,
decomposition, failure triage, agent-filed work, and title summary. Each has a **closed answer set**
and a **deterministic fallback that fires on a timer** whether or not a controller ever replies: the
consult's own window (`CONSULT_TTL_MS`, 90s for a route), and one started consult waits at most what
is left of it, capped at `ANSWER_TIMEOUT_MS` = 4 min (`answerTimeoutFor`); the queue drains soonest
deadline first. A consult runs in the adapter's `readOnlyPermissionMode`, never its default (t501:
Antigravity's default skips permissions, and a route consult spent four minutes running python
against `warmstart.db` while the task it was routing waited). With no controller account configured, the fleet behaves exactly as it would
without one.

### The quota poller

No fixed refresh clock. `probeDemand()` asks what the fleet is doing and the poller computes its own
delay, refreshing where something is about to act on the number — a run in flight, a parked task past
its reset, a live rate-limit warning (`requestUrgentProbe`) — **and on the operator's own idle
interval** for every account nothing is running on (t577). `ensureFreshQuota()` at the dispatch gate
and at run end shares the same ledger, so two terminals never open on one account.
Details and the staleness ladder: [`cost-model.md`](cost-model.md) §5.

⛔ **`idleProbeIntervalMinutes` is a bound on a reading's age, and the poller enforces it.** For weeks
it was only how often a cache file was re-read, which the vendor rewrites when the account is *used*
— so an account nothing ran on was never refreshed and its card read 41 minutes, then hours, old under
a setting of twenty. Two things keep it honest: `forcedRefresh`'s idle rule (one terminal per account
when its newest *attempt* nears the interval), and a wake every `IDLE_SWEEP_TICK_MS` (5m) rather than
once per interval, because a sweep that lands seconds early skips a reading that crosses the line a
moment later and doubles its age. `quotaprobing.test.ts` runs the property over twelve simulated hours.

⛔ **It reads money on the same pass, and deliberately owns no second timer.** `probeSpendFor`
(`spend.ts`) asks whatever the adapter's `spendProbe` capability says can be asked — never which
adapter it is — and writes `spend_samples`. The two readings answer halves of one question, and the
account worth asking about is the same account in both. ⚠️ It never throws and never fails the quota
probe beside it: an adapter that breaks its own best-effort contract must not cost that account the
window reading every gate and reserve is computed from.

## 3. The data directory

`<dataDir>` is `WARMSTART_DATA_DIR` if set, otherwise the platform app-data directory
for `warmstart` (`paths.ts`). Computed there rather than from Electron's `app.getPath`,
because orchestratord runs as plain Node where the `electron` module is unusable — main reads the
same function so both agree.

```
<dataDir>/
  warmstart.db        node:sqlite, WAL
  orchestratord.json               { port, token } — 0600, the endpoint file
  orchestratord.lock               single-instance lock
  logs/                            one file per day, pruned after a fortnight
  backups/                         one warmstart.db copy per day, pruned after a fortnight
  workers/<worker>/                per-account isolation roots; the vendor CLI owns the contents
  costmodels/                      user-supplied pricing, takes precedence over bundled
  adapters/*.json                  declarative adapters
  attachments/                     image bytes; metadata is a row
  scratch/                         where a session with no project runs
  scratchpads/<project id>.md      a project's prompt scratchpad, unless re-pointed into the project
  agent-bin/                       the warmstart-agent shims; run by agents, never loaded by the app
```

⛔ **`scratch/` is not the user's home and not a credential root.** A CLI asks whether it may trust
the folder it opened in, per account, and until somebody answers it **swallows every keystroke sent
to the session**. `trustDirectory()` pre-answers that question for `scratch/` only — never for a
project, a worktree, or anybody's home.

⚠️ **A pre-rename install is carried across by two halves, and both are required.**
`adoptLegacyDataDir()` in `paths.ts` moves the old directory; `repointIsolationRoots()` in `db.ts`
rewrites the absolute `isolation_root` of every worker inside it. `paths.test.ts` fails if either is
removed.

⛔ **There have been two renames, so both are a chain rather than a pair** (2026-09-09):
`warmstart` ← `multi_agent_controller` ← `agentyard`. `LEGACY_APP_DIRS` is ordered newest-first and
the **first name that exists wins** — never a merge, because merging two directories would have to
decide which copy of a credential root is current and there is no honest answer to that. The database
file inside is matched against *every* old name, since a migration that failed part-way can leave an
`agentyard.db` inside a `multi_agent_controller` directory. `repointIsolationRoots()` likewise loops
every legacy root, so an install that skipped a release is still carried.

⭐ **`backup.ts` copies `warmstart.db` into `backups/` once a day**, using `node:sqlite`'s own
online backup API rather than a file copy — the database runs in WAL mode, so a raw copy can miss
pages still sitting in the `-wal` sidecar. `backupToday()` is a no-op once today's file exists, so
running it at startup and again on an hourly sweep (`index.ts`) costs nothing beyond an
`existsSync` check until the date rolls over. `pruneBackups` removes anything older than fourteen
days, by mtime, the same rule `pruneLogs` uses.

⭐ **`openDb` logs which file it opened and what was in it** — path, size, and the worker, project,
task and run counts, one `info` line per open (`describeDb` in `db.ts`). ⛔ **This is the line that
settles "is the fleet gone".** 2026-09-10 cost a day to that question: an agent running inside the
Claude desktop app measured `%APPDATA%\warmstart` and was reading a *container's* private copy of it,
so every measurement was correct, all of them were about a different file from the one the operator's
daemon had open, and each one contradicted a populated fleet visible on screen. Nothing in the log
named a path, so the evidence could not tell the two files apart. ⚠️ The size is the main file only —
writes land in the `-wal` sidecar first — so it is for telling two databases apart, not for
accounting. `paths.test.ts` pins the line.

### Environment variables

⚠️ **Every variable below is read through `appEnv()` (`src/shared/env.ts`), which falls back to the
pre-rename `MULTI_AGENT_CONTROLLER_` prefix.** That is load-bearing rather than a courtesy for
`_SESSION_ID` and `_TIER`: those are written into the **vendor CLIs' own MCP configuration files**,
so a config written before the rename is still on disk after it, and a server that understood only
the new name would answer *"no session"* for every tool call in a session already running. Only the
current name is ever written, so configs converge as sessions are recreated. Remove the fallback once
no supported install predates 2026-09-09.

| Variable | Read by | Meaning |
|---|---|---|
| `WARMSTART_DATA_DIR` | everything | override the data directory. What tests use |
| `WARMSTART_TIER` | `src/mcp` | `worker` (default) or `controller`. ⛔ Written **only** by the daemon into the session's MCP config; an agent cannot promote itself |
| `WARMSTART_SESSION_ID` | `src/mcp` | which session a tool call belongs to |
| `WARMSTART_AGENT_TOKEN` / `_URL` / `_NODE` / `_SCRIPT` | `src/agentcli` and its shims | the `warmstart-agent` helper's per-session token, its `/agent` door, and what the shim runs. ⛔ Written **only** by the daemon into an `agentCli` session's environment; the token opens nothing but that session's worker tier while it has an open run (mcp.md §6) |
| `WARMSTART_HEADLESS` | `main/showwindow.ts` | suites set it; `createWindow` skips both `show()` paths |
| `WARMSTART_LOG_LEVEL` / `_LOG_STDOUT` | `log.ts` | daemon log verbosity and destination |
| `WARMSTART_E2E` | `test/e2e.test.mjs` | the only gate on the only suite that spends tokens |
| `WARMSTART_AUTO_TRUST` | `sessions.ts` | on unless set to `0`; pre-answers the trust dialog for `scratch/` only |
| `ELECTRON_RUN_AS_NODE` | `main/daemon.ts` | turns the Electron binary into plain Node for the daemon |
| `WARMSTART_RUST_DAEMON` | `src/main/daemon.ts` | default-on when a native `warmstart-daemon` binary is present; set to `0` to force the Node `orchestratord.js` daemon |
| `WARMSTART_RUST_BINARIES` | `src/daemon/rustbin.ts` | default-on when native `warmstart-agent` / `warmstart-mcp` binaries are present; set to `0` to force the Node helper scripts |
| `WARMSTART_AGENT_BIN` / `_MCP_BIN` / `_DAEMON_BIN` | `rustbin.ts`, `main/daemon.ts`, `src-tauri/src/daemon.rs` | explicit path overrides for the Rust CLI helper, MCP server, and daemon binaries |
| `WARMSTART_TEST_RUST_DAEMON` | `test/daemon.test.mjs` | set to `1` to point the L2 daemon suite at `warmstart-daemon` instead of Node `orchestratord` |

⛔ **Two tiers means two prompt-cache prefixes on an install.** Adding a third tier adds a third; do
not add one casually.

## 4. Architecture invariants

These are not preferences. Breaking one breaks the product. Each links to the page carrying its
evidence.

### The machine reads the transcript; the human reads the screen

⛔ **Never parse ANSI output to determine state.** Usage, context size, idle time and effort come from
the agent's own transcript JSONL, which is exact. Terminal bytes go to xterm.js and nowhere else.

⚠️ **One exception exists, it is narrow, and it is declared rather than assumed.** An adapter may set
`usageRefresh.answer: 'screen'` and implement `parseUsage`, producing **a quota reading and nothing
else** — never a session's state. It exists because Antigravity keeps its quota in memory and writes
it nowhere (measured 2026-08-27; see [`adapters.md`](adapters.md)). ⛔ Such a parser must fail the way
a rendering fails — return null rather than a partial reading. The first live run proved why: at 30
rows the panel scrolled, a window fell below the fold, and three of four came back looking complete.

⚠️ **Answering a terminal query is not reading state.** A probe PTY has no terminal on the other end,
and a TUI that asks its terminal *where is the cursor?* (`ESC[6n`) and hears nothing may refuse to
start — Muse Code 1.2.1 exits 0 at +6.4s, measured 2026-09-13. `termquery.ts` answers that one
request, with a fixed stand-in, on `probe` sessions only; a session a person watches is answered by
xterm.js. Nothing in the reply is ever read back as a fact about the session.

⛔ **And the rule runs the other way too: never write keystrokes into something that is not a
keyboard.** A dispatched session's stdin is `stream-json`, not a terminal. Measured 2026-09-13 on
claude 2.1.270, three raw characters ahead of the next message corrupted it and **exited the CLI 1**
— so `writeSession` refuses a `stream` session outright, `interruptSession` is a no-op on one, and a
prompt reaches it only through `sendPrompt`, which encodes what the transport expects. What a person
watching a piped session is shown is `describeStream`'s decoded records, drawn as records; the real
screen exists only where a real PTY does, and `attachTerminal` is how one is opened beside a run.

### The scheduler costs zero tokens

⛔ Dependency resolution, quota gates, cache countdowns, retries and auto-resume are arithmetic. The
LLM controller is consulted only on discrete judgment events, is **never in the critical path**, and
every question has a deterministic fallback on a timer. When you add a judgment event, **write the
fallback first** — it is the normal path, not the error path.

⚠️ **The usage warm-up is the one probe that bills, and the one bounded exception to this
invariant** (t723). One provider publishes a subscription window only once something has been spent
in it, so a freshly reset account cannot be read for free at all (`adapters.md`).
`usageRefresh.warmup` declares a turn small enough to buy that reading. Until t723 only a person's
press (`worker.warmUsage`) could send it; the operator then asked for the probe to do it, because
every sweep reported `Currently unavailable` and nobody pressed the button. The poller's sweep and
`worker.probe` now pass `RefreshOptions.autoWarmUp`, and `autoWarmupRefusal` (quota.ts) holds them
to **one turn per silent streak per account** — a streak ends only with a reading that carries
windows — never beside a run in flight, only on an account `accountRefusal` passes, and behind the
`autoWarmUsage` fleet switch. The dispatch gate and the run-bracketing refreshes do not opt in.
⛔ That bound is the exception; anything that could send a warm-up per sweep breaks the invariant.

### A decision that triggers an action, re-evaluated before the action lands, is a loop

⛔ Three components learned this separately: the cache clock re-issued `/compact` thirteen times
(2026-08-26), the runaway watchdog re-preempted one run thirteen times (2026-08-28), and the finish
path would have re-asked an agent to commit on every completion. In each case the decision is a pure
function of state the action has not changed yet.

**Record the ask, with the evidence that would prove it landed** — `clock_move`, the `preempting` set,
`quota_preempt_json`, `finish_asked_at` — and owe a re-read before acting on the far side of the wait. ⚠️ "A turn happened"
is not that evidence: an agent replying *"I don't understand /compact"* is a turn. Compaction is
proved by `tokensSinceCompact` falling; a keepalive by the TTL moving. And the clock **stops asking**
after `MAX_MOVE_ATTEMPTS`. See [`cost-model.md`](cost-model.md) §4.

### Capabilities and objectives are data, never branches

⛔ **Never branch on an adapter or mode name.** No `if (adapter === 'claude')`, no
`if (mode === 'economy')`. Adapters declare `capabilities` and `policy`; objectives are a weight
vector consumed in **exactly two places** — `weights()` for scheduler scoring and `policy()` for the
cache clock, model selector and preemption. A third consumer means one of those two is missing a
field. Antigravity lacking `/compact` must express itself as a missing capability.

⛔ **No pricing arithmetic inline.** Ask the cost-model object (`costOfKeepalive`, `costOfCompact`,
`costOfColdStart`, `cacheExpiryFor`). Providers price caching in structurally different ways and all
of them move. A cost model may also say it does not know: `cache.kind: "unpriced"` makes
`canPriceCache()` false and the clock declines to spend rather than acting on an invented number.

### Spending real money needs two independent yeses

⛔ **An operator's intent and a vendor's reading are different facts, and the fleet acts only where
they agree.** `settings.spendCreditsPastLimit` says what the operator wants of the fleet;
`Worker.credits.enabled` says what the vendor reports about one account. `spendingCreditsOn()` is the
**only** reader of the pair, for the same reason `mayCompact` is the only reader of `autoCompact`: two
call sites that combine them themselves are two chances to disagree, and here the disagreement is
billed. Acting on the intent alone pushes runs into exhausted windows on accounts with nothing behind
them — a hard vendor refusal in place of a clean wrap-up, losing the commit and the handoff. Acting on
the vendor's word alone starts a bill nobody asked for.

⚠️ **Not knowing is not permission.** A worker no spend probe has read is `null` here and is therefore
not spending, which is the same rule `unknown is a verdict` states one heading below.

⛔ **An intervention that does not happen must still leave a trace.** A run carrying on at 100% of its
window looks exactly like a run the scheduler forgot about, so the stand-down says so on the task
thread — once per run per kind, and only at the moment a guard would actually have fired. Announcing
it unconditionally at dispatch would put a paragraph about the plan limit on every run that never
goes near one; `noteCreditsDispatch` is the dispatch-time case and it re-reads the window first, so
it speaks only where the gate would in fact have held the task.

⛔ **The pair gates *starting* work as well as continuing it** (t282). `chooseTarget` and
`quotaReleaseFor` read `spendingCreditsOn` too, or the one account allowed to spend past its limit is
the one account that can never be handed a task queued behind that limit. See `cost-model.md` §4.

### Every belief carries its basis

⛔ `remainingTokens` returns a number *and* how it was arrived at; the reserve returns a verdict *and*
its reason; the cache clock records every decision including the ones that did nothing; every routing
score prints the weight beside the formula that produced it. `cost.test.ts` evaluates every published
formula against `weights()`, so a derivation cannot drift from the code it claims to explain.

⛔ **`unknown` is a verdict, not a synonym for `ok`, and not "half as bad" either.** Scoring it 0.5
made a routing term stop measuring risk and start measuring *does this worker have a session*;
measured 2026-08-27, a never-signed-in account won a dispatch over two working ones on exactly that.
⛔ **But a term stuck at zero for the whole fleet is a missing input, not a safe default** — the fix
left `quotaRisk` with no reachable trigger and quota vanished from routing for three days
(2026-08-30). Honest-zero is where a term *rests*, never where it *lives*.

### Security boundaries

- ⛔ **An OS notification is split across the boundary on purpose.** The renderer decides *when* one
  is warranted, because it already holds the fleet state and paying main to subscribe a second time
  would be a second answer to the same question; main decides *whether it can be shown*
  (`Notification.isSupported()`) and owns the window a click raises. ⚠️ Title and body are **text**
  on every platform — `Notification` takes strings — and a task title is something a person or an
  agent wrote, so this is one more place the untrusted-text rule applies.
- ⛔ **The renderer never holds the daemon token.** It calls main over IPC; main is orchestratord's
  only client. The renderer displays untrusted agent output and does not get a credential to a
  service that can spawn processes.
- ⛔ **A phone gets its own credential, never the daemon's.** Pairing mints a 32-byte token stored
  as a SHA-256 hash and revocable from the desktop; it reaches an allowlist that denies
  `session.write`, `daemon.shutdown`, every `worker.*`, project mutation, `task.delete` and
  `settings.set`. Two switches gate it — global, then per project — and the per-project one lives in
  the daemon database rather than the committed `project.json`, because a network-exposure decision
  must not travel to another machine with a clone.
- ⛔ **A paired desktop has this window's authority, so it is fenced by transport rather than by
  method** (t419). Its token is minted only from a desktop code shown on the host, is accepted only
  over TLS on the tailnet hostname and only while **Allow paired desktops** is on, and reaches every
  method except `daemon.shutdown`, `agent.*` and `remote.subscribe` (`remote/desktoppolicy.ts`). On
  the client it is sealed by `safeStorage` in main's `remotes.json` and never reaches the renderer or
  the fleet database, which every local agent can read.
- ⛔ **Native modules live in the daemon, never the renderer.** An Electron upgrade must not be able
  to break a running fleet.
- ⛔ **Code is never loaded from the data directory.** Declarative adapters are JSON driven by a
  generic driver. The daemon holds the RPC token, spawns agents and knows every credential root;
  executing a file anything on the machine can write would put all of that behind a file permission.
  A declaration also cannot grant itself MCP tools, a mintable session id, metering or a quota probe —
  each is refused with a test.
- ⛔ **An agent's helper gets a per-session token, never the daemon's** (t1137). `/agent` refuses the
  daemon token and `/rpc` refuses an agent token; an agent token reaches only the worker tier, only
  for its own session (`sessionId` is written from the token), only while that session has an open
  run, and 30 times a minute. The `agent-bin/` shims are the one file in the data directory anything
  *executes* — agents run them, the app never loads them — so their text is fixed and carries no path
  or token. See mcp.md §6.
- ⛔ **A spawned CLI gets `spawnEnv()`, never a copy of `process.env`.** It denies the whole
  `CLAUDE*` / `ANTHROPIC_*` namespace **by prefix**, because a Claude Code session's environment
  carries ~20 such variables and a daemon started inside one would hand every worker the operator's
  own session handle. Deny by prefix, not a whitelist of what to keep: a whitelist must enumerate what
  a CLI needs on three platforms, and one omission is a spawn that fails untraceably. Each adapter
  still deletes its own provider's API keys afterwards. Muse also pins `GH_CONFIG_DIR` to the host's
  original gh config location before replacing `XDG_CONFIG_HOME` for its own account isolation.
- ⛔ **Nothing about one machine may be hard-coded.** No absolute path from your own disk, no account
  directory names, no assumption that any CLI is installed. The app must open on a clean profile with
  zero workers, say so, and offer the wizard.
- ⛔ **Preference never widens authority.** `finishPolicy` (fleet → project → task) says what *should*
  happen; `mandate.allowed ⊇ 'land'` says what *may*. The mandate is inherited down a lineage so an
  agent-spawned subtask cannot grant itself more than its parent had — so nothing settable in a UI may
  touch it. A dropdown that could would be a privilege escalation with a nice label.
- ⛔ **Somebody else's repository is reached only on a person's click** (t903). No finish policy
  opens a pull request on, or pushes a trunk to, a repository the operator does not maintain
  (`viewerPermission` below ADMIN/MAINTAIN, `repotrust.ts`; `originRefusal` in `landing.ts`, checked
  in `canLand` and again in `land`). The one path that does is **Propose upstream**, and its request
  carries the base sha and commit list the person was shown; the daemon re-reads both and refuses on
  any difference. Measured motive: t902 opened PR #116 on `Optiscaler-Client/Optiscaler-Client`
  unattended, 2026-10-03. [`landing.md`](landing.md) § *Never on somebody else's repository unasked*.
- ⛔ **A sandbox is widened only by what the operator or the workspace actually needs, and a
  widening inherits the same direction a mandate does.** `adapters/grants.ts` derives the two the
  *workspace* forces — a worktree's git metadata, and whatever a link inside it points out at — and
  `grantedDirsFor` (`attachments.ts`) resolves the one the *operator* chose: the folders attached to
  this task and to its ancestors. ⚠️ **Downwards only, and per task, never per adapter.** A piece a
  planner files inherits the planner's folders because the planner held them; a parent never gains
  one only its child was given; and no adapter decides what it may reach — it is handed a resolved
  list and spells it as its own grant flag. ⭐ Both halves exist because the same failure was measured
  twice: t56 (a worktree that could edit and never commit) and t461 (a piece told to edit a second
  repository, spawned with no grant for it, reporting the work done and that part blocked).
- ⛔ **Unattended judgment gets no tools.** A consult is asked a question and replies with JSON
  validated against a **closed set**: a worker id must be a candidate that was offered, a model one
  the cost model can price, a dependency index must point backwards. If a real reply keeps failing
  validation, the *prompt* is wrong — never widen a closed set to make a reply fit.
- ⛔ **First establish there is a reply.** A `result` record carries `isError`, and a turn that ended
  in an error carries the *vendor's* words where the answer would be — which parse perfectly well and
  satisfy nothing. Measured 2026-09-09: codex reports `{"type":"error","status":400,…"The
  'gpt-5.4-mini' model is not supported when using Codex with a ChatGPT account."}` as a turn, and
  `reviewer.ts` fed that envelope to `extractJson`, so **2** reviews were stored as *"the reply
  omitted required `rubric_version`"* and **31** more, whose error was a usage limit with a reset
  time in it, as *"the reply contained no JSON object"*. ⚠️ Every one of those blamed a model's
  formatting for something only the operator could fix, and each was a fact about the **fleet** filed
  as a fact about a model's JSON. The rule the previous bullet states is only sound once this one
  holds: a validation failure means the prompt is wrong *if there was an answer to validate*.

### Process lifecycle

- ⛔ **The daemon is *asked* to stop, never killed.** `daemon.shutdown` makes orchestratord run its
  own wind-down — loops, tailers, sessions, lock, endpoint file, database — and the app's quit path
  uses it when the tray is switched off. Reading `orchestratord.json` for a pid and killing it would
  strand a lock file and a half-written database even if the pid were trustworthy, which it is not.
  ⚠️ Shutting it down ends every live session, so anything that asks must ask a person first when work
  is in flight. The tray switch lives in main's own `ui-settings.json`, not the daemon's settings
  table: main must be able to read it when the daemon is *not answering*, which is when it matters.
- ⛔ **Never kill a process by image name.** Not in code, not in a shell, not "just this once" in a
  test. `taskkill /IM electron.exe` and `pkill -f node` take out the user's editor and their other
  agent windows. This app kills **only PIDs it recorded itself**, and stops when the pid it stored no
  longer matches the process it started.
- ⛔ **Never kill a bare pid either.** Pids are recycled: a process you spawned can exit, the OS can
  hand its number to something else, and a `finally` block firing seconds later kills a stranger. Read
  the command line and check it is yours — both `ownsProcess()` and the harness's `killTree()` do. If
  the command line cannot be read, the answer is **no**.

### Work, holds and evidence

- ⛔ **A contended resource is a hold, never a failure.** `claim()` returning null means *not yet*.
  Contention is a `Contended` error the tick returns to `ready`; `poolPressure` holds the task before
  `chooseTarget` can spend a consult on it. ⚠️ A hold, **not a dependency edge** — an edge outlives the
  contention that created it, so a P0 filed a minute later would queue behind it; a hold is re-decided
  from `schedulingOrder` every tick, which is what makes priority mean anything. ⚠️ Keep the retry
  narrow: only contention meets a different world on the next attempt.
- ⛔ **Every held status needs something that ends the hold.** `admit()` in `tasks.ts` is the only
  thing that re-admits a `blocked` task; `admitScheduled()` looks at `scheduled` and nothing else;
  `resumeQuotaPaused()` is the clock for `paused_quota`. A second copy of `admitDependents` in
  `scheduler.ts` re-set each dependent to the status it already had, so for months **no completed task
  ever unblocked anything**. Never reimplement it. A new held status owes a releaser too.
- ⛔ **A task that settles admits its dependents inside `setStatus`, on the transition into
  `completed`, `failed` or `cancelled`.** It was the caller's job until 2026-09-04, and most of the
  seven paths that settle a task never did it: `relandTask` — a failed landing driven home by hand —
  and `decomposeTask` skipped it outright, and on the failure and cancellation paths a `settled`
  edge (the one `task_split` writes, so a planner is woken by the pieces that *failed*) was released
  by nothing outside `cancelTask`. Measured: t192 was landed by hand at 14:40, and t193 was still
  `blocked` behind it when a person looked. A `blocked` task holds no clock, no worker and no
  session, so **nothing about it ever expires** and one missed event strands it permanently. A Plan
  & Split planner closes its active run and asks its session to stop in the same successful
  `task_split` path that writes `blocked`; it never waits for the CLI to obey its stop instruction
  before its agent-time clock stops. ⚠️ The four planners that ran before that landed had their ends
  moved back onto their splits by migration 57 — each was carrying about 47 minutes of waiting,
  which is one session idle timeout, as work.
  ⚠️ `admit()` still decides per edge, so an ordinary `completed` edge is unmoved by a failure.
  ⚠️ The backstop is `admitBlocked()` on the tick, which re-reads every blocked row against the world
  and logs at warn when it releases one — a release there means a bug above it. ⚠️ Admission now
  lands a moment *before* the settling task's workspace is released, so a dependent can reach `ready`
  and find the pool full: that is a hold, and the next tick runs it.
- ⛔ **Every gate on whether an *account* may be handed a turn lives in `eligibility.ts`, in one
  list.** Work and judgment both read it; they kept their own copies until 2026-08-27 and the copies
  drifted. A gate that needs to know *what is being asked* belongs at the call site; anything true of
  the account itself goes in the shared list.
- ⛔ **A reply to a task that has stopped is a new run on the same thread, never a note that waits.**
  Work needs a **run** to be visible, gated and billed. `continueTask()` re-queues and the scheduler
  routes it; the same worker, workspace and session win because `warmSessionFor` scores them highest,
  not because anything hard-codes them.
- ⛔ **`task_complete` is the only MCP completion signal; an adapter without MCP gets an equally exact
  `TASK COMPLETE:` prompt contract.** A terminal status alone never proves success: t163 (2026-09-03)
  returned `ERROR` after its completion prose. The scheduler accepts that error only beside the exact
  contract line, never by reading intent from a paragraph. A run is one attempt — whether the *task*
  is done is a separate question. `completed` on a run beside `awaiting_human` on its task is not a
  contradiction, and the UI has to say so.
- ⛔ **A clock-issued compaction ends the run it interrupted when its boundary lands.** `/compact`
  takes over the active turn; after the boundary the CLI is waiting for input and the displaced turn
  can no longer report `task_complete`. The session is closed, the run is recorded as `blocked`, and
  the compacted conversation and workspace are preserved for a person to resume. Agent-initiated and
  automatic CLI compactions do not end a run; a pre-prompt resume compaction has a boundary waiter
  that continues its run, and `revive_compact` has no open run to end.
- ⛔ **An agent has two ways to end a run, and calling neither leaves the task reading `running` for
  ever.** `task_complete` reports success; `await_human` reports that the agent has gone as far as it
  can and the rest is a person's. An ordinary run stays open until one of them arrives — that is the
  whole of its contract — so a turn that merely ends holds the run, the workspace and the worker slot
  until the daemon dies. Measured on t226, 2026-09-05, where an agent told *"I will close this out
  myself"* obeyed, stopped, and had nothing it could call to say so. ⚠️ `await_human` ends the run
  `blocked` and claims nothing about the work; it is not a quieter completion and the prompt names it
  appended to the one asking for completion, never beside it.
- ⛔ **An agent that calls neither is no longer left there, because "the agent will remember" is not a
  mechanism.** The same defect was reported twice in one day — t249, then t254, which was filed to fix
  it and did it to itself. Measured on t254, 2026-09-06: closing summary written at 21:08:16, no
  `task_complete`, and the run still open and the task still `running` **forty-five minutes later**,
  when an unrelated daemon restart reconciled it. So the `result` record now writes down *that the
  turn ended without a terminal signal* (`idleTurns`), and `runWatchdogs` acts on the note once
  `quietSince` proves nothing has happened for `IDLE_TURN_AFTER_MS` (3m) — checking the session's
  process tree so active child processes (e.g. background tests) with CPU burned *since the turn ended*
  defer parking (`idleTreeVerdict`; the baseline is read at turn end, so one check decides — measured on
  t946, 2026-10-07: without it every idle turn read *running* for 6m, twice the grace) — the
  grace exists because everything the daemon does to an idle session (wrap-up, `/compact`, a reply)
  starts a request and clears the note. The pane is told meanwhile: `idleSince` (`idlestate.ts`) makes it
  read *turn ended*, not *working* (t950). ⚠️ The action is `parkForHuman`, i.e. the `await_human` verdict
  the agent should have reached itself: run `blocked`, task at `awaiting_human` carrying the agent's
  complete final message, session kept warm, **nothing landed, committed, graded or discarded**. It reads no
  completion out of prose — not even a literal `TASK COMPLETE:` line, which is a contract given to
  adapters that cannot call the tool. Pinned by `idleturn.test.ts`.
- ⛔ **A turn that ended is not a task waiting on a person while the agent has jobs running** (t987 ←
  t962). Claude's stream carries `system/background_tasks_changed` — the CLI's complete list of
  background jobs, measured 2026-10-07 on 2.1.294 (one `sleep 12` with `run_in_background`): it arrives
  *before* the `result` and `tasks: []` after the job ends, a moment before the CLI wakes the session
  with a new turn. `backgroundtasks.ts` holds it per session (in memory). With a job listed, a **work
  run** is not handed over by the idle-turn watchdog (and the pane does not read *turn ended*); a
  **conversation** keeps its run open and the task `running` instead of resting at `awaiting_human`
  (`endConversationTurn`; reply posted, one `conversation.background_hold` line). Owed landings, a
  finish asked, delegated pieces and a quota wrap-up still win (`shouldHoldOnBackground`). Exits: the
  wake (a second turn decides again), the list emptying with no wake for `BACKGROUND_WAKE_GRACE_MS` (3m,
  *not measured*; `holdReleaseDue`), session exit — and while a job still runs the stall watchdog
  (24 min flat CPU) is the only bound. ⚠️ Claude only: other adapters emit no such record.
  Pinned by `backgroundhold.test.ts`, `backgroundtasks.test.ts`, `idleturn.test.ts`.
- ⛔ **`awaiting_human` must say what it wants and offer somewhere to answer.** Every hand-off to a
  person writes its reason onto the task, and `resolveTask()` records the answer.
- ⛔ **Cancel is not delete.** Cancel winds a run down through the preemption protocol into a resting
  state and destroys no work. Delete is separate, human-only, soft by default, and **never removes
  runs** — they are the estimator's training data and the record of real spend.

### Three objects, and the differences are load-bearing

A **Task** is schedulable, durable, and outlives every session. An **Approval** blocks one live
session, has a **closed** answer set, a deadline set by that session's cache expiry, and an answer
that can become a project rule. A **Question** blocks a session too, but its answer set is written by
whoever asked and its answer is *content*, so it can never be a rule.

⚠️ An unanswered approval **denies**; an unanswered question **parks** and stays open. ⛔ However it
arrived, a question is a `Question` row — a channel that detects a question and does not file one
produces a question nobody can reply to.

### Workspaces and branches

- **Agents work in a pooled worktree, never the trunk — unless the task chose the trunk.** The
  branch is named after the *task* (`warmstart/t123-…`), never after the workspace it landed in.
- ⭐ **Trunk mode** (t401, 2026-09-12). `workspaceMode` is `worktree` or `trunk`, resolved task →
  project (`workspaces.mode` in `project.json`) → `worktree` by `resolveWorkspaceMode`, and fixed
  once the task has run. A trunk task has **no branch**: it takes the project's `trunk:<id>` resource
  (one member, the root, one holder — `claimTrunk`), is dispatched onto whatever the checkout holds and
  told what that is (`trunkArrivalNotice`), and commits straight onto the target. ⛔ The trunk is a
  separate resource from the pool, and `parkWorkspace` refuses the project root outright, so nothing
  that parks, stashes or switches a pool member can reach it. A resting trunk task keeps the lease
  (its files are there); `sweepTrunkLeases` on the tick gives back a settled one. Its finish is
  `decideTrunkFinish`, and the rest is in [`landing.md`](landing.md#working-in-the-trunk).
- **A new task starts from the ref its finish policy will rebase onto**: the local target for
  `merge-local`, otherwise `origin/<target>` when it exists. A subtask starts from its parent's
  branch while that branch still carries work the trunk lacks; after the parent lands it uses the
  trunk. An existing clean branch with no commits of its own is fast-forwarded to the same base.
- ⛔ **A slot does not arrive clean.** `switch --detach` carries uncommitted changes with it, so
  parking frees a member's *branch* and leaves its *edits* for whoever claims it next. **Committed if
  there is a branch, stashed if there is not, `reset --hard` never.**
- ⭐ **The branch, not the stash, is the carrier**: a stash belongs to a *repository*, so it does not
  reach the workspace the next run claims. A rescue commit carries a `Multi-Agent-Controller-Rescue`
  trailer and ⛔ may not land while it is still the tip.
- ⛔ **A task branch at rest is invisible to anything that reads a workspace.** A finished task's
  branch is checked out nowhere. Enumerate `refs/heads/` when the question is about branches; read a
  workspace only for what is *in* one.
- ⛔ **The tool never writes a commit, and never destroys work.** Committing is the agent's job. Work
  the tool declines to land is preserved where it is and surfaced under **Loose ends** — preserving it
  silently is only half a fix. Full spec: [`landing.md`](landing.md).
- ⭐ **Dynamic pool scaling and lock hygiene** (`worktrees.ts`). `ensurePool(project)` is serialized per
  project so concurrent dispatches do not race against a slow `git worktree add` holding `index.lock`.
  Stale locks (`index.lock`, `HEAD.lock`) left by crashed git processes are swept before preparing or
  switching worktrees. Reducing pool size is graceful: idle extra slots are detached/parked cleanly,
  while occupied slots are allowed to complete their claims before retiring. Retired slots numbered
  above `poolSize` (`wsN`, `N > poolSize`) appear in `measurePoolStorage`'s `extraMembers` and can be
  deleted from disk via operator-confirmed `prunePoolWorktrees(project, { extrasOnly: true })` (which
  also rescues uncommitted changes first and keeps claimed slots). A pool of **zero** is
  trunk-only: no worktrees at all, every task takes the trunk lease serially, and the idle
  directories are removed from disk by operator-confirmed `prunePoolWorktrees` — parking never
  deletes, whatever the size.
- ⭐ **Opt-in slot pruning, shared dependency stores, and CoW seeding** (`worktrees.ts`,
  `projects.ts`, `depstore.ts`, `cow.ts`). `workspaces.pruneOnRelease` clears declared ignored
  untracked directories on slot release. `workspaces.dependencyStore` (`pnpm`, `npm-cache`, `hook`)
  directs installs to machine-local `<dataDir>/dep-stores/<label>-<hash>` via injected env vars
  (`WARMSTART_DEPENDENCY_STORE`, `PNPM_STORE_DIR`/`npm_config_store_dir`, `npm_config_cache`) and
  external fingerprint stamps (`stamps/`, excluded from measured store bytes) inside
  `prepareWorkspace`, never runs on trunk, and never symlinks `node_modules`. `workspaces.cow`
  probes volume CoW support (`ReFS` block clone, `APFS` `cp -c`, Linux `cp --reflink=always`) and
  seeds new pool slots when supported, otherwise warning *"this volume cannot clone; slots are full
  copies"* without falling back to byte copies. `measurePoolStorage` (extending `measurePoolSizes`,
  10-minute slot-size cache) reports active slot sizes, any retired `extraMembers`, volume CoW
  capability, and store bytes (`null` when unpopulated).

## 5. Layout

```
src/main, src/preload   Electron shell. A window host and nothing more
src-tauri/              Tauri 2 desktop shell (28-method AgentyardApi + lifecycle)
src/renderer            React UI. Tokens in src/renderer/src/styles/tokens.css  → ui.md
src/daemon              orchestratord: scheduler, PTYs, store, adapters
src/mcp                 the MCP server the agent CLI spawns                     → mcp.md
src/shared              types crossing a process boundary (protocol, ipc, tasks)
crates/warmstart-*      15-crate Rust backend workspace (daemon, agent, mcp, core, …)
costmodels/             versioned pricing data                                  → cost-model.md
test/                   the .mjs suites that drive a built app                  → testing.md
scripts/                ensure-electron, build-rust, build-mac.sh, build-win.ps1 → development.md
.claude/skills/         /commit commits locally, /push publishes                → development.md
```

## 6. Rust backend & Tauri 2 shell

Alongside the Electron + Node runtime, Warmstart maintains a 15-crate Rust workspace under
`crates/warmstart-*` (`protocol`, `core`, `os`, `db`, `pty`, `agent`, `mcp`, `vcs`, `cost`,
`adapters`, `scheduler`, `workflow`, `runner`, `remote`, `daemon`) and an optional Tauri 2 desktop
shell in `src-tauri/` (excluded from the root `Cargo.toml` workspace so it builds independently).

- **Tauri 2 shell & renderer bridge**: `src-tauri/` exposes the 28-method `window.agentyard`
  (`AgentyardApi`) surface and daemon lifecycle while preserving the token security boundary
  (token types omit `Serialize` and redact `Debug`). Before React mounts, `src/renderer/src/main.tsx`
  calls `installTauriAgentyardBridge()` from `src/renderer/src/lib/tauri-bridge.ts`, which installs
  the Tauri invoke bridge only under `__TAURI_INTERNALS__` and leaves Electron's preload API
  untouched. `tauri-bridge.ts` multiplexes Tauri event listeners per channel and ref-counts
  `set_session_stream_interest` (from `Terminal.tsx`/`SessionStream.tsx`) so `src-tauri` drops
  high-volume `session.data`/`session.stream` payloads with a zero-alloc type peek whenever no
  pane needs them (avoiding WebView2 `ExecuteScript` V8 compilation churn). On Windows, `src-tauri`
  passes trimmed `additionalBrowserArgs` (in-process software rendering, background networking
  disabled, preserving wry's `msWebOOUI,msPdfOOUI,msSmartScreenProtection` disables), manages
  WebView2 `SetMemoryUsageTargetLevel`/`TrySuspend`/`Resume` on focus/minimize/tray hide (skipped
  under `WARMSTART_HEADLESS=1`), isolates `WEBVIEW2_USER_DATA_FOLDER` under `<dataDir>/ui/EBWebView`
  whenever `WARMSTART_DATA_DIR` is overridden, and runs a 2-thread Tokio pool (daemon: `2..=4`).
  Memory hygiene (`t1717`): `task.list` accepts optional `completedLimit` so `App.tsx`/`Dependencies.tsx`
  fetch open tasks only (`completedLimit: 0`) and `Flow.tsx` fetches `MAX_COMPLETED_CARDS` closed rows
  plus exact totals from `task.page`; `App.tsx` prunes closed tasks on live updates and isolates 1s
  `useNow()` clocks in local wrapper components; `resource.list` filters dead `session:*` rows with
  no open claims (rows stay in SQLite because `resource_claims` cascades on delete); the daemon
  broadcasts events as `Arc<str>`, frees `closing_reply` backing buffers on turn settle, caps
  retained finished sessions at `6` (64 KB scrollback), and calls `Db::shrink_memory()` every 30
  scheduler ticks.
- **Default-on native binary resolution & Node fallback (Wave 9)**: `src/main/daemon.ts`
  (`resolveRustDaemonBinary`) and `src/daemon/rustbin.ts` (`resolveRustBinary`) prefer native
  `warmstart-daemon`, `warmstart-agent`, and `warmstart-mcp` binaries by default whenever present
  under Electron `resources/bin/`, `bin/`, or `target/{release,debug}/` (or via explicit
  `WARMSTART_DAEMON_BIN` / `WARMSTART_AGENT_BIN` / `WARMSTART_MCP_BIN` overrides), and fall back
  transparently to the Node scripts when absent (clean profiles, Node-only CI). Set
  `WARMSTART_RUST_DAEMON=0` or `WARMSTART_RUST_BINARIES=0` to force the Node path explicitly
  (`WARMSTART_RUST_BINARIES=0` overrides inherited `WARMSTART_AGENT_BIN`/`WARMSTART_MCP_BIN` so
  tests running inside a daemon-spawned session never invoke the host native helper by accident).
  `scripts/pack.mjs` stages available `target/release/` sidecars into `out/rust-bin/` (`resources/bin/`
  via `electron-builder.yml` `extraResources`, alongside `costmodels/` and `benchmarks/`), leaving
  `out/rust-bin/` empty when none are built or `--no-rust` is passed.
- **Measured `v0.3.18` parity status** (`HANDOFF.md`, `2026-12-26`): **185/185** `RpcMap` methods
  in `src/shared/protocol.ts` routed and verified with 0 HTTP 404s (`node test/rust-rpc-coverage.test.mjs`),
  **226/226 passed, 2 skipped** on `WARMSTART_TEST_RUST_DAEMON=1 node test/daemon.test.mjs` (the
  2 skips are POSIX-only `stty`/`sh` probe PTY checks on Windows), **604/604 passed, 4 skipped**
  on default-on `npm run test:ui` (the 4 skips are viewport-width checks < 1050px), and **21/21** on
  `npm run test:pack` (default-on Rust sidecars + live CLI versions from `adapter.detect`).
  Wave 8 (`crates/warmstart-daemon/src/runtime/`) wires live `prompt_dispatch`, `turn_handler`,
  zero-token `watchdogs`, and `auto_land` (with `CheckPassCache` and trunk leases) into
  `scheduler_loop.rs` and `lifecycle.rs`, verified end-to-end by `tests/wave8_e2e.rs`.
  `StallDetector` ignores early samples (`< MIN_SAMPLE_GAP_MS` after `reported`) instead of
  resetting the confirmation clock; on confirmed stall `watchdogs` closes any open `runs` row as
  `blocked`, records `hold_reason` (preventing duplicate `SessionExit` notices), and closes the
  owned session tree via `warmstart_os::kill_process_tree` with a 2s pipe-drain guard so an
  orphaned descendant holding stdout/stderr cannot wedge exit.
  On startup, `lifecycle.rs` reconciles orphaned state in order before serving RPCs:
  `reconcile_orphaned_sessions_on_startup` (marks non-terminal `sessions` `abandoned`, removes MCP
  configs, and stops live orphans only when `mints_session_id` is true and `process_owns_session`
  verifies the exact session ID in the command line), `reconcile_claims_on_startup`,
  `reconcile_tasks_on_startup` (moves stranded `running`/`assigned` tasks to `awaiting_human` and
  `cancelling` to `paused_user`, closes leftover open `runs` with `RESTART_REAP_NOTE`, and wakes
  `landing_queued` or trunk-blocked `awaiting_human` tasks carrying undelivered human follow-ups),
  `reconcile_consults_on_startup`, `reconcile_reviews_on_startup`, and
  `sweep_settled_task_questions`. On clean shutdown, `finish_teardown` stops the scheduler first,
  awaits `close_and_wait` in parallel across live sessions (marking them `closed` in SQLite), and
  logs any runner event-bridge lag so missed exits cannot go silent; at runtime,
  `park_orphaned_run_tasks` catches `running` tasks whose open run has no live session in
  `SessionRegistry` (exempting in-flight landings), closing the orphaned run, marking the session
  `abandoned`, releasing claims/trunks, and parking the task in `awaiting_human`.
  Wave 10 adds native `helpers` (per-session MCP config with strict `WARMSTART_TIER` + pure-ASCII
  `warmstart-agent` shims), zero-token `quota_poller` (`.claude.json`, `codex app-server`, `agy`/`muse`
  screen parsers, empty-probe non-wipe guard), and incremental `transcript_tailer` (`claude-code`
  `iterations[]`/`ephemeral_{1h,5m}`/`compact_boundary` and `muse-code` metering).

### The daemon's modules

| File | Owns |
|---|---|
| `index.ts` | entry: lock, db, server, poller, scheduler, tailer wiring, shutdown |
| `server.ts` `api.ts` `api/` | HTTP + WS on 127.0.0.1, bearer token; `api.ts` spreads the five domain files in `api/` into one table (§1), and `api/support.ts` holds the types and validators they share |
| `db.ts` | `node:sqlite` + numbered migrations → [`data-model.md`](data-model.md) |
| `paths.ts` | the data directory, and the legacy-install adoption |
| `scheduler.ts` | `tick`, dispatch, the watchdogs, `continueTask` → [`routing.md`](routing.md). Scoring, session residency, turn-end handling and the resolution RPCs are split into the five files below it |
| `prompt.ts` | `promptFor` and its helpers — what an agent is actually told, what a resumed turn withholds, and what `recapTurns` gives back to a cold successor of a conversation already under way |
| `scoring.ts` | `chooseTarget`, the score arithmetic and its explanation (`formatScore`, `briefScore`, `scoreLegend`), `poolPressure` |
| `residency.ts` | session residency and worker capacity — `atCapacity`, the reservation counters, `leastValuableResident`, `sessionLeaseId`, `evictableResidents` |
| `turnend.ts` | what happens when a turn ends — `onSessionExit`, `onStreamResult`, the two MCP-less prompt contracts (`needsDecisionIn`, `taskCompletionIn`), the idle-turn note, `overloadFailureRetry`, `deadOnArrival` |
| `resolutions.ts` | RPC-driven actions, not scheduling: every Resolve & retry cause (`resolveConflictOnTask`, `resolveChecksOnTask`, `resolveCommitOnTask`, `resolveTrunkMovedOnTask`, `resolveRetryOnTask`), `pendingWorkFor`, `commitConversation`, `landConversation`, `relandTask` |
| `eligibility.ts` | ⛔ the account gates, in ONE list |
| `tasks.ts` | the DAG, admission, mandates, budgets, runs |
| `sessions.ts` | pty and stream transports, reaping, resuming a closed conversation |
| `transcript.ts` | metering: iterations, TTL split, the cache clock's inputs |
| `cacheclock.ts` `compaction.ts` | moves 1–6 plus `revive_compact`, and the ledger that records the ask |
| `reserve.ts` `objective.ts` `costmodel.ts` `estimator.ts` | the cost intelligence |
| `quota.ts` `stream.ts` | the staleness ladder, the self-pacing poller, live rate-limit signals |
| `controller.ts` `judgment.ts` `chat.ts` | the consult queue, the five events, the one tooled session |
| `finish.ts` `landing.ts` `worktrees.ts` `depstore.ts` `cow.ts` `conflict` paths | → [`landing.md`](landing.md) (worktree pool, disk track) |
| `conversations.ts` `sharing.ts` | → [`sessions.md`](sessions.md) |
| `split.ts` `debate.ts` `debatecost.ts` | the two fan-out shapes and their safety boundaries: `split.ts` files a Plan & Split atomically; `debate.ts` seats a debate, runs the round loop, checks citations, reports flips and validates the agreement; `debatecost.ts` prices one before it exists. ⛔ Both boundaries live here rather than in the MCP tool for the same reason — expensive to get wrong, cheap to test against a temp database with no agent, no prompt and no UI in the way |
| `approvals.ts` `questions.ts` | the two interrupt objects |
| `resources.ts` | the broker: `exclusive`, `counted`, `rate_limited` |
| `adapters/` | per-CLI integrations, capabilities as data → [`adapters.md`](adapters.md) |
| `vcs/` `vcsmigration.ts` | `VcsDriver` interface, `VcsCapabilities`, `gitDriver`, colocated `jjDriver`, `driverFor`, and local `git` ⇄ `jj` migration (`migrateProjectVcs`, `listVcsMigrations`); workspace pool, landing, `conversationland.ts`, `taskdiff.ts`, `disown.ts`, `prompt.ts`, `resolutions.ts`, and `delegation.ts` gate mechanics on `driverFor(project)` capabilities (`autoSnapshot`, `storedConflicts`, `opLog`) |
| `which.ts` `git.ts` `spawn.ts` | PATH resolution — node-pty does not do it; and the shared git / promise-based `execFile` runners |
| `stats.ts` | shared medians: `null` is no series, never a measured zero |
| `activetime.ts` `activity.ts` `log.ts` | agent time, the live peephole, the daily log |
| `testkit.ts` | ⛔ test-only shared L1 fixtures — never bundled, never imported outside `*.test.ts` |
| `../shared/policy.ts` | cross-process preference resolvers; task/project/fleet choices never widen a mandate |
| `../shared/ansi.ts` | `stripAnsi`, for prose only — the daemon cleans check output as it writes it and the thread cleans what was written before; `resolveRetryCauses` in `../shared/tasks.ts` is the one classifier of a failed landing, read by the card and by `resolveRetryOnTask` |

`src/daemon/vcs/` (`driver.ts`, `git.ts`, `jj.ts`, `index.ts`) defines the `VcsDriver` / `VcsCapabilities` contract, `gitDriver`, colocated `jjDriver` (with `jjConflicted`, a `>= 0.46.0` version guard and the 106-character root guard from the t1393 spike), and `driverFor`. Both `'git'` and `'jj'` route workspace pool operations (`worktrees.ts`), landing strategies (`landing.ts`), conversation branch rotation (`conversationland.ts`), task diffs & file content (`taskdiff.ts`), foreign-commit disowning (`disown.ts`), agent prompt/arrival contracts (`prompt.ts`, `scheduler.ts`), recovery asks (`resolutions.ts`), and delegation instructions (`delegation.ts`) through `driverFor(project)` capabilities rather than VCS-name branches, while `vcsmigration.ts` provides reversible local `git` ⇄ `jj` migration (`project.migrateVcs`) with `reloadProject` / `relocateProject` preserving local VCS overrides across shared `.warmstart/project.json` files, and `projectsetup.ts` supports initializing a new project directly as colocated `'jj'` (`ProjectCreateRequest.initVcs`, checked via `probeJjBlockerSync` and initialized via `initColocatedJj` / `refreshColocatedJj`).
