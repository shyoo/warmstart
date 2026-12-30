# The MCP server

The agent CLI spawns `warmstart-mcp`. Two tiers, chosen by the daemon.

> **Audience:** anyone adding, changing or removing an agent-facing tool.
> **Authority for:** the tier contract and the tool inventory.
> The RPC surface it calls is in [`architecture.md`](architecture.md).

The Rust `warmstart-mcp` crate serves tools over stdio. Its tool schemas and calls live in
[tools.rs](../crates/warmstart-mcp/src/tools.rs). The [native shell helper](../crates/warmstart-agent/src/tools.rs)
exposes worker commands for adapters that invoke tools through the shell. Check both entry
points when changing a worker tool. [payload.rs](../crates/warmstart-mcp/src/payload.rs) handles
permission payloads and tool results.

---

## 1. Why it exists as its own entry point

Its headline job is being the target of `--permission-prompt-tool`: when the CLI would have shown a
permission card, it calls `approve` here instead and blocks on the answer. That is what makes an
approval a **structured event** rather than something to read off a screen. ⛔ This app never parses a
terminal to decide whether an agent may act — a mis-read approval card is an unattended *yes*.

It holds **no state**. Everything routes to orchestratord over `POST /rpc`, using the port and bearer
token in `<dataDir>/orchestratord.json`. orchestratord owns the policy, the queue and the escalation
clock.

⚠️ It is a standalone bundle and deliberately shares no daemon module. `MCP_SERVER_NAME` is
duplicated as a literal in both the daemon's helper configuration and `crates/warmstart-mcp/src/lib.rs`; the daemon registers the server
under that key and tells the CLI to call `mcp__<key>__approve` (`APPROVE_TOOL`). The two must match.

## 2. The tier contract

⛔ **The tier is set by the daemon, never asked for by the caller.** `WARMSTART_TIER`
comes from the MCP config file `writeMcpConfig(sessionId, tier)` generated for that session; an agent
cannot promote itself by exporting an environment variable it does not control. Anything other than
`controller` reads as `worker`.

⛔ **There is no `task_delete` in either tier.** An agent that can delete the record of its own failed
work is an agent that can hide it.

⛔ **Unattended judgment gets no tools at all.** A consult replies with JSON the daemon validates
against a closed set. Tools go only to the chat session, where a person is watching — which is why the
controller tier is handed out there and nowhere else.

⚠️ **Two tiers means two prompt-cache prefixes on an install.** Changing tool definitions invalidates
the entire prompt-cache prefix, and a session's MCP config is frozen for its lifetime — which is why
workers on one project get identical configs. Adding a third tier adds a third prefix.

⛔ **A declarative adapter cannot be granted MCP tools**, and `external.test.ts` refuses it. See
[`adapters.md`](adapters.md).

## 3. Worker tier

Scoped to its own run, its own mandate and its own budget; `task_read`, `task_list`, `task_resume`, `task_modify`, `project_list`, and `task_create` (`project`) operate within this project and across accessible projects (respecting `mandate.projectIds`, never deleting or widening mandates), while `project_settings`, `task_depend`, and `land_work` handle project configuration, split edges, and conversation landing. ⛔ Deliberately absent:
raw process spawn, raw SQL, the filesystem outside its project, any way to widen its own mandate, and
any way to delete tasks.

⛔ **There is still no `commit` tool, and there will not be one.** The agent commits with `git`, in
its own workspace, the way it would in any repo, and the tool decides what happens to the branch
afterwards. Deciding what to stage and what a message says is the work, not plumbing.

⛔ **`land_work` exists, and it is for conversations only.** It refuses every other kind, because on
a `work` task landing *is* finishing and `task_complete` is already that call. The case it answers is
narrower and had no answer at all: in a conversation, a person says *land this*, and the agent has
committed on its branch and cannot safely do the next step by hand — rebase onto a target that has
moved, run the project's own checks, merge or push under the project's policy, all while landing is
serialised per project so two rebases cannot race. ⛔ It ends **nothing**: the run stays open, the
task stays an open conversation, and the reply names the next numbered branch to carry on in, because
the landing retired the one the work was on. See [`landing.md`](landing.md).

