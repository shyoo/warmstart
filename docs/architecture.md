# Architecture

Warmstart's runtime, background loops and invariants.

> **Audience:** anyone changing the daemon, the shell or the protocol.
> **Authority for:** process topology, loop cadences, the RPC/IPC surface, the data directory, the
> architecture invariants.
> Domain words are defined in [`glossary.md`](glossary.md); scoring lives in
> [`routing.md`](routing.md); the schema in [`data-model.md`](data-model.md).

---

## 1. Runtime

```text
React renderer (src/renderer)
  │ window.agentyard over Tauri IPC
Tauri desktop host (src-tauri)
  │ authenticated HTTP /rpc and WebSocket /events on loopback
warmstart-daemon (crates/warmstart-daemon)
  │ spawns agent CLIs with a PTY or structured stream and configures their tools
Agent CLI → warmstart-mcp over stdio, or warmstart-agent via the shell
```

The Tauri host owns the local daemon endpoint credential. The renderer sends typed RPC requests
and receives filtered events through `tauri-bridge.ts`. `session.data` carries terminal bytes.
The daemon lives independently of the window so the fleet can keep moving across quota windows.

At startup the daemon obtains the PID lock, opens SQLite, loads cost models and adapters,
reconciles orphaned sessions, claims, tasks, consults and reviews, and starts the server and
loops. It publishes `orchestratord.json` after initialization. Tauri retries discovery on a
2s → 5s → 15s → 30s backoff and reads failed starts from the daemon log
([host lifecycle](../src-tauri/src/daemon.rs), [daemon lifecycle](../crates/warmstart-daemon/src/lifecycle.rs)).
The PID lock checks the process start time and the recorded native executable. Legacy script hosts
whose executable is shared with other processes require command-line evidence of the daemon script.

| Caller | Path |
|---|---|
| Renderer | `window.agentyard.rpc` → Tauri `rpc` command → daemon `POST /rpc` |
| MCP server | Reads the local endpoint and calls `POST /rpc` with the daemon credential |
| Native agent helper | Uses its per-session credential with `POST /agent` |
| Phone or paired desktop | Separate listener and device credentials. See [Remote access](remote.md) |

The loopback listener and the remote listener have separate credentials. Remote scopes are
defined by [the phone allowlist](../crates/warmstart-remote/src/policy.rs) and
[the desktop denylist](../crates/warmstart-remote/src/desktoppolicy.rs). Phone access is gated per
project. The [RPC catalog](../src/shared/protocol.ts) describes the wire contract and the
[live registration check](../test/rust-rpc-coverage.test.mjs) checks it against the Rust dispatcher.

The host owns the one-shot **When done** power action. It uses task and session state to hold
while work is open, then gives the operator a 60-second cancel window and checks again before
calling the OS. Paired desktops have no authority over this action. Closing the local window can
offer **Cancel**, **Leave them running** or **Stop**, using a request ID and a closed set of answers.
**Stop** asks the daemon to shut down through RPC.

## 2. Three loops

