# Conversations — when a task reuses one, and when it starts fresh

Every task an agent runs begins by rebuilding the same thing: the project's instructions, its skills,
its file layout. Measured on 2026-08-28 with `claude 2.1.250`, saying *"remember this number"* in an
**empty directory** cost **41,542 cache-creation tokens**. In a real repository it is larger, and
every task was paying it.

This page is what the tool does about that, and what it costs you to let it.

> **Audience:** anyone touching continuation, resume, conversation reuse or sharing.
> **Authority for:** when a task reuses a conversation, the lease, and what a borrower is told.
> What a reuse *saves* is [`cost-model.md`](cost-model.md); how the scheduler scores warmth is
> [`routing.md`](routing.md); session state as a union is [`data-model.md`](data-model.md) §4.

---

## Three things, in order of how much they save

**1. Continuing.** A task replied to while its session is still alive goes straight back into it.
Always on, nothing to configure — the workspace, the branch and the context already belong to that
task and nothing is disclosed to anyone.

**2. Resuming.** A task whose session has *exited* — the normal case, since completing a task closes
it — normally reopens the same conversation rather than starting a new one. `--resume` on Claude
Code, `--conversation` on Antigravity. A conversation whose measured prefix has lapsed and which has
already grown past the compaction break-even starts fresh instead: rebuilding that entire prefix only
to compact or carry it forward is a false saving.

> Measured the same day: the resumed turn read back **41,542** cached tokens and wrote **65**.
> ⚠️ On Antigravity the conversation is restored but no cache read is reported and input tokens roughly
> double, so there it buys *context*, not a discount. See `docs/adapters.md`.

**3. Sharing.** A task uses a conversation **another task** has been having. ⛔ **On by default**
(changed 2026-09-19; was `off`), because a from-scratch install otherwise starts every task cold,
defeating the product's own point. It still has a cost that is not measured in tokens — an agent
joining a conversation sees everything said in it — so a project or a task can turn it back off. It
takes two forms, and the second is the one that will fire on most fleets:

- **joining a live one** — the lender is parked (`awaiting_human`, say) and its session is still up;
- **reviving a finished one** — the lender is done, its session closed, and the borrower reopens that
  conversation with `--resume` instead of starting cold. Since completing a task closes its session,
  nearly every warm prefix in a project belongs to a task that has finished, which is why this is the
  common case rather than the exotic one.

## What sharing actually costs

An agent that joins a conversation **sees everything said in it** — the other task's instructions, its
files, its mistakes. That is the point (it is why the context is worth having) and it is also the
risk. So:

- Sharing never crosses a **project**. One repository's work never appears in another's conversation.
- It never crosses an **account**, because a conversation lives inside one worker's isolation root.
- It changes **nothing about authority**. A task's `mandate` still decides what it may do. Sharing
  lets a task *read* a conversation; it never lets one act beyond what it was granted.

⛔ Because it widens who sees what, it ships **off at every tier**. Upgrading into a build that has
this feature does not turn it on.

## Turning it on

| tier | where | values |
|---|---|---|
| Fleet | Settings → Fleet settings → **Reusing conversations** | `off` · `on` |
| Project | the project's **Settings** tab → **Policy** → *Reusing conversations*, or `session.share` in `.warmstart/project.json` | `off` · `on` · `inherit` |
| Task | the **Reuse / Fresh** pill under the New Task prompt, and its **Thread** tab | `inherit` · `on` · `off` |

Resolved **task → project → fleet**, taking the first that is not `inherit`.

⚠️ `inherit` is a real value, not a blank. A task left on it follows its project as the project
changes; a task set explicitly to the same value does not.

⚠️ Changing a task's setting takes effect on its **next** run. Unlike the finish policy — where
switching a finished task to a landing policy lands it — this only records a preference. A task
already talking in a conversation is never moved out of it, because moving an agent mid-thought is
the one thing this must not do.

```json
{
  "schema_version": 1,
  "session": { "share": "on" }
}
```

## When a conversation will not be offered

All of these must hold, and each refusal is named in the log rather than reported as "no suitable
session":