⚠️ **The t339 lesson still holds for work tasks, and is unchanged.** A *work* task that will not
land is never an agent missing a tool it was not told about. Read the hold reason: it names the
condition that failed, and every one of them ([`landing.md`](landing.md) §"What safe means") is either
something the agent can fix in `git` or something only a person can. `land_work` is not a way round
any of them — it runs the identical bar and hands the same reason back, verbatim.

| Tool | Does |
|---|---|
| `task_read` | read this task — its task record, whole thread, and prior runs — or, with `task` (a `t<seq>`, a bare seq, or an id), another accessible task within this project or across projects (respecting `mandate.projectIds`). Deleted or inaccessible tasks, and references that name nothing, are refused |
| `task_list` | read-only list of non-deleted tasks within this project, a named `project`, or `"all"` accessible projects (respecting `mandate.projectIds`), filtered by optional `status` and `limit` (1–200, default 50) |
| `task_resume` | resume, retry, land, pause, or cancel another accessible task within this project or across projects (`action`: `resume` [default], `resolve_retry`, `land`, `pause`, or `cancel`; respects `mandate.projectIds`; refuses self-targeting). Re-admits after requeueing so serial dependency chains wait in `blocked` until prerequisites complete; optional `worker`/`model`/`effort`/`tags` reassign before acting |
| `task_modify` | modify safe fields on another accessible task within this project or across projects (respecting `mandate.projectIds`): `title`, `priority`, `not_before` (set or clear), `finish_policy`, `workspace_mode`, `completion_mode`, `session_sharing`, `auto_compact`, `objective`, `handoff`, attributed `message`, `worker`/`model`/`effort`/`tags` routing, and `add_depends_on`/`remove_depends_on` (including cross-project edges). Never deletes tasks or edits `mandate`/`budget`/`projectId` |
| `project_settings` | read how a project lands work (finish policy, landing target, remotes, checks, post-landing, workspace/completion modes, mandate) from fresh `.warmstart/project.json`. Optional `project` (name, UUID, or root path) targets another accessible project (respecting `mandate.projectIds`); omit for this task's project |
| `project_settings_update` | update a project's name, landing verify checks (`checks` or `check` alias → `check`, plus `check_groups` → `checkGroups`), post-landing commands, or `.warmstart/project.json` policy (including `epoch`, `pool_size` 0–32, `workspace_root`, `quota_auto_resume`, `prompt_orientation`, `prompt_seed`) directly (no human gate). Optional `project` targets another accessible project (respecting `mandate.projectIds`); validates atomically before writing disk + DB (name-only renames leave `project.json` untouched), removes stale plural `checks`, and resizes pools on `pool_size` changes |
| `project_add` | create or register a project directory in Warmstart directly (no human gate), optionally creating missing directories, initializing `git`/`jj`, writing checks/post-landing/policy/starter config, restoring archived or deleted projects at the same root, and attaching the root to this task (`grant_directory: true`) |
| `approve` | the permission prompt tool. Called by the CLI in place of showing a card |
| `task_complete` | ⛔ **the only signal that a task succeeded.** A process exiting cleanly says nothing. Accepts `summary`, plus optional `pr_title` and `pr_body` for public-safe PR generation under `pull-request` landing (t847) |
| `turn_complete` | end the current turn with an optional `summary`. An ordinary successful reply does this automatically. The task remains open at `idle`, or at `waiting_workers` while watching subtasks. |
| `await_human` | for an actionable human handoff: the agent has gone as far as it can and the rest is a person's. Ends the run `blocked`, rests the task at `awaiting_human`, claims nothing and lands nothing |
| `ask_human` | put a question to the operator and **wait** (single choice, multi-checkboxes via `multi_select`, or open text) |
| `directory_add` | add (and optionally create) a directory outside the workspace and attach it to this task. Follows `Settings.directoryAccessMode` (`t1606`): in `trust` mode creates/attaches directly with no human card; in `confirm` mode (default) prompts the operator with Yes / No (plus optional rejection reason) before creating or attaching. Restarts the run by default so sandboxes widen (`--add-dir`), or passes `restart: false` to attach without stopping |
| `request_directory` | ask for a directory outside the workspace. Follows `Settings.directoryAccessMode` (`t1606`): auto-approves immediately in `trust` mode, or shows a Yes / No card (with optional rejection reason) in `confirm` mode. ⛔ **Granting ends the run** — a granted directory cannot reach the process that asked for it |
| `checkpoint` | report a finished phase and wait for the go-ahead. `checkpointed` completion mode |
| `task_create` | file a follow-up, inheriting a **narrowed** mandate and a share of the budget. Optional `not_before` (ISO-8601 timestamp, relative delay like `+2h`/`30m`/`+2d`, or Unix epoch ms; rejected if invalid or in the past) schedules a single task so it rests in `scheduled` until due (`t1615`). Optional `project` (project name, UUID, or root directory path; discoverable via `project_list`) targets another active project unless the caller's `mandate.projectIds` restricts it; cross-project filings (`t1466` / `t1608`) and same-project filings from an interactive `conversation` (`t1615`, within budget and lineage depth `<= 2`) skip the controller gate and auto-admit as `scheduled`/`ready`, while cross-project filings never inherit the parent's folder grants (`grantedDirsFor`) or integration branch (`landingTarget`), and refuse `aggregate`. Optional `priority` (`P0`..`P3`) sets priority. Optional `kind` (`work` default, or `conversation` for an interactive conversation thread; cannot be combined with `aggregate`) sets the task kind. With `aggregate` (same project only) the piece lands into your own branch for you to review and land — the way a split piece lands into its plan branch — instead of onto the trunk (t519: prose saying "do not land to main" cannot do this, because landing is the daemon's job) |
| `project_list` | read-only list of active registered projects (`id`, `name`, `root`, `vcs`, `current`), filtered by `mandate.projectIds` when present, so a worker can discover target projects for `task_create` (`--project`) without seeing other projects' boards or settings |
| `handoff` | leave a note for whoever continues; prepended to the next run's prompt |
| `recurring_list` | list recurring task schedules (`r<seq>`, status, cadence, next run, run count) within this project, a named `project`, or `"all"` accessible projects (respecting `mandate.projectIds`) |
| `recurring_create` | create a recurring task schedule (daily, weekly, monthly, interval, or 5-field cron) via shorthand string (e.g. `"daily 09:00"`, `"weekdays 09:00"`, `"weekly mon,fri 10:00"`, `"monthly 1 08:30"`, `"every 2h"`, `"0 9 * * 1-5"`) or structured object; respects `mandate.projectIds` and supports `timezone`, `overlap_policy`, `missed_policy`, `max_runs` |
| `recurring_update` | update, pause (`enabled: false`), or resume (`enabled: true`) a recurring task by `r<seq>` or UUID within accessible projects. Deleting recurring tasks is human-only |
| `delegation_status` | look up whether delegation is enabled for this task, the available `(model, effort)` pairs per capability tier (`[tier:high]`, `[tier:med]`, `[tier:low]`, or custom tiers), the allowed delegation tiers and specific models for this session, and the session's delegation `token` (t1322) |
| `subtask_brief` | return a concise one-line-per-subtask progress summary (status, elapsed time, worker/model, branch/summary, or hold reason) with summary counts and alarm state |
| `wait_workers` | configure a watch on existing direct subtasks and park the task in `waiting_workers`. Select `watch_mode` (`batch` or `progressive`) and optional `interval_minutes` (`5..1440`, or `0` to turn the timer off). Use `task_read` for details. |
| `subtask_brief_alarm` | enable, update, or disable periodic (default `30`m, clamped `5..1440`m) and early-on-settle progress briefs for this task's subtasks (`delegation.brief` notes; auto-disables once all subtasks settle without duplicating `delegation.settled`) |
| `task_split` | file a whole plan at once — 2 to N pieces for a Plan & Split, with dependency edges encoding every required execution or landing order (edge-free pieces may run in parallel); or **one or more** as a *delegation* from any work task or conversation that holds `spawn_tasks` (t704, t1322, §3.1). Optional per-piece `tags` (at most one exclusive capability tier `[tier:low]` / `[tier:med]` / `[tier:high]` plus optional orthogonal tags; the old `class` low/med/high is still read as one tag), `adapter`, `worker`, `model` and `effort` route or pin the piece (t843, tags t1042, exclusive tiers t1322), and optional `token` from `delegation_status` auto-approves valid delegations without raising a human confirmation card. ⛔ Raises **one** approval and blocks on it — unless a person's `/delegate` asked for this delegation or a valid `token` from `delegation_status` is supplied; atomic |
| `task_depend` | add one edge between two pieces of **this task's own** split. ⛔ never an arbitrary task in the fleet |
| `debate_round` | ⛔ **a debate organizer's only move, called once per round.** Either `continue` with one brief per seat — the seats are re-queued and the organizer is stopped until they answer — or `converged` with the agreement, the dissent, the confidence and what is unresolved, which raises the five-verdict card and **blocks until a person answers**. ⛔ An empty dissent is refused |
| `land_work` | ⛔ **conversations only.** Rebase, check and land what this conversation has committed, because the person asked. Refuses anything else, and refuses while a delegated piece is unsettled or a completed one's branch is not in HEAD — `set_aside` names the pieces reviewed and deliberately not merged. Optional `pr_title` and `pr_body` specify public-safe PR details when landing under `pull-request` (t847). Ends nothing — the reply names the branch to keep working on |

⚠️ Adding `task_list`, `task_resume`, and `task_modify` (and widening `task_read` cross-project) changes every worker session's tool-definition prefix.
Existing sessions retain their frozen MCP config until they end; fresh ones pay the new prefix so a
worker can inspect, coordinate, resume, and modify tasks across accessible projects without database access.

⛔ **`task_complete` and `await_human` are the only two ways a run can end, and an agent that calls
neither leaves the task reading `running` for ever.** An ordinary run stays open until completion is
reported — that is the whole of its contract — so a turn that simply ends leaves the run open, the
workspace held and the worker slot reserved until the daemon dies. `endConversationTurn` closes that
gap for a `conversation`; `await_human` is what closes it for a task.

⭐ Measured on t226, 2026-09-05. The agent landed its work by hand, the trunk tripwire in `finish.ts`
refused to close the task — correctly — and the operator replied *"go with option C: I will close it
out myself."* The agent obeyed and stopped, and had nothing to call that meant *"I have stopped"*:
`task_complete` would have asserted a success the tripwire had just refused, `handoff` records a note
and ends nothing, and `ask_human` asks a question it no longer had. The session sat live and idle and
the board showed the task running all evening.

⚠️ **It is one small step from being a quieter `task_complete`, and its description is what stops
it.** The tool says in as many words that it is not a way to finish early, and the prompt names it
*appended to* the sentence asking for completion rather than beside it — an exit offered as an
alternative to finishing is an exit an agent takes. The run ends `blocked`, never `completed`, so the
estimator is never fed a job that stopped half way through as though it measured the whole one.

⛔ **And the daemon no longer relies on the agent reaching for either one.** An agent that ends its
turn having called nothing is now noticed: the `result` record is written down and, once `quietSince`
proves nothing has happened for `IDLE_TURN_AFTER_MS` (3m), `runWatchdogs` performs the `await_human`
verdict on the agent's behalf — run `blocked`, task at `awaiting_human` carrying the agent's own last
words, session warm, nothing landed or committed. ⚠️ It is a **safety net, not a third contract**: the
prompt still asks for `task_complete`, this still refuses to read a completion out of prose, and an
agent that stops without saying so still costs three minutes and a person's attention. Measured on
t249 and t254, 2026-09-06 — the same run left open for forty-five minutes, twice. See
`idleturn.test.ts` and [`architecture.md`](architecture.md) §"An agent has two ways to end a run".

⚠️ `ask_human` blocks until somebody answers **or the session's prompt cache expires**. That is
deliberate: an answer arriving while the session is warm costs a cache read, where the same answer
after a restart costs a full rebuild. ⛔ **So the server beats while it waits.** Claude Code aborts a
stdio call silent for 1800s — well inside that hour — and every call that can wait on a person or on
the checks (`approve`, `ask_human`, `checkpoint`, `request_directory`, `land_work`, `task_complete`)
sends `notifications/progress` every 60s (`keepAlive`, [`adapters.md`](adapters.md)). ⛔ And the daemon
does not trust its waiter alone: a turn's `result` parks any question still open in that session
(`parkQuestionsForTurnEnd`), and an answer reaches a waiter only while the run that asked is still
open — otherwise it is a parked answer and re-queues the task. t708 (2026-09-26) is what both cost:
the CLI gave up at 30 minutes, the answer 51s later was delivered into nothing, and the task read
`running` with no run. ⛔ It replaced `request_human`, which routed through the approval
path — an agent asking *"OAuth, session cookies, or magic link?"* got back `The operator agreed.`
It supports multiple selection via `multi_select: true` (or `multiSelect`), extracts embedded XML
attributes, and detects multi-select intent from phrasing.

⛔ **Whether a question gets buttons or a text box is decided from what it *has*, not from what the
asker claimed.** `normaliseAsk` (shared/policy.ts) runs inside `insertQuestion`, so every path in —
the MCP tools, the `NEEDS DECISION:` contract, the CLI's own `AskUserQuestion` — is repaired once:
a `choice` with no options becomes `text`, and options that arrived become `choice` even if the call
said otherwise. ⭐ Measured on t235, 2026-09-06: three `ask_human` calls in a row reached the daemon
with `header` intact, `options_json` null, and their choices still sitting in the question string as
a literal `<parameter name="options">["A - …", …]` block. Each was a three-way decision the agent had
made properly; each reached the operator as a text box full of XML and was answered by typing a
letter. So a leaked `<parameter>` block is now read back out of the question text — that is
recovering an argument the model demonstrably sent, not guessing choices out of prose, which is
still refused (see `needsDecisionIn`) — and `options` accepts a bare JSON string as well as an array,
because rejecting the call only teaches the model to flatten its choices into the question instead.

⚠️ **An adapter with no MCP has no `ask_human` over MCP** — one with `agentCli` has it as a shell command
(§6), and keeps the line below as its fallback. Its prompt asks it to end with a `NEEDS DECISION:`
line plus one `- option — detail` bullet per choice, and the daemon files a real `Question` row from
it. Multiple choices are indicated with `NEEDS DECISION: [multi] <question>` or `(select all that apply)`.
The operator UI also includes a `+ select multiple` mode toggle on question cards.
⛔ However it arrived, a question that does not become a row is a question nobody can reply to.

### `request_directory`, and why granting one ends the run

**Directory access mode (`Settings.directoryAccessMode`, `t1606`):** `confirm` (default) pauses and shows a dedicated Yes / No card (with an optional rejection reason and a local-only **Always trust** shortcut) for both `request_directory` and `directory_add` (deferring folder creation until granted); `trust` auto-approves both without a card, attaches the folder, and restarts the run with it writable.

⛔ **The hole it fills is not that an agent could not ask — it is that no answer could do anything.**
Measured on t469, 2026-09-15: codex asked *"Grant write access to `C:\Dev\warmstart-site\.git` so
the completed changes can be committed"*, the card reached the operator, and they typed *"Continue."*
Nothing changed, because nothing a person types into a thread widens a sandbox. The run was
abandoned and the work redone on another worker. A question whose only useful answer is out of the
answerer's reach costs a person's attention and returns nothing.

⛔ **A sandbox fixes what it may write before the first token.** Codex reads its roots off the `exec`
argv and re-applies the ACLs from that frozen payload before every command; the stream transport has
no mid-flight channel to widen one; and driving a TUI to type `/add-dir` is the one thing the
invariants refuse. So an approval can only ever be a fact about the *next* process — which is why
**Grant** ends this run and requeues the task at once, and why the button says so: the new run costs
tokens, and a person clicking *yes* to a permission must not be surprised by a charge.

⚠️ **Nothing under it is new machinery, deliberately.** A granted folder is the same `folder`
attachment the composer's *Attach a folder* writes, so `grantedDirsFor` re-grants it on every later
run and down every lineage (t462). The card is an ordinary `Question`, so it draws on the desktop and
the phone unchanged. Before `continueTask` requeues the task, Warmstart closes the pre-grant live
session (`closeAndWait` in `resumeWithGrant`, or `closeIdleSessionsForRestart` on a parked
`question.answer` grant / resting `task.message` folder attachment — `t1469 ← t1438`) and retains
the workspace on the task, so the next dispatch actually spawns a fresh process carrying `--add-dir`
and resumes the conversation rather than continuing warm into the pre-grant sandbox.

⛔ **Only a grant is terminal.** A refusal, a path that is not a directory, a path inside the
workspace and a directory this task already holds all leave the turn open with a sentence the agent
can act on. Ending a run over a mistyped path would throw work away over a typo. ⛔ And
*already granted* is refused **without raising a second card** — the resumed run arrives holding a
conversation in which it asked for this directory, and re-asking is the loop AGENTS.md names.

⚠️ **MCP-capable adapters, and `agentCli` ones through the helper** (§6: a deferred grant is applied
when the operator answers, so the run that answer starts has the directory). Every other adapter is told in
its prompt to name the absolute path after `NEEDS DECISION:` and stop; the operator attaches that
folder to the question's answer with the card's [+] menu (a folder alone counts as an answer) and
the next run has it — the attachment rides the answer's own thread message, so `grantedDirsFor`
grants it exactly as a composed one (t521). Same outcome, one more step, and no tool call.

⛔ **`task_split` blocks on a structural approval, and that is the point.** An agent told in its prompt
to ask before splitting can forget; an agent whose tool call does not return until a person has answered
cannot. ⛔ **One approval for the whole split, not one per piece:** every coding subtask trips `riskOf`'s
`controller` gate, so a split of five would otherwise raise five consults and leave five paused tasks — and on
an install with no controller turn available, none of them would ever run.

⚠️ Its reply text is load-bearing either way. On approval it names each piece as `t<seq>` and tells the
planner to **stop**, because an agent that carries on after splitting is spending a billed turn on work
it has just delegated; on refusal it carries the operator's own note, so the planner revises rather than
re-filing what was just turned down.

⚠️ **Two more tools is a bigger prompt prefix on every worker session, not only on plan tasks** — a
session's MCP config is frozen for its lifetime and workers on one project get identical configs (§2).
That is a real, recurring cost, paid to avoid a third tier and the third prompt-cache prefix it would
buy. `checkpoint` sets the precedent: registered for everyone, *named in the prompt* only where it
applies.

⛔ **`debate_round` blocks the same way, for the same reason, and it is one tool rather than three.**
A separate `debate_post` for seats buys nothing — a seat's position is already carried by
`task_complete`'s summary, which is already written onto the thread as an `agent` message — and a
third *tier* would buy a third prompt-cache prefix on the install, which §2 warns about by name.
⚠️ Its refusals are load-bearing: a missing dissent section, a brief count that does not match the
seats, and a request for more rounds than the operator authorised each come back with the reason, and
after three failures the debate is handed to a person with every position intact. ⛔ **It never
guesses a winner** — an unarbitrated debate is still N useful answers, and a fabricated agreement is
worse than none.

⚠️ **`land_work` pays exactly the same price, and it is worth saying out loud because it is used by
one task kind.** Adding it changed the tool definitions, which invalidates **every** worker session's
prompt-cache prefix on the install — not only conversations' — and every session opened before it
carries the old config until it ends (§2). It follows `checkpoint`'s mitigation: registered for
everyone, named in the prompt only where it applies, which is `conversationInstruction` in
`prompt.ts`.

⚠️ The approval window holds the planner's worker slot — `awaitingHumanReservations` counts an
`awaiting_human` task against `maxConcurrent` so the answer can resume a warm session. Same price
`ask_human` already pays, and worth knowing before a split is raised at midnight.

### 3.1 Delegation from any task (t704, t1322)

`task_split` is how a work task or a conversation hands part of its work to other agents (via native MCP or `warmstart-agent task_split` for `agentCli` adapters, t1289). The authority is the task's own `spawn_tasks` plus optional `allowedTiers` and `allowedModels` on `task.mandate` — the thread's **Delegate ▾** pill writes them via `task.update { delegationPolicy }` and `delegationRefusal` (`delegation.ts`) names why delegation is refused — and the prompt names `delegation_status` and `task_split` in one clause (`delegationClause`) only while it is on, on a git project. ⚠️ Off never changes the MCP config, so switching costs no prompt-cache prefix; the agent is told by a `delegation.toggled` note on its next turn. The agent calls `delegation_status` to inspect available models per tier (`[tier:high]`, `[tier:med]`, `[tier:low]`, etc.), allowed tiers/models for the session, and the session's `token`. When `task_split` is called with that valid `token` (or after a person's `/delegate`), and every piece's tier and model satisfy `allowedTiers` and `allowedModels`, the split auto-approves and starts immediately without raising an approval card; any disallowed tier/model or invalid token is refused immediately. Pieces may specify target `worker` (label or UUID), `adapter` (id or alias), `model` (concrete name or AutoModel shorthand), and `effort` alongside `tags` (t843, t1042, t1322; `class` is the older spelling of one tag); targets are verified at admission and formatted on the approval card. ⛔ A `model` must be an id the target adapter's cost model can price (t867): t866 was filed with `sol-6` for CodexFirst, which lists `gpt-6-sol`, and Codex answered 400 *"'sol-6' model is not supported"* and held the account out. `validateSplit` now refuses an unpriceable name (and an effort the model lacks) before the card is raised, naming the id it probably meant.