Performance sampling ([daemon metrics](../crates/warmstart-daemon/src/performance.rs)) adds no model calls: a five-second loop-delay/
utilization sample and bounded timing/count/size metadata around RPC dispatch, encoding, event
broadcast and pricing. `diagnostics.performance` is desktop-only; see
[`external-task-debugging.md`](external-task-debugging.md#investigating-responsiveness) for scope.
The shell and Attention share a task snapshot and patch event rows; task/run traffic never asks
the shell to rehydrate history. View reads keep one active request plus one latest follow-up.
Pricing remains synchronous and exact, with an interval sweep and binary anchors replacing the
full historical span scan; moving the single mutation owner is not part of this optimization.

| Loop | Cadence | Where | Spends |
|---|---|---|---|
| **Scheduler tick** | `TICK_MS` = 10s | [scheduler loop](../crates/warmstart-daemon/src/scheduler_loop.rs) | ⛔ **nothing** |
| **Controller drain** | `CONTROLLER_LOOP_MS` = 30s | [controller RPCs](../crates/warmstart-daemon/src/rpc/chat_controller.rs) | tokens, on judgment events only |
| **Quota poller** | self-paced, `probeDemand()` | [quota poller](../crates/warmstart-daemon/src/runtime/quota_poller.rs) | no tokens; opens a PTY per refresh. ⚠️ Reads **money** on the same pass — see below |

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

The CPU-based stall watchdog samples native process trees on Windows and Linux. On macOS, where
the sampler returns no reading, the watchdog leaves that run's CPU state unknown.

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

`controller.rs` drains a queue of `consults` (every 30s, or immediately when `controller_notify` is nudged for `smart_route`). Six judgment events: routing, **smart route**,
decomposition, failure triage, agent-filed work, and title summary. Each has a **closed answer set**
and a **deterministic fallback that fires on a timer** whether or not a controller ever replies: the
consult's own window (`consult_ttl_ms`: 45s default for `smart_route`, 90s for `route`), and one started consult waits at most what
is left of it, capped at `ANSWER_TIMEOUT_MS` = 4 min (`answerTimeoutFor`); the queue drains soonest
deadline first. `smart_route` tracks its own configurable hourly cap (default 60/hr) separate from the 20/hr cap on the other consults, and falls back immediately when disabled, unavailable, or capped. A consult runs in the adapter's `readOnlyPermissionMode`, never its default (t501:
Antigravity's default skips permissions, and a route consult spent four minutes running python
against `warmstart.db` while the task it was routing waited). With no controller account configured, the fleet behaves exactly as it would
without one.

### The quota poller

No fixed refresh clock. `probeDemand()` asks what the fleet is doing and the poller computes its own
delay, refreshing where something is about to act on the number — a run in flight, a parked task past
its reset, a live rate-limit warning (`requestUrgentProbe`) — **and on the operator's own idle
interval** for every account nothing is running on (t577). `ensureFreshQuota()` at the dispatch gate
and at run end shares the same ledger, so two terminals never open on one account.
Screen probes run an adapter's local preflight before launching its CLI. Muse Code requires a
nonempty `config/muse/auth.json` in the worker's isolation root because opening its TUI without
credentials starts browser sign-in. When the file is missing the probe returns a sign-in message.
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
for `warmstart` ([daemon paths](../crates/warmstart-daemon/src/paths.rs)). The host and daemon resolve the same directory.

