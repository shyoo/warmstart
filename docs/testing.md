# Testing

Four tiers, organised by what a failure would *cost* rather than by the usual pyramid — and the ways
a suite in this repository has reported a confident pass for code that was broken.

> **Audience:** anyone writing or changing a test, or wondering why a suite went green.
> **Authority for:** what each tier can and cannot prove, and the suite pitfalls.
> Build commands are in [`development.md`](development.md).

---

## 1. The tiers

| Tier | Command | What it drives | Spends |
|---|---|---|---|
| **L1** | `npm test` | `vitest`, `src/**/*.test.ts{,x}`, pure logic against the source | nothing |
| **L2** | `npm run test:daemon` | a live orchestratord over its own HTTP/WS RPC | nothing |
| **L3** | `npm run test:ui` | the built app, driven over the DevTools protocol | nothing |
| **L4** | `npm run test:e2e` | an agent in the loop | ⛔ **real tokens** |
| — | `npm run test:pack` | the **packaged** Tauri app (`test/tauri-smoke.test.mjs --require-bin`) | nothing |
| — | `npm run test:pack:electron` | the **packaged** Electron backup app in `release/win-unpacked` | nothing |
| — | `npm run test:tauri:pack` | Tauri packager overlay, version, icon, and script wiring checks | nothing |
| — | `npm run coverage` | L1 again, instrumented — see §4 | nothing |
| — | `npm run test:rust` | `cargo test --workspace` + `src-tauri/Cargo.toml` | nothing |
| — | `npm run test:rust:phase1` | compiled `warmstart-agent` + `warmstart-mcp` against mock HTTP/stdio | nothing |
| — | `npm run test:rust:daemon` | `target/debug/warmstart-daemon` HTTP/WS L2 smoke & parity suite | nothing |

`npm run test:all` is L1 + L2 + L3. That is the pre-commit set.

### Rust & cross-language verification

- **`npm run test:rust`** — runs all Rust unit and integration tests across the 15-crate workspace
  and `src-tauri/`. Requires `out/renderer` built (`npm run build`) when running `src-tauri` tests.
- **`src/shared/golden-parity.test.ts`** — runs inside L1 (`npm test`) and asserts that live TS
  functions in `src/shared/` match the JSON golden fixtures under `test/fixtures/shared-golden/`
  shared with `warmstart-core`.
- **`npm run test:rust:phase1`** (`test/rust-phase1.test.mjs`) — exercises compiled `warmstart-agent`
  and `warmstart-mcp` binaries against ephemeral `127.0.0.1:0` HTTP and stdio JSON-RPC mocks
  (bearer auth, `--args-file`, `--not-before`, exit codes, `WARMSTART_TIER` isolation).
- **`npm run test:rust:daemon`** (`test/rust-daemon-l2.test.mjs`) — drives `target/debug/warmstart-daemon`
  over HTTP/WS RPC and SSE streams.
- **`node test/rust-rpc-coverage.test.mjs`** — scans `src/shared/protocol.ts` `RpcMap` and
  `crates/warmstart-daemon/src/rpc/` and exercises every RPC method against `warmstart-daemon`
  (**185/185** verified with 0 HTTP 404s at `v0.3.18`).
- **`WARMSTART_TEST_RUST_DAEMON=1 node test/daemon.test.mjs`** — swaps the Node daemon in the
  full L2 suite for `warmstart-daemon` (**224/224 passed, 2 skipped** for POSIX-only PTY checks
  on Windows at `v0.3.18`).
- **`npm run test:ui`** — uses the default-on Rust `warmstart-daemon` automatically whenever a
  built binary is present (`target/{release,debug}/` or `resources/bin/`); set
  `WARMSTART_RUST_DAEMON=0` to exercise the Node daemon fallback (**604/604 passed, 4 skipped** for
  viewport width < 1050px on Windows at `v0.3.18`).
- **`npm run test:pack:electron`** (`test/pack.test.mjs`) — verifies Electron backup packaging:
  `resources/costmodels` is shipped and, when `resources/bin/` contains `warmstart-daemon`, confirms
  `warmstart-agent` and `warmstart-mcp` are staged beside it and drives the packaged daemon.
  Requests graceful `daemon.shutdown` before falling back to pid-verified `killTree`.
- **`npm run test:pack`** / **`npm run test:tauri:smoke`** (`test/tauri-smoke.test.mjs`) — spawns
  the newest built `src-tauri/target/{release,debug}/warmstart-tauri(.exe)` headlessly
  (`WARMSTART_HEADLESS=1`) with an isolated `WARMSTART_DATA_DIR`, confirming it starts its co-bundled
  `warmstart-daemon` sidecar, answers `/health`, serves all 5 cost models and all 5 built-in
  adapters (+ declarative probe), and reports the temp `dbPath` in `doctor.run` (**5/5** on Windows
  11 release binary, `2026-12-26`). `test:pack` passes `--require-bin` and fails if unbuilt;
  `test:tauri:smoke` skips visibly.
- **Tauri 2 headless smoke & idle memory benchmark (`src-tauri`, Windows 11, `2026-12-26`)** —
  `WARMSTART_HEADLESS=1` keeps the `"main"` window hidden (starting `"visible": false` in
  `src-tauri/tauri.conf.json`), skips tray registration, and skips `single_instance` (also skipped
  whenever `WARMSTART_DATA_DIR` is set). Release binaries total **31.54 MB** (`warmstart-tauri.exe`
  16.62 MB, `warmstart-daemon.exe` 13.20 MB, `warmstart-agent.exe` 0.58 MB, `warmstart-mcp.exe`
  1.14 MB) vs `electron.exe` alone at **233.12 MB**. With `DETACHED_PROCESS |
  CREATE_NEW_PROCESS_GROUP` (eliminating the hidden `conhost.exe` child, ~7.1 MB WS), idle 5s-settled
  measurements across the same 11 startup RPCs:
  - Tauri 2 + Rust daemon (cold): **1,124 ms** `/health`, **1,445 ms** RPCs, **398.60 MB WS / 330.68 MB priv** (8 procs; `gpu-process` 216.71 MB priv).
  - Tauri 2 + Rust daemon (warm): **324 ms** `/health`, **629 ms** RPCs, **382.43 MB WS / 308.39 MB priv** (8 procs; daemon 11.19 MB WS / 4.18 MB priv).
  - Tauri 2 + Rust daemon (warm, `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--disable-gpu`): **322 ms** `/health`, **627 ms** RPCs, **408.40 MB WS / 131.20 MB priv** (7 procs; `gpu-process` drops to 23.40 MB priv).
  - Electron + Rust daemon (warm): **168 ms** `/health`, **473 ms** RPCs, **331.85 MB WS / 167.75 MB priv** (5 procs; daemon 11.27 MB WS / 4.19 MB priv).
  - Electron + Node daemon (prior cold baseline, same day): **937 ms** `/health`, **397.41 MB WS / 232.20 MB priv** (5 procs; daemon 76.12 MB WS / 68.41 MB priv).