Delegated pieces run as `commit-and-verify` on branches cut from the caller's branch
(`landingTarget`). The caller reviews and integrates the branches it wants to keep.

`task_split` starts a watch automatically. The default `watch_mode: "batch"` wakes the caller
once all direct children settle. `"progressive"` also wakes it for each settlement. Either mode
accepts `interval_minutes` for periodic briefs and alerts once per child after 60 minutes without
task or transcript activity. The timer is off by default. A reply can resume a parent while its
watch is active. Updates are saved to the thread, and a pending human question keeps its gate.

## 4. Controller tier

Read the fleet and move work about. Handed only to the chat session.

| Tool | Does |
|---|---|
| `fleet_status` | every worker, its quota reading **with the age of that reading**, and its live sessions |
| `task_list` | the board: status, origin, lineage, spend |
| `task_get` | one task, its whole thread, and every run against it |
| `task_create` | file work directly into the queue (`ready`, `scheduled` when future `not_before` is given, or `blocked` when `depends_on` is given). `not_before` accepts ISO-8601, relative delay (`+2h`/`30m`/`+2d`), or Unix epoch ms |
| `task_update` | retitle, reprioritise, set an estimate, or schedule/reschedule via `not_before` (`null` clears). ⛔ Does not change status directly |
| `task_cancel` | wind down into a resting state (`paused_user` or `cancelled`). ⛔ Cancel is not delete, and there is no delete here |
| `estimate` | the median of completed runs, with its confidence and **basis** |
| `approval_list` `approval_answer` | the open permission gates |
| `resource_status` | what is contended and by whom |
| `project_list` `project_add` `project_settings_update` | list active projects, create/register a project (with optional git/jj init, checks, post-landing, policy), and update a project's name, landing verify checks (`check`/`checks`, `check_groups`), post-landing commands, or policy (including `epoch`) by project id |
| `recurring_list` `recurring_create` `recurring_update` | list, create, update, pause, or resume recurring task schedules (`recurring.list` / `recurring.create` / `recurring.update`). Delete remains human-only |