```
<dataDir>/
  warmstart.db        SQLite, WAL
  orchestratord.json               { port, token } — 0600, the endpoint file
  orchestratord.lock               single-instance lock
  logs/                            one file per day, pruned after 14 days (tracing events mirrored via DailyFileLogLayer)
  backups/                         daily DB backups, newest 7 kept; orphaned sidecars removed on startup
  updates/                         downloaded installers, newest 2 finalized kept (.part preserved)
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
`adopt_legacy_data_dir` in the daemon moves the old directory; `Db::repoint_isolation_roots`
rewrites the absolute `isolation_root` of every worker inside it. The Rust daemon integration suite fails if either is
removed.

⛔ **There have been two renames, so both are a chain rather than a pair** (2026-09-09):
`warmstart` ← `multi_agent_controller` ← `agentyard`. `LEGACY_APP_DIRS` is ordered newest-first and
the **first name that exists wins** — never a merge, because merging two directories would have to
decide which copy of a credential root is current and there is no honest answer to that. The database
file inside is matched against *every* old name, since a migration that failed part-way can leave an
`agentyard.db` inside a `multi_agent_controller` directory. `repointIsolationRoots()` likewise loops
every legacy root, so an install that skipped a release is still carried.

Use an isolated copy for database inspection and performance measurements.
See [Debugging tasks](external-task-debugging.md) for read-only access.

### Environment variables

The Rust MCP and agent CLI readers support legacy variable prefixes for configurations already
on disk. The daemon writes current `WARMSTART_*` names when starting new sessions.

| Variable | Read by | Meaning |
|---|---|---|
| `WARMSTART_DATA_DIR` | everything | override the data directory. What tests use |
| `WARMSTART_TIER` | native MCP server | `worker` (default) or `controller`. ⛔ Written **only** by the daemon into the session's MCP config; an agent cannot promote itself |
| `WARMSTART_SESSION_ID` | native MCP server | which session a tool call belongs to |
| `WARMSTART_AGENT_TOKEN` / `_URL` | native agent helper | the `warmstart-agent` helper's per-session token, its `/agent` door, and what the shim runs. ⛔ Written **only** by the daemon into an `agentCli` session's environment; the token opens nothing but that session's worker tier while it has an open run (mcp.md §6) |
| `WARMSTART_HEADLESS` | `src-tauri/src/lib.rs` | smoke tests set this to keep the app window hidden |
| `WARMSTART_E2E` | `test/e2e.test.mjs` | the only gate on the only suite that spends tokens |
| `WARMSTART_AGENT_BIN` / `_MCP_BIN` / `_DAEMON_BIN` | Tauri host and Rust daemon | explicit path overrides for the Rust CLI helper, MCP server, and daemon binaries |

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
- ⛔ **The renderer uses the Tauri bridge for native operations.** The desktop host and daemon own process, filesystem and credential access.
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
  test. Image-name termination can take out the user's editor and their other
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
  In Rust (`warmstart-workflow`), `set_status` also calls `reblock_dependents` when a prerequisite
  leaves `completed`/settled so `ready` or `scheduled` dependents re-block immediately, and both
  `scheduler_loop` and `dispatch_planned_task` re-check `admit()` before dispatching any `ready`
  task (`t1718`).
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
- ⛔ **`task_complete` is the primary MCP/CLI completion signal; an explicit end-of-reply
  `TASK COMPLETE:` line (outside code fences, markdown-tolerant) is honored as a fallback across
  both `Conversation` and `Once` stream adapters.** A terminal status or bare exit alone never
  proves success: t163 (2026-09-03) returned `ERROR` after its completion prose. The daemon accepts
  the explicit contract line (and never infers completion from ordinary prose or mid-report mentions).
  A run is one attempt — whether the *task* is done is a separate question. `completed` on a run
  beside `awaiting_human` on its task is not a contradiction, and the UI has to say so.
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
  completion out of ordinary prose — only `task_complete` or an explicit end-of-reply `TASK COMPLETE:`
  line (outside code fences) completes a task. Pinned by `idleturn.test.ts`.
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

| Location | Owns |
|---|---|
| `src-tauri/src/` | Desktop IPC, daemon discovery and events, window state, power, updates, target selection and native credential storage |
| `crates/warmstart-daemon/src/` | Lifecycle, RPC dispatcher, live scheduler, quota/transcript polling, dispatch, turn handling, auto-landing and watchdogs |
| `crates/warmstart-db/` | SQLite store and schema migrations |
| `crates/warmstart-workflow/` | Task admission, run lifecycle, questions, approvals, delegation, reviews and landing |
| `crates/warmstart-scheduler/` | Eligibility, routing, objective weights and quota reserve |
| `crates/warmstart-runner/`, `crates/warmstart-pty/` | Agent session lifecycle, PTYs, transcripts and live activity |
| `crates/warmstart-adapters/` | Per-CLI integration and capability declarations |
| `crates/warmstart-os/`, `crates/warmstart-vcs/` | Process and path handling, git/jj, and worktree pools |
| `crates/warmstart-cost/`, `crates/warmstart-core/` | Cost catalog, pricing, quota arithmetic and shared helpers |
| `crates/warmstart-remote/` | Remote listener, pairing, scopes and notifications |
| `crates/warmstart-mcp/`, `crates/warmstart-agent/` | Agent tools over MCP and the native shell helper |
| `src/shared/`, `crates/warmstart-protocol/` | Types crossing a process boundary |
| `src/renderer/`, `src/mobile/` | Desktop renderer and phone web app |

The daemon startup reconciles sessions before claims and tasks. It stops live orphans only after
matching a session ID in the process command line. At shutdown it stops the scheduler, awaits
owned session teardown and releases the endpoint and lock. An orphaned-run watchdog handles
missed exits while the daemon is running. See `crates/warmstart-daemon/tests/t1719_startup_reconcile_and_watchdog.rs`.