1. **Same project** and **same account**. A task pinned to a particular worker or adapter is never
   handed a conversation on another one: a constraint that held everywhere except when a warm
   conversation was available would mean *unless it is inconvenient*.
2. **Same model, and same effort.** ⭐ A prompt sent into a conversation is served by the process
   already running it — the model and the reasoning effort were fixed when that process was spawned,
   and there is no argument that changes them mid-conversation. So an Opus task is never quietly
   served by a Sonnet conversation because that one happened to be warm. ⚠️ Compared against what
   this task *would resolve to on that account* (task → worker → the CLI's own default), which is the
   same answer the dispatch itself reaches. ⚠️ Unknown is not a mismatch: a session whose CLI chose
   its own model records none, and reading that as "different" would refuse a real saving over a
   fact nobody wrote down.
3. **It holds a workspace** — for a live conversation, since one with no worktree has nothing to
   lend. A finished one is reopened in the borrower's own tree, and it must be *the same directory*:
   Claude Code files transcripts under an encoding of the cwd, so `--resume` from anywhere else
   finds nothing and starts cold while reporting success. A lendable conversation is therefore also
   a preference about which worktree to claim — the borrower asks the pool for that one, after its
   own.
4. **Nobody else has it.** Never one with a run in flight, and never one already handed to another
   task — see *the lease* below.
5. **Its CLI can resume.** Codex declares it cannot, today, because the flag is unwired here.
6. **It has room.** Past **60%** of its context window it is not offered: a borrowed conversation
   about to need compaction is a false economy, since you pay to read a large prefix and then pay
   again to compact it. ⚠️ A fraction, not a token count — windows across the fleet differ by an order
   of magnitude.

The emptiest qualifying conversation is offered first, since it has the most room for the borrower's
own work.

A quota handoff that will close a session also removes it from the cache clock's moves. The scheduler
passes the in-flight closing session to the clock after the persisted preemption warning is cleared;
neither the warning minute nor the wrap-up gap may send a cache-clock prompt that races the handoff.
If the same conversation resumes later, the resume path decides whether it needs compaction.

## Epochs — auto rollout for long-running tasks (t1728)

Long orchestration conversations can degrade from context rot and uncontrolled vendor
auto-compaction. **Epochs** start a fresh vendor conversation inside the *same* task — keeping
`task.id`, `t<seq>`, branch, workspace/trunk lease, mandate, children, delegations, brief alarms,
and the continuous `task_messages` thread intact.

- **Same-epoch resume vs cross-epoch cold start.** Within an active Epoch N, `prompt_dispatch.rs`
  reuses the previous session via `SpawnRequest.resume_from` when the adapter declares
  `resumeSession`, worker/adapter/model/effort match, and `cwd` matches (preferring the previous
  worktree slot). Rolling over to Epoch N+1 starts cold (`resume_from = None`, `started_warm = false`)
  with a curated **Epoch Brief**.
- **Stream & transcript metering.** `turn_handler.rs` records `StreamEvent::Init`
  (`vendor_session_id`), stream-metered `context_tokens` (step-level non-final usage where emitted,
  falling back to final usage), `last_request_started_at` / `cache_expires_at` (from
  `CostModel::cache_expiry_for`), and `StreamEvent::Compact` rows in `compactions`.
  `transcript_tailer.rs` likewise stamps cache expiry and idempotently records `CompactBoundary`
  rows. `task.get` returns real `compactions`, `epochs`, `resolvedEpochPolicy`, and
  `inheritedEpochPolicy`.
- **Policy resolution (`Task → Project → Fleet`).** Unified context strategy (`epoch` · `compact` ·
  `off`), enabled by default for `conversation` tasks (`epochRolloutMode: "conversations"`). Default
  threshold is **500k tokens**, clamped to **65%** of the model's `context_window` when known
  (`null` windows are never invented). Optional `rolloutOnVendorCompact` triggers rollout when the
  next turn is queued or dispatched (user message, queued follow-up, resume, or delegation wake)
  after observing a vendor auto-compaction/checkpoint (for example Antigravity around ~260k) —
  never eagerly while a task parks idle after its last turn finishes (t1795).
- **Hybrid brief generation & anti-loop guard.** When Epoch N's cache is still warm
  (`cache_expires_at > now + 15s`) and `briefMode` is `hybrid`, Warmstart marks the epoch
  `rolling_out` before sending one bounded graceful wrap-up turn (90s timeout, preferring a fresh
  `handoff_note` or closing reply), then merges it with a zero-token **Live Orchestration Snapshot**
  (children, delegations, brief alarms, recent commits, open questions). If the cache has lapsed
  (including adapters with `cache.kind: "unpriced"`), `daemon` mode is selected, or wrap-up
  fails/times out, Warmstart falls back immediately to a zero-token deterministic **Daemon Brief**
  built from chronological `sort_order` messages: task objective (first delivered human prompt),
  `handoff_note`, read-only VCS workspace state (branch, unlanded commits via
  `recent_branch_commits`, modified/untracked files) plus recent runs (notes or last activity lines),
  delivered prior turns (excluding undelivered triggering messages like `Resume`), and the
  protected live orchestration snapshot. Both brief builders budget within `12,000` chars with
  Markdown-safe truncation (never leaving unclosed fences or inline backticks, demoting embedded
  headings, quoting multi-line replies, and never chopping the live snapshot).
- **Shared cold-start contract.** `build_epoch_cold_start_prompt_for_caps` reuses
  `build_workspace_contract_section` from `prompt_dispatch.rs` so Epoch N+1 keeps branch safety,
  CLI/MCP, delegation, and Smart Route guidance without duplicating orientation files;
  `finalize_epoch_rollout` records monotonic `sort_order` on `epoch.rolled_over` rows.
- **No mid-flight interruption.** Automatic rollouts run at turn boundaries (`turn_handler.rs`)
  and pre-dispatch (`prompt_dispatch.rs`). Manual rollout (`task.rolloutEpoch`) refuses while a task
  is `running`. Startup recovery resets orphaned `rolling_out` epochs back to `active`.
Claude's stream control interrupt can end the active turn with `aborted_tools` or
`aborted_streaming`; while that interrupt is pending, neither result is a work failure. The queued
`/compact` gets its chance to land. If the session instead exits or fails before a compaction
boundary, the recorded quota preemption still parks the task until the window resets; the unlanded
compaction remains visible, and the next run may resume or start fresh according to the normal
context and cache rules.
⛔ A *conversation's* run ends with the `/compact` turn's own `result`, before the transcript
tailer reads the boundary back, so the park above finds the run closed. `endConversationTurn`
therefore rests the task itself (`restForQuota`) when a quota preemption is active, and the park
only closes the session (t849, 2026-10-01: it used to rest at *your turn* with nothing to resume
it). A `handoff` wrap-up does the same once the agent has recorded its handoff; a destination
reassign and a runaway preemption do not. The project's `quota.autoResume: false` turns every quota
rest into `awaiting_human` (`landing.md`, project.json fields).

## Too full to lend, and what the clock does about it

Past **70%** of its window, a conversation a queued task was refused becomes something the cache
clock will **compact** — move 5b. ⭐ This is the one compaction argued from the queue rather than
from a clock: every other one asks *how long until this session is likely to be wanted*, and a
conversation a ready task has already been turned away from is not idle in that sense at all. It is
wanted now, and shrinking it converts a conversation that can serve nobody into one the queue can
use — typically letting the borrower skip a ~41.5k-token cold start on its next tick.

⛔ Only when the borrower has nothing else it could join, only when being full is the *sole* refusal,
and only with compaction permitted — a compaction bought for a conversation the task still could not
have is the fleet paying for a saving nobody can collect. ⚠️ Asked once, not every tick: a landed
compaction zeroes `tokensSinceCompact`, and the clock's outstanding-move check holds the request
open while it lands.

⚠️ The gap between 60% and 70% is deliberate. In that band a conversation is merely not worth
borrowing; compacting it would spend a full read of a context nobody has asked for.

## The lease, and what happens to the branch

One task at a time may speak in a conversation. That is an exclusive claim rather than a check, so
two tasks in one conversation is not merely discouraged — it cannot be represented.

⚠️ A task resting at **`awaiting_human` does not hold the lease**. Its conversation may be borrowed
while it waits for you, and it takes the lease back when you reply.

When a borrower takes over, the worktree moves to **its** branch, and three notices go out:

- the parked task's thread gets a note saying where its tree went and that its branch is untouched;
- the borrower's thread gets *Joined t<seq>'s conversation — this agent can see that task's work*
  (`event: conversation.joined`, the saving in its detail). ⛔ A task continuing its **own**
  conversation writes nothing — this line exists because a borrow is an information boundary;
- the agent is told, at the top of its next prompt, that **files it read earlier came from a different
  branch** and must be re-read;
- the log records the switch.

Coming back is the same move in the other direction. ⛔ **A worktree holding uncommitted work is never
moved** — the borrower starts a fresh conversation instead. Stashing to make room would take work that
is visible under **Loose ends** and hide it inside a stash you would have to know to look for.

## When the agent comes back on its own

⭐ **A resting conversation can start speaking again without anybody prompting it** (t369,
2026-09-11). An agent that leaves a command running in the background — a CI watch, a long build —
ends its turn, and its own CLI hands it the result minutes later and re-invokes it. The task is at
`awaiting_human` by then and its run is closed, so `runForSession` finds nothing and every assistant
message was dropped on the floor: no peephole, no thread line, no metering, and a task reading *your
turn* with its agent mid-sentence.

⭐ **Since t987 a Claude conversation does not rest in the first place while the CLI lists background
jobs** (`StreamEvent.background_tasks`): the task stays `running` with its run open and the wake
continues the same run. The paragraphs below remain true for the cases that list nothing — another
adapter, a job the vendor does not report, or a hold released because no wake came.

⛔ **The answer is a run**, because that is what work is here: `resumeIdleConversation` in
`scheduler.ts` opens one on the first assistant message, which puts the turn back on the path that
already handles all of it — the peephole finds the run, the metering finds the run, and the ordinary
turn end closes it and writes the agent's words into the thread. The task goes to `running`, a
`conversation.resumed` line marks the boundary, and it rests again when the turn ends.

⛔ **It is not a dispatch and asks no dispatch question** — no quota gate, no scoring, no eligibility.
The agent is already talking on an account that is already spending; refusing would not save a token,
only the record of one. ⚠️ Four refusals, each a way this would be wrong: the conversation must still
be open, the task must be resting rather than running, the **daemon** must not be the one who spoke
(a cache-clock keepalive's reply is our turn, not the task's — `sendPrompt`'s `housekeeping` option),
and the last run must have ended more than five seconds ago, because the tail of a turn can arrive
after the record that ended it.

⚠️ **A session that ended with its turn can never come back this way** (t740 ← t726). A
`streamPrompts: 'once'` CLI (codex `exec`) exits when the turn ends, and the first refusal above —
the conversation must still be open — is then permanent. An agent there that says it will keep
working in the background and report back is making a promise nothing can keep: the task rests at
`idle` after an ordinary successful reply. A worker watch can wake it for another run while
the task is at `waiting_workers`. A human reply can resume it from either state.

## What a returning agent is told, and what it is not

A run into a session **that has already heard this task** is sent the new message and nothing else. No
restated title, no re-appended contract, no re-sent orientation — that session read all of it on its
first turn and has not stopped since. What it does get is one sentence re-anchoring it: *your
instructions from the start of this task still apply*, plus how this run is to be reported finished
(`task_complete`, or an explicit end-of-reply `TASK COMPLETE:` line).

⛔ **Re-teaching a session what it already knows is not free and not neutral.** It costs ~200 tokens a
turn, and it reads to the agent as new instruction — an agent told its task afresh alongside a
follow-up has to work out which of the two it is being asked to do. Conversations have been sent this
way since t260; ordinary work tasks joined them in t286.

Three things put the full framing back, and each is a case where the session genuinely does not hold
it:

| case | why |
|---|---|
| a **cold or borrowed** session | it has never heard this task |
| a **compaction** landed since this task last spoke | the framing may have been summarised away with everything else — read from the `compactions` table, against the start of this task's last run in that session |
| the conversation **contract was withdrawn** | the turn is now under a different contract from the one it was told, so it is told the new one. ⚠️ Neither Commit nor Land withdraws it any more — both leave the task an open conversation — so the one thing that reaches this is an operator setting the task’s own **finish** dropdown |

⚠️ Plan tasks are the deliberate exception: a planning or resolving turn always carries its full
instruction, because that instruction rolls up what the children actually did and is new every time.

On a cold or post-compaction dispatch, `promptFor` puts the effective execution contract before
the task content. A first dispatch ends with **Current request** and the person's original words.
A recovery dispatch labels the opening words **Task goal**, keeps a handoff, earlier turns and
landing outcomes as recorded context, then ends with newly delivered messages under **Current
request**. If there is no new message, **Current action** says to continue from the recorded state.
The headings describe provenance; they do not create a separate instruction role. Message text is
not parsed back from this rendering. Attachment paths sit beside the message that carried them.
The same renderer serves dispatch and preview, while delivery marking still happens only on dispatch.
On a one-turn adapter, the contract says that Warmstart runs configured finishing checks after the
commit and asks the agent for useful validation during its turn; it does not also demand the full
check list before reporting complete.

## What a cold agent is told first

Ahead of the task itself, a cold prompt names the orientation documents this project actually keeps —
`AGENTS.md` (how to work in this codebase), `HANDOFF.md` (where the work stands), `README.md` (what
the project is) — one clause each, rules first.

⛔ **Only the ones on disk are named.** Telling an agent to read a `HANDOFF.md` a repository has never
had sends it looking, finding nothing, and spending a paragraph deciding whether the tool is wrong or
the checkout is. The three names are the same set the add-project wizard offers to scaffold, so a
project that took the scaffolding gets the sentence and one that declined it is untouched.

A project may also add a **seeding prompt** of its own — *Read CLAUDE.md before you start*, *the API
contract lives in docs/api.md* — carried verbatim, after the doc line rather than instead of it. Both
live under `prompt` in `.warmstart/project.json` and are set from the project's
**Settings** tab → **Cold start**:

| tier | where | values |
|---|---|---|
| Project | **Settings** → **Cold start** → *Orientation docs*, or `prompt.orientation` | `auto` (default — name the ones that exist) · `off` |
| Project | **Settings** → **Cold start** → *Seeding prompt*, or `prompt.seed` | any text, or empty for none |

⚠️ Both travel on exactly the prompts that restate the task — which is to say cold, borrowed, and
post-compaction runs, and no others. A project that turns orientation `off` and writes no seed is back
to the prompt as it was before t286.

## What a cold successor is told about the conversation it is joining

⛔ **A cold prompt carries the turns of this task the new session was never in.** The opening prompt
and anything undelivered travel in full, as they always have. Everything between them — each
follow-up the operator typed, each reply the agent gave — was delivered to a session that no longer
exists, so before t562 none of it travelled: an operator who switched worker mid-thread got a
successor holding the original instruction and nothing since. Measured on t557, 2026-09-19: the
worker was switched twice, and the prompt the incoming codex run received was the opening request
verbatim, without either of the two revisions it was being asked to make or the draft it was being
asked to revise.

Each of those turns arrives labelled `[earlier turn — the person]`,
`[earlier turn — the agent that was working on this]` or `[earlier turn — Warmstart]`, under a
sentence saying they are **context, not instructions to carry out again** — an agent handed a
transcript otherwise reads the last imperative in it as its own, and the last imperative in a recap
is usually a request the previous agent already carried out.

⛔ **Cold only, and *cold* means the session, not the task.** A resumed session holds these turns in
its own transcript and a compacted one holds a summary somebody has already paid for; replaying the
thread into either is the double charge the delivery bookkeeping exists to prevent. `system` timeline
rows stay out too — the two that matter to a successor, `landing.failed` and `finish.held`, already
travel through the outcome filter and are delivery-tracked there.

⚠️ **Bounded, and the bound says so.** A turn over its budget (4,000 characters for a person's,
2,000 for an agent's) is cut at a line boundary and labelled *abridged*; past ~12,000 characters
total the **earliest** turns fall off and the header says how many are not shown, because what a
successor most needs is the last thing asked and the last thing done. Nothing is trimmed silently.

⚠️ **Where the rest of it is depends on the adapter, because the channel does.** On an MCP adapter
the block ends by naming `task_read`, which returns the complete thread and every prior run. On one
without MCP — codex (`openai-compatible`), agy, every declarative adapter — there is no such tool, so
this block *is* the whole record that agent will ever see and it is told to re-read the files an
abridged turn refers to rather than trust its account of them.

## What a borrower is told

An agent reopening another task's conversation is told so **at the top of its first prompt**: that
everything above belongs to a different task, that it is background rather than instructions, and
that any file it means to rely on must be re-read. ⛔ And its own prompt is restated in full, which
a resumed conversation of its *own* would not be — there the conversation already contains it. The
failure this prevents is not a stale file: it is an agent that carries on somebody else's work
believing it is its own.

The lender's thread is told too, by name, on the run that borrowed it. ⛔ *Who else has been in this
conversation* is the one question sharing makes unanswerable from every other screen.

## Reading what happened

A task's **Thread** tab lists its runs. Each is marked **warm** or **new**, and carries **the id of
the conversation that served it** — click it to copy. That is the string to pass after `--resume` or
`--conversation`, so it is the vendor's own id where the CLI named its conversation and ours where it
took the one we gave it.

⛔ Per run, not per task. A task that ran three times may have run in three different conversations —
which is the whole point of resuming and sharing — and the ledger beside the thread names only the
latest. ⚠️ Runs recorded before this existed show no warm/new marking, rather than guessing.

⚠️ **Thread is not Conversation.** The tab holds a task's messages; a conversation is the agent
session those messages were said in. One thread can be served by several conversations, and one
conversation can serve several threads. See `docs/glossary.md`.

**Settings → Conversations** is the other direction: every conversation the fleet has opened, which
account and worktree it belongs to, what branch its tree is on, and — expanded — **which tasks it
served**. The header counts how many served more than one task, which is what sharing looks like from
the outside.

⛔ That count is the reason the page exists. A task's own pane says which conversation it is in;
nothing else says who *else* has been in it, and once a conversation outlives the task that opened it
that is the difference between the saving working and an agent having read work nobody meant to show
it. Both look identical from the task list.

⚠️ Read-only, deliberately. The only honest actions would be *run a task in it*, which the task pane
already offers, and *close it*, which the cache clock owns — and a close button beside a live agent
is an invitation to kill a run by tidying up.

## ⛔ Debate seats are never shared, and it is not an operator setting

The gates are *same project, same account, same model, same effort, clean, room to grow*. **Two seats
of a homogeneous debate match every one of them.** So with session sharing on, seat 2 would be
dispatched into the conversation seat 1 had just finished, read everything seat 1 argued, and the
blind first round would silently not be blind — with no error anywhere, and a cheaper bill that looks
like a win. That is the whole failure: it produces a *wrong answer* rather than an error.

So `openDebate` (the original debate workflow) files every seat with
`sessionSharing: 'off'`, unconditionally, and there is no control that changes it. ⚠️ Sharing is
`on` at the fleet tier by default (2026-09-19), so this override is what keeps a homogeneous debate blind.

⚠️ **A seat's *own* session across rounds is a different mechanism and is exactly what we want.**
`warmSessionFor` tries a task's own runs first, needs no permission and discloses nothing to anybody.
Debate's cost is dominated by re-reading, so keeping each seat's own context between rounds at cache
rates is the saving this feature is built on.

## Why it is built this way

The gates above are mechanical — no scoring, no model judgement about whether two tasks are "related".
That was deliberate. A topic score has no ground truth: when it misfires there is nothing to check it
against, and being wrong means an agent has quietly read work it was not given. A rule you can predict
from the outside is worth more here than one that is right slightly more often.

⚠️ Scoring is not ruled out — the gate returns a ranked list precisely so a score can join the
comparator later — but it is not what decides whether two tasks may see each other's work.