⚠️ `fleet_status` returns `sampledAt` beside every percentage. A quota percentage is never current;
check the age before reasoning about it ([`cost-model.md`](cost-model.md) §5).

## 5. Adding a tool

1. A worker tool goes in `workertools.ts` (both transports pick it up); a controller tool inside
   `index.ts`'s `if (TIER === 'controller')` block. ⛔ A worker tool that waits on a person must wait
   through `askQuestion`, which is where a helper call is deferred (§6).
2. It must reach the daemon over `rpc()` and hold no state of its own.
3. ⛔ It may not delete anything, widen a mandate, or reach outside the caller's project.
4. Say in the description what the tool is *for*, not what it does — these strings are the only
   documentation the agent ever reads, and they are how the fleet's contract is actually expressed.
5. Update the table above, and note that the prefix change invalidates every cached prompt.

## 6. `warmstart-agent`: the worker tier without MCP (t1137)

An adapter with `mcp: false` and `capabilities.agentCli` gets the same worker tools as a **shell
command**. `agentcli.ts` (daemon) mints a per-session token at spawn and puts four variables in the
CLI's environment and puts `<dataDir>/bin` at the front of its PATH.
The shims invoke the native `warmstart-agent` binary named by `WARMSTART_AGENT_BIN`.
PowerShell uses a `.ps1` shim to preserve multiline arguments that cmd truncates.
Use `--args-file <path>` or `--args-file -` for large payloads or when calling from cmd.
[Runtime setup](../crates/warmstart-daemon/src/runtime/helpers.rs) writes the shims and the
per-session credentials.