- **Tauri 2 & Rust daemon memory optimization (`t1691`, Windows 11, `2026-12-27`):**
  With `additionalBrowserArgs` in `src-tauri/tauri.conf.json` (`--disable-gpu --disable-software-rasterizer --in-process-gpu --num-raster-threads=1 --disable-background-networking --disable-component-update --disable-sync` + `Translate,MediaRouter,OptimizationHints,BackForwardCache` alongside wry's default `msWebOOUI,msPdfOOUI,msSmartScreenProtection`), `webview_mem` (`SetMemoryUsageTargetLevel(Low)` on blur/minimize, `TrySuspend` on tray hide, `Resume` on focus/show, disabled under `WARMSTART_HEADLESS=1`), host-side `session.data`/`session.stream` gating, event-channel multiplexing in `tauri-bridge.ts`, bounded Tokio pools (shell: `2` worker threads; daemon: `2..=4`), compact per-worker `PricingCache` keyed on `Db::pricing_epoch()` (singleflight `PricingSnapshot`, no permanent full `RunPrice` prose map, bounded 64-entry `RunDetailCache`), bounded `PeepholeBuffer` eviction, `FINISHED_SESSIONS_LIMIT = 12` (+ `shrink_to_fit`), and `MAX_IDLE_READERS = 4` (`cache_size = -1024`, post-rebase with `t1686`):
  - Release idle (`WARMSTART_HEADLESS=1`, isolated `WARMSTART_DATA_DIR`, 5s settled): **397.89 MB WS / 320.86 MB priv** (8 procs, 226 threads, 461 ms `/health`) → **380.27 MB WS / 117.14 MB priv** (7 procs, 150 threads, 310 ms `/health`; **−203.72 MB / −63.5% priv**, −76 threads, −1 proc, −151 ms `/health`).
  - `warmstart-daemon.exe` against isolated 305 MB live `warmstart.db` snapshot (`130,397` `quota_samples`, `6,450` `runs`, `1,698` `tasks`): idle **3.49 → 2.59 MB priv** (30 → 14 threads); after `task.list` (1,675), `task.page(price)`, `cost.report`, `statistics.report`, `task.get`: **13.48 → 9.64 MB priv (−28.5%)**, **PeakPF 48.41 → 42.80 MB**, threads **30 → 11**.
  - `test/tauri-smoke.test.mjs` and `src-tauri` (`WARMSTART_DATA_DIR` override on Windows) isolate `WEBVIEW2_USER_DATA_FOLDER` so concurrent smoke runs never hit `HRESULT(0x8007139F)` against a running desktop window (**2/2 concurrent runs 5/5 passed**).

Desktop native-dialog prevention has two guards: L1 parses every production main/preload/renderer
source for browser dialogs and Electron message boxes (comments and string fixtures are excluded);
L3 replaces browser dialog functions with throwing traps, clicks the in-app archive/delete choices,
and sends DevTools text input into the composer and scratchpad afterwards. DOM key events check
Escape and Tab containment; CDP keyDown left the hidden-window dialog unchanged in t1100. Cancel
and initial focus are checked too. Headless input proves renderer editing, not physical Windows
focus recovery. Never auto-accept `window.confirm` in a UI test: that bypasses the behaviour at issue.

`npm run test:performance` is a token-free loaded UI/HTTP benchmark (build first): four synthetic
streams plus two review lifecycles, non-empty history and quota series. Random ports and isolated
data/code directories let two copies run together. `WARMSTART_PERFORMANCE_FRAMES=1` is honored
only with `WARMSTART_HEADLESS=1`; it uses offscreen foreground frame cadence, because an unmapped
normal window throttles RAF to 1 Hz even with background throttling disabled on Windows 11.
The native-input/second-frame barrier is a frame proxy, not physical presentation/INP. Vendor
inference, compiler/disk contention and process teardown need live diagnostics. The fixture stops
the window before asking its server to stop, so reconnect cannot spawn a replacement daemon.

⛔ **Never run `test:e2e` unasked.** It is the only suite that spends, it is gated behind
`WARMSTART_E2E=1`, and CI deliberately never invokes it.

### What each tier can prove

- **L1** proves arithmetic. Scoring, the cache-clock decision function, the reserve, `activetime`,
  formatting, `conversation.ts`. If a behaviour can be a pure function, it belongs here — that is why
  `lib/conversation.ts` exists at all.
- **L2** proves the daemon: scheduling, the task DAG, cancellation, approvals, the controller, cost
  arithmetic, spawn/stream/teardown, and **remote access over its own listener**. It spawns one
  session on a worker with **no credentials**, which is what makes process handling testable for
  free. ⚠️ The remote section binds a *random* high port and turns the listener off again — the
  8787 default is a hard-coded port and two copies of this suite must be able to run at once. It
  exists because every bug that feature shipped with was in the seam between its allowlist and its
  callers, and every one of them passed the unit tests.
- **L3** proves the renderer against a real daemon: routes, forms, the ledger, project settings,
  Conversations, the session TUI.
- **L4** proves the only thing the others cannot — that a real agent, on a real account, completes a
  real task.
- **`test:pack`** proves what only packaging can break: a native module left inside the asar, an app
  that cannot start its own daemon, a PTY that will not open. Every one of those passes L3 and fails
  on a user's machine.

⚠️ **CI runs with no agent CLI installed and nobody signed in.** CLI-dependent checks are *skipped
visibly* with a stated reason and counted separately, so a green run on a runner is not a green run on
a developer's machine. `npm run test:daemon` skips 5 checks in that state.

## 2. Before any suite below L1

```bash
node scripts/ensure-electron.mjs   # Electron 44 ships no postinstall; the dist can be empty
npm run build                      # test:daemon and test:ui drive out/; test:pack drives release/
```

⛔ **Every suite below L1 drives a build product and none of them builds one.** Running any without a
fresh build silently tests code that is no longer in the tree **and reports a confident pass for it**
— three times on 2026-08-27. `checkBuildIsCurrent()` and the pack suite's asar check now refuse
instead. ⚠️ When you add a guard like that, watch it go red before you trust it green.

## 3. The ways a suite here has lied

Each of these produced a green run over broken code. They are why the rules below exist.

### A suite that cannot run twice at once is a bug in the suite

⛔ Two agents run these suites concurrently on this machine. `test/ui.test.mjs` held a hard-coded
debugging port until 2026-08-29: four runs started inside three and a half minutes, and because the
suite asked *the port* for a page rather than asking its own app, the losers drove a stranger's
application and then blocked forever when it was killed.

Anything shared is asked for at run time — `freePort()`, `mkdtempSync()` — never written down as a
constant. ⚠️ Prove it the only way that counts: **run the suite twice at once and require both to
pass.** Reverting that one constant fails 8 of 125 in one run and 33 of 81 in the other.

### Bound the wait nearest the resource

⛔ In that same incident *every* wait above the blocking call had a budget — 45s for the app to
appear, 30s in `until` and `waitFor` — and the DevTools request underneath them had none, so no budget
above it could ever be reached. Each suite declares a ceiling with `startDeadline`, whose `onExpire`
must stop what the suite started, because `process.exit` does not run `finally`.

### A check against an empty collection passes

⛔ **The UI suite's worker has no credentials, so nothing it files ever runs.** There are no rows in
`runs` and no sessions during that suite. Any check written against `.side-run`, a session id, a token
count or a quota delta will report **PASS against an empty list**.

Assert the collection is non-empty as half the claim, or test the logic as a pure function instead.

### A count stands in for the claim, so the next feature makes a true check go red

⛔ **An exact `length ===` is a claim about the *world*, not about the behaviour under test.** L3's
*offers exactly the two answers that are not a model* meant *no model ids are offered before an
account is pinned* and asserted `length === 2`. t620 added three class-scoped Autos to the same pill
— correct product behaviour — and the check failed on 2026-09-22 with five perfectly valid policy
answers in its evidence string. ⚠️ Assert the property (*every value starts with `policy:`*, plus
the specific members that must be there, which also carries the non-empty half above). The failure
is cheap to fix and expensive to read: nothing in the message says the feature was fine.

### A textarea has no text, so reading it as text passes against a blank

⛔ **`element.innerText` never includes a textarea's value.** The add-project wizard's L3 section
asserted that the check-command box opened on the proposals read off the project's manifest, by
matching against the step's `innerText` — which would have passed identically had the box been empty,
because the value was never in the string either way. Caught 2026-09-06 only because the proposal
happened to be missing from that reading while being demonstrably present in the file the wizard
wrote. ⚠️ Read a form control's **`.value`**; `innerText` answers a question about a *rendering* and a
control's content is not rendered into its own subtree.

### A closed popover renders the chosen label only, so asserting the other answer asserts nothing

⛔ **`SettingButtonSelect` is a popover, not a `<select>`**: closed, its subtree holds the current
option's label and nothing else. t554's L3 check read the wizard's `innerText` for `Commit` *and*
`Ignore` to prove the git-fate choice was offered — the second half could never be true of a closed
control, and the check failed on the first run after the commit landed (2026-09-19). ⚠️ To assert the
options, click the button and read `[role="option"]` out of `.setting-btn-select-menu`; ⭐ the
selected option's text carries its `✓`, so match with `startsWith`, not `===`. Then close the menu by
choosing an option — an open menu swallows the next click, which reads as an unrelated failure two
checks later.

### A wrapping box reports its own width, so asking whether the text fits reads the column back

⛔ **`element.scrollWidth` is the content's width only while the content cannot wrap.** Asked of a box
whose text *has* wrapped, it is the box: `scrollWidth <= clientWidth` is then true by construction, so
a check written as *does this label fit its column* answers **yes** for the one heading that did not
(2026-09-13, the task table's `ACTION`). The same reading also called a one-line heading two lines,
because an element's height includes the cell's padding and a lone line-height does not.

⚠️ Measure the **text**, not the element that holds it: a `Range` over the node's contents gives the
text's own box whatever markup wraps it, and the number of distinct `top` values among
`range.getClientRects()` is the number of lines it occupies — one rect per run, so a heading with a
sort arrow beside it is still one line. And take one line's height from a probe inserted in that very
element, because `getComputedStyle(el).lineHeight` is the string `normal` in most of this app and
`parseFloat` of it is `NaN`, which every comparison reads as *fits*.

### A collapsed column keeps its geometry, so it reads as a collision it never paints

⛔ **A `<col>` at `visibility: collapse; width: 0` leaves its cells in layout with their content
laid out past them.** Measured 2026-09-13 in Electron 44: the cell reads `clientWidth 0` and
`scrollWidth 75`, its computed `visibility` is still `visible`, and a nowrap span inside it ends 75px
into the neighbour — every number a *does this overflow* check looks for — while a screenshot of the
same table shows none of it. Two task-table checks written at a 1440px window, where every column is
drawn, read that shape as six faults on the CI runners (run 34795442043): Windows clamps the window
to a 1024px screen and Xvfb leaves the panel under 1050px beside the default sidebar, so Created and
Updated were collapsed by the very container query the next section proves.

⚠️ Measure what is painted: take the widest layout the screen allows first (the sidebar at its own
minimum, read off the separator's `aria-valuemin`), then measure only cells with `clientWidth > 0`,
and where none is drawn `skip` with the window and panel width as the reason — a screen is a
capability of the machine. ⛔ Not a check over the collapsed cells, which fails a layout nobody sees,
and not one over an empty list, which passes while proving nothing.

### A button answers `.click()` from a script even when the pointer can never reach it

⛔ **`querySelector` finds it, `disabled` is `false`, `.click()` dispatches and the handler runs —
and the operator still cannot press it.** Measured 2026-09-13: the workers table re-lays its rows out
as cards where the reorder cell and the worker cell are deliberately given the *same* grid area, and
the worker cell — later in tree order — was painted and hit-tested on top. Every DOM-level assertion
in `test/ui.test.mjs` was green, including one that clicked the arrow and watched the daemon reorder
the fleet, while the reported behaviour was *"the arrows disappear when I hover and moving up does
nothing"*. `.tbl tr:hover td` gave the covering cell a background, which is what made the arrows
vanish on hover as well.

⚠️ For any control that overlaps a sibling, hit-test it: take the button's own
`getBoundingClientRect()`, call `document.elementFromPoint` at its centre, and require the answer to
be the button or something inside it. Reporting *what* was found instead of the button is what makes
the failure readable — the check that caught this printed `worker-cell`. ⛔ A scripted `.click()` is
not a substitute: it bypasses hit-testing entirely, which is exactly why it passed.

⚠️ **Scroll the control into view first.** `elementFromPoint` answers only inside the viewport, so a
control below the fold reads as whatever is there — `statusbar` at 1024×720 here, `null` on the
Windows runner (run 34872370257) — which is an off-screen point, not a covered button. The check
calls `scrollIntoView({ block: 'center' })`, and with the cell's `z-index` mutated away it still
prints `worker-cell` (2026-09-14). It proves stacking, not reachability: an `overflow: hidden`
ancestor scrolls programmatically too (next section).

### An `overflow: hidden` box still scrolls, so scrolling it proves nothing

⛔ **`scrollHeight > clientHeight` and an assignment to `scrollTop` are both true of a box the
operator cannot scroll at all.** `overflow-y: hidden` still establishes a scroll container: the
content overflows and *programmatic* scrolling moves it, so the sidebar check written from those two
alone passed with the sidebar's `overflow-y` mutated to `hidden` (t338, 2026-09-09) — a green run over
navigation that had gone off the bottom of the window for good.

⚠️ Scrollability is one of the few things there is no behavioural signal for, so read the computed
`overflow-y` and require `auto` or `scroll` **beside** the geometry. That is the exception to
preferring behaviour over implementation, not a licence to assert CSS generally: the property is the
only thing separating *the content is down there* from *the operator can get to it*.

⭐ The same check earns its keep on the layout it is really about. Anchoring a group to the foot of a
sidebar with `justify-content: flex-end` looks identical to `margin-top: auto` whenever there is spare
room, and differs only once the sidebar is full — which is the case a fixture that opens no projects
never reaches on its own. Inject the height rather than trusting the empty state, and ⛔ make the
injected child `flex-shrink: 0`: an empty flex item shrinks back to nothing and measures a container
that never overflowed.

### A hidden window gets no `scroll` event, so a scroll-pinned page cannot be scrolled away from

⛔ **`scrollTo(0, 0)` from a script moves the page but does not tell the page's own scroll listener**
in the hidden test window, so anything that remembers *the reader is at the bottom* keeps pinning.
The thread does (`stickToBottom`, `TaskThread.tsx`): the ledger-peek check read `scrollTop: 3540`
after asking for 0 (t890, 2026-10-02). It had passed for weeks only because the fixture page did not
overflow at load, so the pin was never set; a held task's Decide card (t868) added 74px and set it.
Dispatch `new Event('scroll')` after the scroll, as `peekAt` does. A new card on a fixture thread
can move any such check — read the failure's `scrollTop` before suspecting the product.

### A suite that never reaches your change

⛔ **`test/ui.test.mjs` never opens a project.** Every task it files has `projectId: null`, so it
drives the **Unassigned** route and nothing under `components/Project.tsx`. A mutation to a project
route ran green there on 2026-08-28 — three checks passing with row-click navigation deliberately
broken.

When you change anything on a project tab, **mutate the code and watch the suite go red first.** If it
stays green, the suite is not reaching your change.

⚠️ **And a section that reads whatever pane is still on screen is not reaching your change either.**
The thread-ledger checks asserted against a task nobody had opened — the section before them left a
different thread up, and the model row they were reading belonged to that one's run. They passed for
as long as the timing held, and flipped the day a section four seconds earlier was added
(2026-09-08). A section that depends on a particular screen now navigates to it and waits for the
value it is about, rather than for a fixed number of milliseconds.

⛔ **A `?.click()` that matched nothing dismisses nothing, and says nothing either.** The composer
section closed itself by finding a `.panel-head` button whose text was `Cancel`; that button stopped
existing the day the composer became a modal, so the optional chain resolved to `undefined` and every
check for the rest of the run read a window with a dialog over it (t354 → t356, 2026-09-11). A driver
step whose whole job is to change the screen is worth asserting on: this one now checks the dialog is
gone, which is one line and the only thing that would have caught it.

### A merge strategy that silently does nothing looks exactly like one that worked

⛔ **`merge-branch` moves a git ref with `update-ref`**, which will happily move a branch backwards,
sideways, or out from under a worktree that has it checked out. Those are the two ways this corrupts a
repository rather than failing a task, and neither raises an error at the time.

So `mergebranch.test.ts` uses **real git in a real repository** — a stub of `update-ref` would pass
against every broken version — and each guard was watched going **red** before it was trusted green:

| Guard | Watched red by |
|---|---|
| the target must be checked out nowhere | replacing `branchCheckedOutIn` with `null` — the refusal test fails |
| a sibling's landing is not an agent in the trunk | dropping the `unexplained` filter in `decideFinish` — `landingtarget.test.ts` fails |

⭐ The same practice found a real defect in `applySplit` before it shipped: inter-piece edges were
written with `addDependency`, which is the raw edge write and deliberately does **not** re-admit, so a
piece that should have waited sat at `ready` and would have been dispatched in parallel with the piece
it depended on. The ordering the planner asked for would have been discarded silently.

### A test may not assert a host capability

⛔ `expect(sampleProcessTree(pid)).not.toBeNull()` reads as a test of this code and is a test of
whether *this machine* permits process enumeration. A codex worker runs under
`--sandbox workspace-write`, which denies the WMI query behind it, so on 2026-08-30 the suite went red
inside the worker and green on the host — and the agent read the difference as a regression it had
caused.

⚠️ The fix is never a skip: probe the capability with the platform's own command — not through the
function under test — and assert the other contract, which in a denied environment is the load-bearing
one. ⭐ Running the checks is not the agent's job anyway: `runChecks` runs `check` in the daemon,
outside any sandbox.

⛔ **Then the probe itself lied, which is the part worth remembering** (2026-09-09). The helper ran
`Get-CimInstance … .Count` on Windows and `ps -eo pid=` elsewhere, and parsed **both** with
`Number(stdout) > 0`. That is right for a printed count and wrong for a list: `Number()` of
multi-line output is `NaN`, `NaN > 0` is `false`, so off Windows the probe reported **every** host as
denied — including hosts where enumeration plainly worked — and the suite then demanded
`sampleProcessTree` answer `null` while it correctly answered a real sample. ⚠️ A two-platform probe
needs the *shape* of each platform's output checked separately; sharing the parser silently makes one
branch a constant.

⭐ The general form: **a capability probe is code too, and a probe that always answers the same thing
is worse than no probe** — it turns one assertion into the wrong assertion rather than into none, and
the failure then points at the code under test instead of at the fixture.

⚠️ **A count is a host assertion too** (2026-09-18). The UI suite asserted *exactly one* prompt chip on
a task it had just replied to with `task.message`. That reply requeues the task, and whether the
daemon then dispatches a real run with a prompt of its own before the check reads the thread is a
fact about the machine — it does on a developer box and not on CI — so the suite flickered between
one chip and two. What the check was for was the chip's *side*; it now asserts that of every chip.

⚠️ **So is a global git identity** (2026-09-18, CI run 35403359041). `projectsetup.test.ts` passed for
a day on a fixture repo that had never set `user.email`, because the developer machine's global config
supplied one; the Linux runner has none, and `createProject`'s scaffolding commit failed with `fatal:
empty ident name`. A fixture repo that will be committed in sets its own `user.name`/`user.email`, as
every other suite here already did. To see what CI sees: `HOME=/tmp/nohome GIT_CONFIG_GLOBAL=/dev/null
GIT_CONFIG_NOSYSTEM=1 npx vitest run <file>`.

⛔ **`if (isInstalled()) { … }` is the worst shape of this, because it reports a pass for checking
nothing** (2026-09-19). `agy-usage.test.ts` held `if (antigravityCli.isInstalled()) { expect(res.found)
.toBe(true); expect(res.version).toMatch(/^\d+\.\d+\.\d+/) }`. On CI the guard is false, the body never
runs, and the case is counted green — so the assertion existed only on machines with the vendor CLI
installed, where it spawned `agy --version` for real. It is §3's *"a check against an empty collection
passes"* wearing a conditional, and it survived because a guarded test never fails anywhere.

⭐ **Assert the contract, which holds on every host, instead of the outcome, which does not.** That case
now asserts what `detect()` owes *either* way: a boolean verdict, a path and a semver when it claims to
have found something, and a non-empty reason when it did not — non-vacuous everywhere, and red under
mutation (blanking the `error` in the `catch` turns it red; verified). Whether the real `agy` on this
box reports `3.1.4` is an L2 question, where a real `PATH` is part of the contract. ⚠️ L1 now runs with
vendor CLIs findable but **not launchable**, so a guard like that can no longer be honest at this tier
at all.

### A suite that fails because of the *shape* of the workspace it is in

⛔ **Pool members are not interchangeable, and the difference is invisible.** On t171, 2026-09-03,
`npm test` in `ws2` died before a single test ran — `EPERM: operation not permitted, open
…\ws2\node_modules\.vite-temp\vitest.config.ts.timestamp-….mjs` — while the same task, branch and
commands passed 1,576 / 1,642 / 1,644 tests in `ws1` and `ws3`. `ws2/node_modules` is a directory
junction to the trunk's; a codex sandbox resolves the link before it checks it, and the target had
never been granted. `linkedWritableRoots` now grants it (`adapters.md`).

⚠️ The lesson that outlives the fix: **a suite that fails in one workspace and passes in another is
reporting on the workspace, not on the change.** An agent has no way to tell those apart from the
inside, and the honest move when a suite cannot start is to say which workspace it was and what the
error was — not to conclude the change is broken, and not to commit as though the suite had run.

### A suite run under a leaked `GIT_DIR` tests the trunk, and damages it

⛔ **On t446 (2026-09-14) `npm test` in ws3 — a WSL-bridged muse run — failed its git fixtures and
re-initialised the trunk.** The daemon had exported `GIT_DIR`/`GIT_WORK_TREE` into the agent's
environment, so every `git init` a fixture ran in a temporary directory ran against ws3's admin
directory instead: fixture commits landed on the task branch, a fixture's `user.name` in the trunk's
config, and `core.worktree = /mnt/c/…/ws3` beside it — after which no Windows git in the trunk
started, and neither t446 nor t447 could land. The agent noticed (`env -u GIT_DIR -u GIT_WORK_TREE
npm test` passed) and cleaned up what it could see; it could not see the trunk config.

⚠️ The lesson: **a git fixture that fails with the repository "already" having commits, or a
`git init` that changes a repository somewhere else, is reporting on the environment, not on the
change.** `env | grep ^GIT` is the first thing to read. The leak is closed — `gitEnvFor` exports
nothing for a relative pointer, and `repairTrunkConfig` takes the key back out — and
`worktrees.test.ts` reproduces the `git init` with real git.

### A suite that fails because of what previous suites left in `%TEMP%`

⛔ **Fixed at the cause on 2026-09-19 — `vitest.config.ts`'s `globalSetup` is now the mechanism, and
no suite is trusted to clean up after itself.** This entry is kept because the symptom is worth
recognising and because the first fix was the wrong one.

**What it was.** Every tier makes its sandbox with `mkdtempSync`, and on Windows a held handle
routinely defeats the `afterAll` that would remove it — several `afterAll`s said so in as many words,
and one caught the failure and discarded it. On 2026-09-09 `%TEMP%` held **26,234 entries, 17,247 of
them `agentyard-*`**; the entry then read *delete them by hand, matching on prefix and age*. Ten days
later it was **24,322 directories and ~161 GB**, because advice is not a mechanism.

⭐ **The cost is not only disk, which is why it was found the first time.** At that size a `git`
invocation whose `cwd` is `%TEMP%` costs **1,247ms instead of 143ms**, so `claude-code`'s `plan()` —
which asks `workspaceGrants(cwd)`, which shells out to git — took 1,342ms per call. Alone merely slow;
across 156 files in parallel it put a **synchronous** test over the 15s timeout, and `adapters.test.ts
> claude-code is told to call exactly that tool` failed four runs in a row while passing in 1.3s on its
own. Deleting the debris, and nothing else, returned the suite to 156/156 and the run from 52s to 35s.

**What it actually was, measured 2026-09-19.** ⛔ **94% of the volume was one suite spawning a vendor
CLI**, and no amount of `rmSync` discipline would have helped. `runfailure.test.ts` settles 69 metered
runs; each reaches `void captureQuotaAfter` → `refreshNow` → `refreshIdentity`, and for
`openai-compatible` that runs **`codex doctor --json` with `CODEX_HOME` pointed at the fixture's worker
root**. A fresh Codex home bootstraps on that command, and bootstrapping does `git fetch --depth 1
https://github.com/openai/plugins.git` — 23 MB over the network, sixteen at once on that suite's
sixteen `openai-compatible` workers. They outlived the suite, so `afterAll` hit `EBUSY` on their own
lockfiles and discarded it: **~250 MB orphaned per run, ~151 GB of the total.** CI never reproduced any
of it, because CI has no vendor CLI and `which()` failed first.

**The two mechanisms now in place**, both in `vitest.config.ts`:

- **One temp root per run.** `globalSetup` points `TMPDIR`/`TMP`/`TEMP` at a single per-run directory,
  so every `mkdtempSync(join(tmpdir(), …))` lands inside it and one removal at the end gets all of
  them — including the two shapes a suite's own `rmSync` structurally cannot reach: the
  `${root}_workspaces` isolation root, which is a *sibling* of the directory being removed (376 of
  those), and per-`it` mkdtemps nobody tracked (`prompt.test.ts`, 1,268). A root that still cannot be
  removed **says so on stderr** and is swept by the next run once it is 2h old. ⛔ Never silently.
  ⛔ The same setup points `WARMSTART_DATA_DIR` at `<root>/data`, unconditionally. 127 of the 234
  L1 files never name one (measured 2026-09-25), so they resolved the operator's real data directory: every `npm test`
  appended ~32 lines to the live daemon log (554 on 2026-09-24), including the one a landing check was
  being debugged from (t697).
- **Vendor CLIs are findable but not launchable.** `PATH` is prefixed with empty stubs for whichever
  of `claude`, `codex`, `agy`, `muse`, `local-llm-bridge` this machine actually has, so `which()`
  resolves and execution fails into the `catch` that is already there. ⚠️ Only what is *already*
  installed is stubbed: shimming unconditionally would make `isInstalled()` true on CI for CLIs it
  has never had, flipping every suite that asserts an account with no CLI is undispatchable.
- **L1 speed and parallel check pipeline (`t1692`, measured 2026-12-27 on Windows 11, 20 logical CPUs).**
  `vitest.config.ts` uses two inline `projects` (`unit`: `pool: 'threads'`, `isolate: false` for
  pure `shared`/`mobile`/`renderer` files; `isolated`: `pool: 'forks'`, `isolate: true` for
  daemon/main/mcp/agentcli and global-mutating renderer files), without `extends: true` (in Vitest 3,
  `extends: true` re-runs `globalSetup` per project and merges root `include` globs). Because inline
  projects do not apply Vite `define`, `test/l1-temproot.ts` resolves `resolveVersion()` once into
  `process.env.__WARMSTART_TEST_APP_VERSION__` and `test/l1-define.ts` stamps `globalThis.__APP_VERSION__`.
  `SlowFirstSequencer` schedules the heaviest git/jj suites in tiers at `t=0` with
  `maxWorkers: Math.min(14, availableParallelism())`. `which()` (`src/daemon/which.ts`) caches positive
  lookups keyed by `(platform, PATH, PATHEXT, command)` with a live `statSync` check and a 2s negative
  TTL (`clearWhichCache()`). `testkit.ts` exposes `createGitRepoTemplate`/`cloneGitRepoTemplate`
  (`--template=`, `gc.auto 0`, `cpSync`), adopted alongside splits of `landing.test.ts` (5 files),
  `worktrees.test.ts` (4 files), `landingcorners.test.ts` (2 files), and `vcs/jj.test.ts` (2 files).
  `scripts/lint.mjs` runs ESLint with `--concurrency=min(4, cpus)`; `scripts/run-parallel.mjs` runs
  `tsc` projects and desktop/mobile Vite builds in parallel via direct JS bins.
  Measured before → after: `npm test` **199.22s → 77.83s** (330 unique files, **5,254 passed | 3 skipped**;
  two concurrent runs pass at **129.67s / 129.73s**), `npm run typecheck` **3.64s → 2.44s**,
  `npm run lint` **42.68s → 24.71s**, `npm run build` **9.64s → 8.49s** (**255.18s → 113.47s** sequential total).
- **Further L1 git/DB/pool optimization and 1-minute slow warning (`t1715`, measured 2026-12-27 on Windows 11, 20 logical CPUs).**
  `vitest.config.ts` splits into three inline projects (`unit`: `pool: 'threads'`, `isolate: false` including 37 pure
  daemon/main/mcp/agentcli files; `isolated-db`: `pool: 'threads'`, `isolate: true` for non-spawning DB/stateful suites
  and `<1s` files; `isolated-proc`: `pool: 'forks'`, `isolate: true` for 63 multi-second git/jj/spawn suites and
  `process.env.PATH`-mutating / OS-env suites). In Vitest 3, `maxThreads`/`maxForks` are root-only (child projects only accept
  `singleThread`/`singleFork` and `isolate`), so root `maxWorkers` is omitted and root `poolOptions` sets
  `maxThreads: Math.min(3, cpus)` and `maxForks: Math.min(16, cpus)` so concurrent projects stay bounded at `<= CPUS`
  without oversubscription; git/jj suites stay on `forks` because Windows serializes handle inheritance inside
  `CreateProcessW` across worker threads (measured **97.56s** on threads vs **78.94s** on forks). `which.test.ts`,
  `orchestrator.test.ts`, `resume.test.ts`, `headlesspermission.test.ts`, and `adapters/muse-code.test.ts` stay on `forks`
  because Node `worker_threads` uses a case-sensitive `process.env` store on Windows (writing `process.env.PATH` when the
  host spells it `Path` creates duplicate `['Path', 'PATH']` keys), and `withAugmentedPath` / `which()` / `stubCliPath`
  (`src/daemon/which.ts`, `src/daemon/testkit.ts`) are hardened against `Path`/`PATH` case collisions. Runtime and fixture wins: direct `mingw64\bin\git.exe` bypass on Windows (`src/daemon/git.ts`,
  `test/l1-temproot.ts`, `crates/warmstart-vcs/src/command.rs`), single-transaction fresh DB migrations (`src/daemon/db.ts`),
  fast paths in `src/daemon/worktrees.ts` / `src/daemon/vcs/git.ts` / `src/daemon/acl.ts` (`resolveWorktreeGitDir`,
  `readHeadBranchFast`, `for-each-ref` batching, `.git/config` origin check, single-worktree `parkOtherHolders`,
  `--relative-paths` worktree add, parallel `sweepAcls`, and L1 `WARMSTART_L1_NO_ACL_SWEEP`), remote template repo cloning
  (`src/daemon/testkit.ts`), and 13 heavy suite splits (including `vcsmigration-roundtrip.test.ts` +
  `vcsmigration-windows.test.ts`). `test/l1-perf-warning.ts` (`SlowTestWarningReporter`, tested in
  `src/daemon/testperf.test.ts`) prints `[test-perf] WARNING:` naming the elapsed time, top 8 slowest files, and an action
  item whenever `npm test` reaches `60s` (`120s` worst-case budget; override with `WARMSTART_TEST_WARN_MS`).
  Measured before → after: solo `npm test` **91.76s Vitest / 93.29s wall** (333+1 files, **5,325 passed**) →
  **68.0s Vitest / 69.53s wall** (**−25.9%**; post-`Path`-fix verify **68.21s Vitest / 69.73s wall**, 347+1 files,
  **5,333 passed | 3 skipped**); two concurrent `npm test` runs **115.6s / 113.3s Vitest** (**117.69s / 115.77s wall**,
  both exit 0); full sequential `typecheck + lint + test + build` **129.57s** under host load (**6.23s + 43.36s + 69.73s +
  10.25s**, exit 0; baseline sequential was **122.58s** at idle `lint` 19.85s / `build` 7.10s). Solo `npm test` still
  triggers the 60s warning (`68.2s`) with the slowest git/jj suites listed for follow-up optimization.

⚠️ **A synchronous test that times out is never about its own code**, and a test that passes alone and
fails in the suite is reporting on the machine. If `%TEMP%` fills again, the question is which
mechanism stopped working — not which suite to go and fix.

### A test that needs a CLI on PATH, on a machine that has none

⛔ **Any test that calls `plan()` needs the CLI on PATH, and CI has none installed.** `plan()` resolves
the command before it builds an argv, so an argv assertion passes on a developer machine and throws
`'claude' is not on PATH` in CI. Stub the names onto PATH the way `adapters.test.ts` and
`resume.test.ts` do — empty files, both with and without `.exe`.

⛔ **`plan()` is not the only gate, and the second one is quieter** (2026-09-09). `eligibility.ts`
rejects a worker whose adapter is not installed with a *standing* reason **before** any other gate, so
a suite about routing gets an empty candidate list and an assertion failure that names the host:
`expected 'Claude Code is not installed' to match /CodexOne at capacity/`. Four suites — `reviewer`
(7 cases), `scheduling` (2), `reviewqueue` (1), `headlesspermission` (1) — were green on the author's
Windows box and red on every CI runner for this reason. ⚠️ Use `forceInstalled(...ids)` from
`testkit.ts`, and **undo it in `afterAll`**: adapter objects are module singletons, so a suite that
leaks the stub makes every later suite in the same worker believe the CLI is present.

⛔ **Stub, do not skip.** `describe.runIf` satisfies the "skipped visibly" rule and loses the point:
these suites test selection logic, which has nothing to do with a CLI and should run everywhere.
Skipping leaves the router covered only on machines that happen to have the vendors installed.

⚠️ This has now been found **four times**, the second in a brand-new file written by somebody who had
read the first one's explanation. Check a new suite against a stripped PATH before pushing:

```bash
env -u LOCALAPPDATA PATH=/c/Windows/System32:/c/Apps/nodejs:/usr/bin \
  node node_modules/vitest/vitest.mjs run <file>
```

### A leaked `GIT_DIR` turns the git-shelling suites into commits on your branch

⛔ **A sandbox that exports `GIT_DIR`/`GIT_WORK_TREE` redirects every `git` a suite shells out to.**
t446, 2026-09-14: the agent's shell carried both, so `testkit`'s `git init` re-initialised the
workspace repo instead of the fixture, `git config user.name` wrote `agentyard test` into the real
repo config, and `git add -A` + `git commit -m initial` committed the agent's own uncommitted work
three times onto its task branch — while 228 suites failed with `Command failed: git commit`,
because each fixture was committing a stranger's tree. The branch, the config and two skill files
deleted by an unrelated stash pop all had to be restored by hand.

⚠️ Run every git-shelling suite with the workspace's git env stripped, and treat a red
`testkit.ts > git` line as environmental until proven otherwise:

```bash
env -u GIT_DIR -u GIT_WORK_TREE npx vitest run <file>
```

⛔ Never `git stash` to compare against the base while that env is set: the stash sees a clean
tree (your work is already committed into the junk) and the pop that follows can apply a stranger's
leftover stash. Check `git log` and `git show --stat HEAD` first — junk commits named `initial`
authored by the test identity are the signature.

### A fixture with nothing to vary tests nothing, and still looks like a test

⛔ `expect(withinPath(root.toLowerCase(), at('ws1'))).toBe(win)` reads as a platform-split
assertion about case folding. On Windows `root` was `C:\Dev\x` and lowercasing changed it, so
the assertion meant something. On POSIX `root` was `/dev/x` — **already lowercase** — so
`.toLowerCase()` returned the same string, the call asked whether a directory contains its own
child, and the honest answer `true` failed against an expected `false` (2026-09-09).

⚠️ The failure presented as a platform bug in `fspath.ts` on Linux and macOS. It was a fixture
with no case to fold. The sibling `samePath` tests a few lines above had always used `/Dev/x`
against `/dev/x` and were correct throughout.

⭐ **The check that catches this class: for every transform a test applies, confirm the fixture is
actually changed by it.** If `f(x)` and `x` are equal for the chosen fixture, the assertion is
about something else — and it will pass or fail for reasons unrelated to what its name claims.

### A Windows path through a shell heredoc loses a backslash

⛔ `'C:\\ws1'` written through a shell arrives as `'C:\ws1'`, which TypeScript reads as `C:ws1` — a
path that matches nothing. ⚠️ The damage is not a crash: a gate keyed on that path returns "no match"
for the *wrong reason*, so a test asserting `toBeNull()` passes while proving nothing. Four did, in
`resume.test.ts`, on 2026-08-28.

Write such literals with the **Edit tool**, which does not go through a shell, and put the path in a
named constant so there is one occurrence to get right rather than nine.

### A Windows-shaped fixture path is relative off Windows

⛔ On POSIX, Node treats `C:/tmp/root` as a relative path, not a drive-rooted one. A test that hands
that spelling to code which creates directories therefore writes a literal `C:` directory beneath
the test process's working directory. This happened in `adapters.test.ts`: Muse planning correctly
creates its prompt and XDG roots, and the cross-adapter fixture leaked them into the checkout on
macOS (measured 2026-09-13).

Use a directory created beneath `tmpdir()` for any fixture a subject may write, and remove it in the
suite teardown. Reserve Windows-shaped strings for pure path-shape assertions whose subjects perform
no filesystem I/O.

⚠️ The leak outlives the fix: the tree is empty, git never lists an empty directory, and a checkout
that ran the old suite still holds it. The regression guard therefore fails on such a checkout
(seen 2026-09-13 on macOS, a `C:` dated two days before the fix) and says so — delete the stale
`C:` and rerun.

### A window the operator did not ask for

⛔ **A suite may drive a window; it may not put one on the operator's screen.** `test:ui` and
`test:pack` set `WARMSTART_HEADLESS=1`, and `createWindow` honours it by skipping both of
its `show()` paths. The window is created, the renderer loads, React runs, Blink lays out, and every
`innerText` and `getBoundingClientRect` answers exactly as it does on screen. What stops is a
window taking focus off whatever the operator was typing, several times a run.

⛔ **`test:ui` draws at CI's size on every machine.** `createWindow()` opens at 1440×900, but the
Windows runner's screen clamps it to a 1024×720 work area, so a layout check could pass locally and
fail only on the runner that costs more to find out on. The suite writes `ui/window-state.json` into
its data directory before launch, and `readWindowBounds` restores 1024×720 as if the operator had
left it there. ⚠️ Size is not the only way a host leaks in: on a machine with a CLI on `PATH` the
suite's task reaches `running`, and the run's events refreshed a thread that on CI (task `ready`)
nothing announced — `task.message` now emits `task.changed` itself (`taskmessage.test.ts`).

⚠️ **Do not assert this with `document.visibilityState`**: a window created `show: false` and never
shown reports `visible` to its own renderer, because nothing ever hid it (measured 2026-09-01). Only
the window manager can answer, which is why the check asks the OS for `MainWindowHandle` and skips
where there is no equivalent one-liner.

⚠️ The flag is set by the suites, never derived from `app.isPackaged` or `NODE_ENV` — `npm run dev`,
`scripts/build-mac.sh --restart` and `scripts/build-win.ps1 -Restart` must still open a window.

⛔ **The consequence: no suite can catch a regression in window *showing*.** `ready-to-show` has been
measured never firing (Windows 11, Electron 44, packaged and dev alike; `did-finish-load` at 72ms,
`ready-to-show` never at 8s or 20s, and 66ms with `--disable-gpu`). `showwindow.ts` backstops it with
`did-finish-load`, a main-frame `did-fail-load` and a timer. That path is proven by hand only.

### Killing something that is not yours

⛔ **Never kill a process by image name, and never kill a bare pid** — in product code *or* a test.
`killTree(pid, expect)` in the harness reads the command line and confirms it before acting. If the
command line cannot be read, the answer is **no**: a leaked process costs a stale port, killing the
wrong one costs somebody their work.

⚠️ `npm run pack` rewrites `release/win-unpacked/`, and there is exactly **one** packaged app in the
tree. If it fails with `EPERM`/`EBUSY`, something is executing out of `release/` — expect it to be the
operator's own app, and ask before reaching for a kill.

## 4. Coverage, and what the number is for

`npm run coverage` is `npm test` with v8 instrumentation. **Baseline 2026-09-07: 50.27% statements**
(19,919/39,618), 81.16% branches, 77.31% functions, over 134 files and 2,768 checks.

⛔ **It measures L1 and nothing else, and a number read without that sentence is misleading.** The
daemon's HTTP surface is proven at L2 and the renderer at L3, and neither is instrumented. A file at
0% here is *not covered by pure-logic checks* — it is not necessarily untested.

| Area | Statements | What it means |
|---|---|---|
| `src/shared` | 94.36% | what good looks like here |
| `src/daemon` | 76.40% | solid; `gradebatch.ts` 6.7% and `chat.ts` 11.1% are the low ones |
| `src/renderer/src/lib` | 75.76% | the extract-a-pure-function-and-check-it pattern, working |
| `src/daemon/adapters` | 65.27% | stream decoding covered, spawning not |
| `src/renderer/src` components | **0.00%** | ~15k statements; one number is most of the gap |

⛔ **There is no threshold, on purpose.** A coverage gate makes the cheapest route to a green build
*writing a check that executes a line and asserts nothing about it* — and §3 above is a list of the
times a suite here already reported a confident false pass without any help. The number says where to
look next; whether a thing is worth covering stays a judgement.

⚠️ **The renderer's 0% is not an argument for a DOM tier.** Components are proven at L3 against a real
daemon, and a jsdom tier would be a fourth way to test the same thing. The way that number moves is
the way `lib/` got to 75%: when a component's decisions — which control to draw, what a row says, when
something is disabled — become pure functions, they get checked here. See
`transient_docs/maintainability_plan_2026-09-07.md`.

⚠️ Entry points are excluded (`daemon/index.ts`, `mcp/index.ts`, `src/main`, `src/preload`). Their
whole behaviour is starting something; counting them buries the files where the number means anything.

## 5. Writing a new check

- Seed rows through [`src/daemon/testkit.ts`](../src/daemon/testkit.ts), not raw SQL. A column rename is currently a 41-file edit because 41 suites write their own inserts; the kit's builders take the union of the options the copies took, so extend the kit rather than forking a local copy. Suites migrate to it opportunistically, when already being edited.
- Use the harness (`test/lib/harness.mjs`): `check`, `skip` with a reason, `section`, `summary`,
  `wait`, `startDeadline`, `freePort`, `makeProject`/`destroyProject`, `writeProbeAdapter`.
- ⛔ **Skip visibly, with the reason.** A silently absent check is indistinguishable from a passing
  one, and CI depends on the distinction.
- Report **numbers**, not "tests pass". They become the `Baseline` line in `HANDOFF.md`.
- A new guard is not trusted until you have watched it go **red**.
- A watchdog grace period needs three assertions: the first tick warns without acting, a tick before
  the durable deadline still waits, and a tick at/after it acts only if the trigger remains true.
- Two POSIX-only checks are skipped on Windows; that is expected, not a failure.