⛔ **The token is not the daemon's and opens one door.** `POST /agent` takes only agent tokens (the
daemon's is refused there, and an agent token is refused on `/rpc`), only `AGENT_METHODS`, only
`question.ask` as `ask_human`/`checkpoint` (an agent-worded card must not carry a grant), only while
the session has an **open run**, and at most `AGENT_CALLS_PER_MINUTE` (30, chosen) per session.
`sessionId` is written from the token. Revoked when the session exits; in memory, so a daemon
restart (which ends its PTYs) voids every one.

⛔ **A wait on a person is deferred, not held.** A vendor's shell tool kills a command long before an
operator's hour, so under `runAsHelper` `askQuestion` files the card **already parked** and ends the run
`blocked` (`parkForHuman`, quiet) — the reply says STOP — and the answer resumes the task like any
parked answer. `request_directory` stores `{path, why}` on the card (`questions.action_json`) and the
grant is applied **at answer time**; `task_split` stores its pieces and the resumed agent files them
with `task_split --approval <card>` (once: `consumedAt`); a converged `debate_round` takes the existing
parked-debate path. `task_complete` and `land_work` still block on the checks — the daemon finishes
them whether or not the shell is still listening.

⛔ **An MCP `task_split` can lose its call too, and its approval must still file** (t1232). On t1228
(2026-10-24, codex-cli 0.162.1) codex ran the call in a background exec cell, ended its turn 86s later,
and the approval reached it as a bare *The operator chose: …*. It re-sent the pieces, which raised a
duplicate card, and that call died at codex's `timed out awaiting tools/call after 300s`. Two
adapter-neutral repairs: an approval no live call took is written with event `split.approved` and the
card id in `detail`, and the prompt appends how to file by it (`splitApprovedPrompt`, MCP or helper
wording from `capabilities.mcp`). And `sameSplitCard` makes identical pieces the same card: an approved,
unfiled card is filed through it, and an unanswered one in the same run is pointed at rather than
duplicated. A refused card is not matched, so re-sending refused pieces asks again.

⛔ **The turn end must not overrule the helper.** On an MCP-less adapter `onStreamResult` reads a turn
with no contract line as complete; after a helper call ended the run that reading reopens the task
through `resumeIdleConversation` and finishes work waiting on a person. Both `onStreamResult` (after preserving any non-error closing prose written beside `warmstart-agent` calls via `proseFrom` / `postRunProse`, t1394) and `resumeIdleConversation` check `helperEndedLastRun` and return early (`agentcli.test.ts` goes red without it) — the latter because the model's closing `assistant_text` can arrive >5s after the
`/agent` HTTP call closed the run (`RESUME_QUIET_MS`), and treating that closing line as an
unprompted wakeup opened a phantom run and cleared `helperEndedLastRun` before `result` arrived
(t1349 ← t1338, 2026-11-13). The `TASK COMPLETE:` / `NEEDS DECISION:` lines stay in
the prompt as the fallback (`agentCliClause`).

⚠️ The shims sit in the data directory and are **executed by agents, never loaded by the app**; their
text is fixed (no path, no token) and rewritten on every spawn that finds it changed.
