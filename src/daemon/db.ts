import { DatabaseSync } from 'node:sqlite'
import { statSync } from 'node:fs'
import { dataDir, ensureDir, legacyDataDirs, paths } from './paths.js'
import { dirname, join, sep } from 'node:path'
import { log } from './log.js'
import { costModel } from './costmodel.js'
import { namesAnAuthor } from './blinding.js'
import { TASK_QUALITY_RECOMPUTE_SQL } from './qualitysql.js'
import { readRoutes, routesFromLegacy } from '@shared/modelroutes.js'
import { upgradeLegacyClass } from '@shared/modeltags.js'
import type { ModelClass } from '@shared/modelclass.js'

/**
 * Storage.
 *
 * Deliberately `node:sqlite` rather than better-sqlite3: it ships inside the Node that Electron
 * already carries, so there is no native module to rebuild against Electron's ABI and nothing to go
 * wrong at packaging time. Measured working under Electron 44 (SQLite 3.53.1) on 2026-08-25.
 * The API surface used here is small and wrapped, so swapping the driver later is a one-file change.
 */

/**
 * One migration: SQL, or a function where the statement cannot express itself.
 *
 * ⛔ **A function is for making a migration *replay-safe*, and nothing else.** `sessionstate.test.ts`
 * rewinds `user_version` and reopens to drive the repair against real data, which re-runs every
 * migration after it — so each one has to survive being applied twice. SQL says that for itself with
 * `if not exists`; `alter table ... add column` has no such spelling in SQLite, and a duplicate
 * column then fails a suite that is not about columns at all. ⚠️ Not an escape hatch for logic: a
 * migration that needs to *decide* something is a migration that will decide it differently next
 * year, against data nobody has any more.
 */
type Migration = string | ((conn: DatabaseSync) => void)

/** Does this table already have this column? The guard an additive migration needs to be re-runnable. */
function hasColumn(conn: DatabaseSync, table: string, column: string): boolean {
  const cols = conn.prepare(`pragma table_info(${table})`).all() as { name: string }[]
  return cols.some((c) => c.name === column)
}

/**
 * Decide which subscription every unstamped run was billed against.
 *
 * ⛔ Self-contained on purpose: `runs`, `workers` and the compiled-in cost models, and nothing else.
 * Verified 2026-09-02 that every one of this install's 238 runs carries a `cost_model_id`, so no
 * adapter registry has to be reached for — which is what keeps this out of an import cycle.
 *
 * ⚠️ A function rather than SQL only because the decision needs the cost models' own `detect` and
 * `match` lists, which are data in `costmodels/*.json`. It decides nothing this file invents.
 */
function backfillRunPlans(conn: DatabaseSync, what: string): void {
  /** ⚠️ Read verbatim, never parsed. `WorkerIdentity.subscriptionType` is the vendor's own word. */
  const subscriptionOf = (identityJson: string | null): string | null => {
    if (!identityJson) return null
    try {
      return (JSON.parse(identityJson) as { subscriptionType?: string | null })?.subscriptionType ?? null
    } catch {
      return null
    }
  }

  interface Row {
    id: string
    worker_id: string
    started_at: number
    cost_model_id: string | null
    quota_before_json: string | null
    quota_after_json: string | null
  }
  const pending = conn
    .prepare(
      `select id, worker_id, started_at, cost_model_id, quota_before_json, quota_after_json
         from runs where plan_id is null and coalesce(plan_source, '') != 'override' order by started_at asc`
    )
    .all() as unknown as Row[]
  if (pending.length === 0) return

  const identities = new Map<string, string | null>()
  for (const w of conn.prepare('select id, identity_json from workers').all() as unknown as Array<{
    id: string
    identity_json: string | null
  }>) {
    identities.set(w.id, subscriptionOf(w.identity_json))
  }

  const windowsOf = (r: Row): string[] => {
    const ids = new Set<string>()
    for (const json of [r.quota_before_json, r.quota_after_json]) {
      if (!json) continue
      try {
        const q = JSON.parse(json) as { windows?: Array<{ id: string }> }
        for (const w of q.windows ?? []) if (w?.id) ids.add(w.id)
      } catch {
        // A snapshot that will not parse is a snapshot that says nothing. Not an error worth having.
      }
    }
    return [...ids]
  }

  interface Decision {
    planId: string
    source: string
  }
  const decided = new Map<string, Decision>()

  // 1 - the run's own window shape.
  for (const r of pending) {
    if (!r.cost_model_id) continue
    let cm
    try {
      cm = costModel(r.cost_model_id)
    } catch {
      continue
    }
    const ids = windowsOf(r)
    if (ids.length === 0) continue
    const plan = cm.resolvePlan({ windowIds: ids })
    if (plan && plan.source === 'window_shape') decided.set(r.id, { planId: plan.id, source: 'window_shape' })
  }

  // 2 - the nearest shape-resolved run on the same worker. ⭐ This is what carries the codex
  // free/paid split onto the runs either side of it that happened to take no reading of their own.
  const byWorker = new Map<string, Row[]>()
  for (const r of pending) {
    const list = byWorker.get(r.worker_id)
    if (list) list.push(r)
    else byWorker.set(r.worker_id, [r])
  }
  for (const [, list] of byWorker) {
    const anchors = list.filter((r) => decided.get(r.id)?.source === 'window_shape')
    if (anchors.length === 0) continue
    for (const r of list) {
      if (decided.has(r.id)) continue
      let best: Row | null = null
      let bestGap = Infinity
      for (const a of anchors) {
        const gap = Math.abs(a.started_at - r.started_at)
        if (gap < bestGap) {
          bestGap = gap
          best = a
        }
      }
      if (best) decided.set(r.id, { planId: decided.get(best.id)!.planId, source: 'neighbour' })
    }
  }

  // 3 and 4 - the vendor's own string, then the provider's paid default.
  for (const r of pending) {
    if (decided.has(r.id) || !r.cost_model_id) continue
    let cm
    try {
      cm = costModel(r.cost_model_id)
    } catch {
      continue
    }
    const plan = cm.resolvePlan({ subscriptionType: identities.get(r.worker_id) ?? null })
    if (plan) decided.set(r.id, { planId: plan.id, source: plan.source })
  }

  const stmt = conn.prepare('update runs set plan_id = ?, plan_raw = ?, plan_source = ? where id = ?')
  for (const r of pending) {
    const d = decided.get(r.id)
    if (!d) continue
    stmt.run(d.planId, identities.get(r.worker_id) ?? null, d.source, r.id)
  }
  log.info(`${what}: stamped a plan onto ${decided.size} of ${pending.length} run(s)`)
}

/**
 * Migrations are numbered and append-only. Never edit one that has shipped - add the next.
 * Kept in code rather than in .sql files so the bundler has nothing to copy and the daemon has
 * nothing to find at runtime.
 */
const MIGRATIONS: Migration[] = [
  // 1 - the fleet substrate. Workers hold quota; sessions hold context; turns hold the metering.
  `
  create table workers (
    id              text primary key,
    adapter_id      text not null,
    label           text not null,
    isolation_root  text not null,
    enabled         integer not null default 1,
    human_occupied  integer not null default 0,
    max_concurrent  integer not null default 1,
    identity_json   text,
    policy_json     text not null default '{}',
    created_at      integer not null,
    retired_at      integer
  );

  -- Quota is sampled, not computed. Percent is what the vendor reports; tokens are learned from it.
  create table quota_samples (
    id          integer primary key autoincrement,
    worker_id   text not null references workers(id) on delete cascade,
    window_id   text not null,
    label       text not null,
    percent     real not null,
    resets_at   integer,
    source      text not null,
    error       text,
    sampled_at  integer not null
  );
  create index quota_samples_worker_time on quota_samples(worker_id, sampled_at desc);

  create table sessions (
    id                       text primary key,
    worker_id                text not null references workers(id) on delete cascade,
    adapter_id               text not null,
    transport                text not null,
    project_id               text,
    cwd                      text not null,
    model                    text,
    effort                   text,
    state                    text not null,
    pid                      integer,
    transcript_path          text,
    context_tokens           integer,
    -- The cache TTL runs from the request start, not from the response record. cost-model.md §1.
    last_request_started_at  integer,
    cache_expires_at         integer,
    tokens_since_compact     integer not null default 0,
    started_at               integer not null,
    closed_at                integer
  );
  create index sessions_worker on sessions(worker_id, state);

  -- One row per assistant turn. Sums usage.iterations[], never the top-level counts, because a
  -- compaction's own sampling iteration is excluded from those. cost-model.md §6.
  create table turns (
    id                     integer primary key autoincrement,
    session_id             text not null references sessions(id) on delete cascade,
    request_id             text,
    ts                     integer not null,
    request_started_at     integer,
    model                  text,
    effort                 text,
    git_branch             text,
    input_tokens           integer not null default 0,
    output_tokens          integer not null default 0,
    thinking_tokens        integer not null default 0,
    cache_read_tokens      integer not null default 0,
    cache_write_1h_tokens  integer not null default 0,
    cache_write_5m_tokens  integer not null default 0,
    context_tokens         integer,
    tokenizer              text,
    cost_model_id          text
  );
  create unique index turns_session_request on turns(session_id, request_id);

  create table meta (key text primary key, value text not null);
  `,

  // 2 - the task domain. Projects, the DAG, runs, approvals and the resource broker.
  `
  create table projects (
    id            text primary key,
    name          text not null,
    root          text not null unique,
    vcs           text not null,
    config_json   text not null default '{}',
    config_path   text,
    created_at    integer not null,
    archived_at   integer
  );

  create table tasks (
    id                text primary key,
    seq               integer not null unique,
    project_id        text references projects(id) on delete set null,
    title             text not null,
    status            text not null,
    priority          text not null default 'P2',
    created_by_json   text not null,
    parent_task_id    text references tasks(id) on delete set null,
    lineage_depth     integer not null default 0,
    assignee          text,
    assignee_hint     text,
    mandate_json      text not null,
    budget_json       text not null,
    not_before        integer,
    deadline          integer,
    requires_json     text not null default '[]',
    constraints_json  text not null default '{}',
    verification      text not null default 'auto',
    preemptible       integer not null default 1,
    est_tokens        integer,
    cancel_json       text,
    handoff_note      text,
    branch            text,
    deleted_at        integer,
    created_at        integer not null,
    updated_at        integer not null
  );
  create index tasks_status on tasks(status, priority);
  create index tasks_project on tasks(project_id);
  create index tasks_parent on tasks(parent_task_id);

  -- Edges are rows, not a JSON blob, so a cycle check is a query rather than a graph walk in JS.
  create table task_deps (
    task_id     text not null references tasks(id) on delete cascade,
    depends_on  text not null references tasks(id) on delete cascade,
    primary key (task_id, depends_on)
  );

  create table task_messages (
    id        integer primary key autoincrement,
    task_id   text not null references tasks(id) on delete cascade,
    role      text not null,
    text      text not null,
    run_id    text,
    ts        integer not null
  );
  create index task_messages_task on task_messages(task_id, ts);

  -- ⛔ Runs are never deleted with their task. They are the estimator's training data and the record
  -- of real spend, so task_id is nulled on delete rather than cascading.
  create table runs (
    id                 text primary key,
    task_id            text references tasks(id) on delete set null,
    project_id         text,
    session_id         text,
    worker_id          text not null,
    started_at         integer not null,
    ended_at           integer,
    outcome            text,
    quota_unverified   integer not null default 0,
    input_tokens       integer not null default 0,
    output_tokens      integer not null default 0,
    cache_read_tokens  integer not null default 0,
    cache_write_tokens integer not null default 0,
    cost_model_id      text,
    note               text
  );
  create index runs_task on runs(task_id, started_at desc);
  create index runs_session on runs(session_id);

  -- ⚠️ No foreign key on session_id on purpose. An approval can arrive from a session this daemon
  -- has no row for - a restart, a session it did not spawn - and the right answer then is "no
  -- deadline known", not a constraint failure that denies the agent with an opaque database error.
  create table approvals (
    id                text primary key,
    session_id        text not null,
    run_id            text,
    task_id           text,
    project_id        text,
    origin            text not null,
    tool              text not null,
    target            text,
    summary           text not null,
    policy_result     text not null,
    matched_rule      text,
    asked_at          integer not null,
    deadline_at       integer,
    escalate_after_ms integer not null,
    answered_at       integer,
    answer            text,
    answered_by       text,
    escalated_at      integer
  );
  create index approvals_open on approvals(answered_at, asked_at);

  create table approval_rules (
    id          text primary key,
    project_id  text,
    tool        text not null,
    pattern     text not null,
    effect      text not null,
    created_by  text not null,
    created_at  integer not null
  );
  create index approval_rules_lookup on approval_rules(project_id, tool);

  create table resources (
    id           text primary key,
    project_id   text references projects(id) on delete cascade,
    kind         text not null,
    label        text not null,
    capacity     integer not null,
    members_json text not null default '[]',
    meta_json    text not null default '{}'
  );

  create table resource_claims (
    id           text primary key,
    resource_id  text not null references resources(id) on delete cascade,
    member       text,
    holder       text not null,
    amount       integer not null default 1,
    acquired_at  integer not null,
    released_at  integer
  );
  create index resource_claims_open on resource_claims(resource_id, released_at);
  `,

  // 3 - cost intelligence. Live quota signals, the percent-to-token calibration, and a record of
  // every cache-clock decision so "why did it do that" is answerable months later.
  `
  -- ⚠️ Free and live, unlike the config cache: the CLI emits one of these after each turn on the
  -- stream transport. A status and a real reset time, riding a turn already being paid for.
  create table rate_limit_samples (
    id          integer primary key autoincrement,
    worker_id   text not null,
    session_id  text,
    window_id   text not null,
    status      text not null,
    resets_at   integer,
    sampled_at  integer not null
  );
  create index rate_limit_worker on rate_limit_samples(worker_id, sampled_at desc);

  -- Percent is what the vendor reports; every gate needs tokens. Nobody publishes the conversion, so
  -- it is learned per (worker, model, tokenizer) - ⛔ never across tokenizer generations, which are
  -- not comparable. Sampled only while exactly one session was active on the worker.
  create table calibration (
    worker_id          text not null,
    model              text not null,
    tokenizer          text not null,
    tokens_per_percent real not null,
    samples            integer not null default 0,
    updated_at         integer not null,
    primary key (worker_id, model, tokenizer)
  );

  create table clock_events (
    id               integer primary key autoincrement,
    session_id       text not null,
    move             text not null,
    reason           text not null,
    context_tokens   integer,
    expected_idle_ms integer,
    estimated_cost   integer,
    ts               integer not null
  );
  create index clock_events_session on clock_events(session_id, ts desc);

  alter table runs add column objective_json text;
  alter table tasks add column objective_json text;
  `,

  // 4 - the controller. A judgment layer that the free loop reads but never waits on: every consult
  // is a queued question with a deterministic fallback, and every answer lands as ordinary data.
  `
  -- Which workers may be asked for judgment. Quota lives on the worker, so a controller running low
  -- simply stops being chosen - that is leadership delegation, not a special case.
  alter table workers add column role text not null default 'both';

  -- A "plan" task is decomposed rather than dispatched. Its output is draft children, so the most
  -- open-ended thing the controller produces lands in the one status that cannot dispatch.
  alter table tasks add column kind text not null default 'work';

  -- A message answered into a live session has already been paid for; repeating it in the next
  -- prompt would charge for it twice and confuse the agent about what is still outstanding.
  alter table task_messages add column delivered_at integer;

  -- Consults and chats spend quota but are not work: they hold no workspace and take no run.
  alter table sessions add column purpose text not null default 'work';

  -- ⛔ The queue between the free scheduler and the controller. The scheduler enqueues and moves on;
  -- nothing in a tick waits for an answer, and every row here has a deterministic fallback that
  -- fires on a timer whether or not the controller ever replies.
  create table consults (
    id              text primary key,
    kind            text not null,
    subject_id      text,
    status          text not null,          -- pending | answered | fallback | failed
    question        text not null,
    worker_id       text,
    session_id      text,
    answer_json     text,
    outcome         text,                   -- what was actually applied, in one line
    fallback_reason text,
    created_at      integer not null,
    started_at      integer,
    ended_at        integer
  );
  create index consults_pending on consults(status, created_at);
  create index consults_subject on consults(kind, subject_id, created_at desc);

  create table chat_messages (
    id          integer primary key autoincrement,
    thread_id   text not null,
    role        text not null,              -- human | controller | system
    text        text not null,
    session_id  text,
    ts          integer not null
  );
  create index chat_messages_thread on chat_messages(thread_id, ts);
  `,

  // 5 - repair every counter that was billed more than once.
  //
  // ⚠️ A transcript repeats usage records. Measured 2026-08-26 on claude 2.1.223: one 41-turn
  // session's JSONL carried **72 usage records with 41 unique request ids**. `turns` has a unique
  // index on (session_id, request_id) and was always exact; every accumulator reading the same
  // stream was not. On the machine this was found on, one run recorded 3,154,302 cache-read tokens
  // against an actual 1,848,902, its task's budget claimed 3.3M of spend that never happened, and
  // `tokens_since_compact` - which the compaction reserve and the cache clock both read before
  // deciding to spend money - stood at 144,133 against 73,987.
  //
  // `turns` is therefore the source of truth here, and everything else is recomputed from it.
  `
  -- A turn belongs to the most recent run that had started on its session. ⚠️ Not a
  -- started_at..ended_at window: the last turn of a run is routinely written *after* the run is
  -- closed (the transcript is flushed after the process goes), and a strict window drops exactly
  -- the turn that carries the largest context.
  update runs set
    input_tokens = coalesce((
      select sum(t.input_tokens) from turns t
       where t.session_id = runs.session_id and t.ts >= runs.started_at
         and not exists (select 1 from runs r2 where r2.session_id = t.session_id
                          and r2.started_at > runs.started_at and r2.started_at <= t.ts)), 0),
    output_tokens = coalesce((
      select sum(t.output_tokens) from turns t
       where t.session_id = runs.session_id and t.ts >= runs.started_at
         and not exists (select 1 from runs r2 where r2.session_id = t.session_id
                          and r2.started_at > runs.started_at and r2.started_at <= t.ts)), 0),
    cache_read_tokens = coalesce((
      select sum(t.cache_read_tokens) from turns t
       where t.session_id = runs.session_id and t.ts >= runs.started_at
         and not exists (select 1 from runs r2 where r2.session_id = t.session_id
                          and r2.started_at > runs.started_at and r2.started_at <= t.ts)), 0),
    cache_write_tokens = coalesce((
      select sum(t.cache_write_1h_tokens + t.cache_write_5m_tokens) from turns t
       where t.session_id = runs.session_id and t.ts >= runs.started_at
         and not exists (select 1 from runs r2 where r2.session_id = t.session_id
                          and r2.started_at > runs.started_at and r2.started_at <= t.ts)), 0)
  where exists (select 1 from turns t where t.session_id = runs.session_id);

  -- Budgets follow the runs, so this has to come second.
  update tasks set budget_json = json_set(budget_json, '$.spentTokens', coalesce((
    select sum(r.input_tokens + r.output_tokens + r.cache_read_tokens + r.cache_write_tokens)
      from runs r where r.task_id = tasks.id), 0))
  where exists (select 1 from runs r where r.task_id = tasks.id);

  -- ⚠️ Recomputed from every turn on the session, which is exact for a session that has never
  -- compacted and too high for one that has - no compaction timestamp is stored, only a reset to
  -- zero. Too high is the safe direction: it compacts earlier than needed, where too low strands
  -- context at a window boundary, and that is the loss this whole cost model exists to prevent.
  update sessions set tokens_since_compact = coalesce((
    select sum(t.input_tokens + t.output_tokens + t.cache_write_1h_tokens + t.cache_write_5m_tokens)
      from turns t where t.session_id = sessions.id), 0)
  where exists (select 1 from turns t where t.session_id = sessions.id);
  `,

  // 6 - stop the fleet strip stacking a fresh copy of every quota window every five minutes, and
  // give a worker somewhere to record that work does not survive on it.
  //
  // ⚠️ `sampled_at` is **the vendor's fetch time, not ours** - `cachedUsageUtilization.fetchedAtMs`,
  // which is exactly right for staleness and exactly wrong as an insert key. Re-reading a cache the
  // CLI has not refreshed produces a row identical to the last one, and `lastQuota` selects *every*
  // row at `max(sampled_at)` - so a worker whose cache had not moved showed `session` and `weekly`
  // twice after ten minutes and three times after fifteen. Measured on this machine 2026-08-27:
  // ClaudeSecond, session 6% / weekly 0%, rendered three times over.
  //
  // A reading is identified by (worker, window, when the vendor fetched it), so that is the key.
  `
  delete from quota_samples where id not in (
    select max(id) from quota_samples group by worker_id, window_id, sampled_at
  );
  create unique index quota_samples_reading
    on quota_samples(worker_id, window_id, sampled_at);

  -- ⛔ Separate from identity_json on purpose. Identity is what the vendor's auth status says; this
  -- is what a dispatch proved. An account can answer the first perfectly and still fail every run.
  alter table workers add column health_json text;

  -- Why a ready task is not moving. Written only when it changes; cleared when the task moves.
  alter table tasks add column hold_reason text;
  `,

  // 7 - a run's cost needs a baseline, so a run gets one either side.
  //
  // ⛔ A single reading is not a measurement. A run that reports "this account is at 41% of its
  // window" says nothing about what the run spent, and 41% was the only thing this app could show -
  // which made the honest question "how much did that task cost me against my subscription?"
  // unanswerable from the UI. The scheduler now refreshes a stale reading *before* dispatching (one
  // tick of patience, no tokens) and takes another once the run has ended and nothing is waiting.
  //
  // ⚠️ Kept separate from the token columns rather than reconciled with them. The token counts are
  // exact assistant-turn metering; quota measures everything the account spent, classifier and title
  // generation included. The gap between the two is the measurement, so merging them destroys it.
  `
  alter table runs add column quota_before_json text;
  alter table runs add column quota_after_json text;
  `,

  // 8 - a cache-clock move is a request, not an outcome, and until this it was recorded as though
  // it were both.
  //
  // ⛔ The bug this closes, measured on this machine 2026-08-26: session c17ce7 sat at 68001 context
  // tokens and the clock sent it `/compact` on **every 10s tick for as long as it was watched** -
  // thirteen identical rows in two minutes, same session, same reason, same 35k estimate. Nothing
  // was wrong with the decision; what was missing was any memory that it had already been made.
  // `decide()` is a pure function of the session row, compaction takes ~2 minutes (measured 139k ·
  // 116k · 161k ms), and nothing in the session row changes in the meantime - so the same inputs
  // produced the same move twelve more times before the first one could possibly have landed.
  //
  // ⚠️ Worse than the noise: each repeat is a real user message pushed into a live session. A
  // *free* decision loop was writing a **billable** turn every ten seconds, which is precisely the
  // "a loop running every 10 seconds for weeks must not bill anything" invariant in AGENTS.md,
  // violated by the one component whose entire purpose is to not waste tokens.
  //
  // So a move is now written down when it is *issued*, with the evidence that would prove it
  // landed, and the clock declines to re-issue until it has settled. `clock_move_context` is
  // `tokens_since_compact` at the moment of the request: compaction resets that to zero, so a drop
  // is proof, whereas "a turn happened" is not - an agent replying "I don't understand /compact" is
  // also a turn.
  `
  alter table sessions add column clock_move text;
  alter table sessions add column clock_move_at integer;
  alter table sessions add column clock_move_attempts integer not null default 0;
  alter table sessions add column clock_move_context integer;

  -- ⛔ Global, deliberately, and there is exactly one of them. Per-worker or per-project compaction
  -- switches would be four places to look when a session is not compacting; the operator asked for
  -- one switch, and one switch is also the only kind whose state can be shown honestly in a header.
  -- Values are JSON so a boolean today does not need a migration to become a shape tomorrow.
  create table if not exists settings (
    key        text primary key,
    value      text not null,
    updated_at integer not null
  );
  `,

  // 9 - one answer to "what happens when the work is finished", instead of three halves of one.
  //
  // ⛔ The question was split across `project.landing.strategy` (project only), `tasks.verification`
  // (task only, and named after a different idea), and nothing at the fleet level - so "why did this
  // not land?" needed two fields checked in two files, and neither could be changed while a task was
  // running. Measured 2026-08-28: t5 finished, left two files uncommitted, was refused by
  // `canLand`, rested at `awaiting_human`, and the commit that eventually appeared on its branch
  // (ea05929) was never landed by anything and went unnoticed for a day.
  //
  // ⚠️ `verification` is migrated, not dropped. `required` meant "a person signs this off", which is
  // exactly `await-human`, and the column stays so a database written by an older build still
  // parses. Nothing writes it after this.
  `
  alter table tasks add column finish_policy text not null default 'inherit';

  update tasks set finish_policy = 'await-human' where verification = 'required';

  -- ⛔ One ask, ever. The finish path sends the agent an instruction - commit your work, or run this
  -- project's finish policy - and then waits for it to report completion again. Between those two
  -- moments the task is still running and still completing, which is exactly the state that decides
  -- to send the instruction. Without this the tool would re-send it on every completion, which is
  -- the preemption loop of 2026-08-28 in a different costume: 13 identical wrap-up prompts into a
  -- session that had already done the thing, each of them a billed turn.
  alter table tasks add column finish_asked_at integer;

  -- ⚠️ Only the dismissals are stored. A loose end itself is a fact about a repository right now -
  -- the branch got landed by hand, the stash got popped - and a cached copy would be stale within
  -- minutes and need its own reconciliation. "I know, leave me alone" is the one part git cannot
  -- tell us, so it is the only part written down.
  create table loose_end_dismissals (
    id           text primary key,
    dismissed_at integer not null
  );
  `,

  // 10 - the vendor's own name for the conversation, so a session can be started again holding it.
  //
  // ⛔ Measured on this install 2026-08-28: across the nine (task, adapter) pairs that have ever
  // run, distinct sessions equalled runs in every one - t8 alone burned four Antigravity
  // conversations on four turns of the same task. `warmSessionFor` has never once matched, because
  // `completeTask` closes the session a second after the turn ends and the next reply spawns cold.
  // The context was not being reused; it was being rebuilt from nothing every time, at 2.0·C.
  //
  // ⚠️ Distinct from `sessions.id` on purpose. Claude Code takes an id we mint, so the two agree;
  // Antigravity names its own conversation and reports it on the `init` record, so for that adapter
  // this is the only handle the CLI would recognise. Null until a session says what it is.
  `
  alter table sessions add column vendor_session_id text;
  `,

  // 11 - who a conversation belongs to, and whether a run had to build its context or inherited it.
  //
  // ⛔ `sessions.project_id` has existed since M2 and nothing ever wrote it. Measured 2026-08-28:
  // twenty work sessions in this install, **zero** with a project. So the only route from a
  // conversation to a project was through its runs, and a session that had not run yet had none -
  // which is no basis for grouping conversations by project, or for the residency work that follows.
  // The backfill reads the runs, which is where the answer has been hiding.
  //
  // ⚠️ `started_warm` is not bookkeeping. A run that inherited a live conversation costs a fraction
  // of the same run built from nothing - measured the same day, 41,542 cache-creation tokens against
  // 65 - and `estimateTask` averages every run of a kind together. Feeding both into one mean makes
  // the estimate meaningless in both directions, and the runaway watchdog fires at 3x that mean.
  // ⛔ Null for every run that predates this, which is honest: nothing recorded it at the time, and
  // defaulting them to 0 would assert a measurement nobody made.
  `
  update sessions
     set project_id = (
       select r.project_id from runs r
        where r.session_id = sessions.id and r.project_id is not null
        order by r.started_at limit 1
     )
   where project_id is null;

  alter table runs add column started_warm integer;
  `,

  // 12 - which branch the tree a conversation lives in is actually on.
  //
  // ⛔ A session outlives the task that opened it now, and the next task to borrow it wants a
  // different branch. Something has to know what the worktree is currently checked out to, because
  // the answer decides whether a switch is needed and - when the borrower is done - what to switch
  // *back* to. Reading it from git each time would answer a different question: git says what the
  // tree is on, not what the conversation believes it is on, and the gap between those two is
  // exactly the stale-context hazard the switch notice exists to warn about.
  //
  // ⚠️ Null for a session with no branch at all - a `vcs: none` project, a consult, a chat.
  `
  alter table sessions add column current_branch text;
  `,

  // 13 - may this task borrow a conversation somebody else has been having?
  //
  // ⛔ `inherit` for every existing task, and `off` at the fleet, so a database written before this
  // migration behaves afterwards exactly as it did before. Sharing changes who can see whose work;
  // switching that on for every project in an install by upgrading it would be a change nobody asked
  // for, made everywhere at once.
  `
  alter table tasks add column session_sharing text not null default 'inherit';
  `,

  // 14 - where the trunk's landing target stood when this run was dispatched.
  //
  // ⛔ Recorded per run rather than held in memory, because the check it feeds has to survive a
  // daemon restart: a run can outlive the process that started it, and a tripwire that forgets on
  // restart is one that is absent exactly when something went wrong unattended.
  //
  // ⚠️ Null for every run written before this, and null is not "the trunk did not move" - it is "no
  // reading was taken". The comparison declines rather than guessing.
  `
  alter table runs add column trunk_sha_before text;
  `,

  // 15 - the model and effort this account reaches for when nothing more specific says otherwise.
  //
  // ⛔ On the **worker**, not the project or the fleet. A model id belongs to one CLI - `opus` means
  // nothing to Antigravity and `gemini-3.1-pro-high` means nothing to Claude Code - so a default
  // held anywhere that can route to more than one adapter is a value that is invalid most of the
  // time. The worker is the narrowest place that always knows which CLI it is.
  //
  // ⚠️ Null means "whatever the CLI does by itself", which is what every install did before this and
  // what every worker keeps doing after it. Null is not a missing default; it is the CLI's own.
  `
  alter table workers add column default_model text;
  alter table workers add column default_effort text;
  `,

  // 16 - default models per quota pool on multi-pool workers.
  //
  // Enables automatic budget-aware balance scheduling across pools (e.g. Gemini vs Claude/GPT on
  // Antigravity).
  `
  alter table workers add column default_models_json text;
  `,

  // 17 - the order a person put the fleet in.
  //
  // ⛔ A stored position, not a sort key derived from anything the daemon computes. Every ordering
  // the fleet strip could derive for itself - by quota, by busyness, by label - reorders the cards
  // underneath the operator while they are reading them, and the strip is a thing people learn the
  // shape of. The one ordering that stays still is the one somebody chose.
  //
  // ⚠️ Backfilled from `created_at` so an existing install opens looking exactly as it did: the
  // rank of each row in the order `listWorkers` already returned. Retired workers are ranked too,
  // so un-retiring one does not drop it at position zero.
  `
  alter table workers add column sort_order integer not null default 0;
  update workers set sort_order = (
    select count(*) from workers other
    where other.created_at < workers.created_at
       or (other.created_at = workers.created_at and other.id < workers.id)
  );
  `,

  // 18 - the exact prompt sent to the agent CLI for this run.
  //
  // Records what the CLI was actually told - including prepended handoff notes from previous
  // sessions, branch switch notices, and completion instructions (e.g. MCP task_complete vs commit).
  // Null for runs predating this column.
  `
  alter table runs add column prompt text;
  `,

  // 19 - the agent was asked to resolve a rebase conflict.
  //
  // ⛔ A **second** guard, not a reuse of the first, and they have to stay independent.
  // 'finish_asked_at' means *we asked this agent to commit its work*; this means *we asked it to
  // resolve a rebase conflict*. Different questions, asked at different moments. Sharing one column
  // would silently deny a conflict ask to any task that had already been asked to commit - it would
  // arrive at 'awaiting_human' carrying a conflict nobody ever asked it to fix. One ask each, then
  // a person.
  //
  // ⚠️ Null for every existing task, which is correct: none of them was ever asked.
  `
  alter table tasks add column conflict_asked_at integer;
  `,

  // 20 - a question a person has to answer, which is not an approval and not a task.
  //
  // ⛔ **Not a widening of `approvals`.** An approval's answer set is closed at allow/deny, its
  // answer can be remembered as a project rule, and deny wins by default. Every one of those is
  // wrong for "OAuth, session cookies, or magic link?": the answer set is written by whoever asks,
  // it can never be a rule, and a default of "no" is not an answer at all. Measured 2026-08-30
  // (R14.a): the vendor hands us `questions[]` with labels and per-option prose, and the old path
  // flattened all of it to three buttons.
  //
  // ⚠️ `answered_at` stays null across a park, on purpose. D1: when nobody answers before the
  // session's cache expires the session dies and the task rests at 'awaiting_human', but the
  // question is still open and still answerable an hour later. `parked_at` records that the thing
  // that was going to consume the answer has gone; it does not close the row.
  //
  // ⚠️ No foreign key on session_id, for the same reason as approvals: a question can outlive the
  // session that asked it, and that is the normal case rather than the error case.
  `
  create table questions (
    id           text primary key,
    session_id   text not null,
    run_id       text,
    task_id      text,
    project_id   text,
    origin       text not null,
    kind         text not null,
    question     text not null,
    header       text,
    options_json text,
    asked_at     integer not null,
    deadline_at  integer,
    answered_at  integer,
    answer_json  text,
    answered_by  text,
    parked_at    integer
  );
  create index questions_open on questions(answered_at, asked_at);
  create index questions_task on questions(task_id, asked_at desc);
  `,

  // 21 - how far a dispatched agent is expected to get before it stops.
  //
  // ⛔ Not a permission setting. `autonomous` (the default, and what every existing task gets)
  // means *finish the task*, and such an agent still stops to ask when a decision changes what it
  // builds. `checkpointed` means *report at each phase boundary and wait* - a different contract,
  // chosen for work worth steering, and the reason the column exists rather than being assumed.
  //
  // ⚠️ `inherit` is a real value, not a blank: a task left on it follows its project as the
  // project changes, and one set explicitly to the same value does not.
  `
  alter table tasks add column completion_mode text not null default 'inherit';
  `,

  // 22 - the arithmetic behind a routing question, kept out of the question itself.
  //
  // ⛔ The score legend and each candidate's term-by-term derivation are *debugging evidence*, not
  // instructions: a person reading a judgment call afterwards needs them to see why the numbers
  // landed where they did, and the controller needs only the totals to pick an id. They used to be
  // pasted into `question`, which billed every routing consult for them. Same lines, same
  // arithmetic, stored beside the question instead of inside it.
  //
  // ⚠️ Nullable, and null on every row written before this: consults that have no arithmetic behind
  // them (decompose, triage, gate) never set it.
  `
  alter table consults add column detail text;
  `,

  // 23 - which agent and which model actually spent a run's tokens.
  //
  // ⛔ Measured on this install 2026-08-30, 73 completed runs: the median run on
  // `antigravity-cli/gemini-3.7-flash-medium` totalled 12,477,352 tokens against 153,091 on
  // `claude-code/claude-sonnet-5` — **81x**, and 93x after pricing. One median across all of them,
  // which is what `estimateTask` computed until now, is a central tendency of nothing: it called
  // every agy run a runaway before it had done anything unusual and under-estimated every one of
  // them for the parent-budget gate. The estimator cannot condition on a key it cannot read.
  //
  // ⛔ Denormalised out of `sessions` on purpose, and this is the whole reason the columns exist.
  // Runs are never deleted, sessions are closed and rewritten constantly, and 17 of the 52
  // Antigravity runs on this install had already lost their model that way. The record of what a run
  // cost must not depend on the conversation still being there.
  //
  // ⚠️ `model` stays null on runs whose session never learned one. Antigravity names its own model
  // on the transcript's first usage record, so a run that died before saying anything has no answer
  // — and null is that answer. `estimateTask` falls back to the adapter-only key for those.
  `
  alter table runs add column adapter_id text;
  alter table runs add column model text;

  update runs
     set adapter_id = (select s.adapter_id from sessions s where s.id = runs.session_id),
         model      = (select s.model      from sessions s where s.id = runs.session_id)
   where session_id is not null;

  update runs
     set adapter_id = (select w.adapter_id from workers w where w.id = runs.worker_id)
   where adapter_id is null;

  create index runs_key on runs(adapter_id, model, outcome, started_at desc);
  `,

  // 24 - a compaction, as an event with a before and an after.
  //
  // ⛔ **Because "did it compact?" had no answer.** The clock sent `/compact` down a session's input
  // and wrote one line to a log file; the boundary record reset `tokens_since_compact` to 0, and
  // that was the entire trace. Nothing the operator can see ever said a compaction was asked for,
  // landed, or was ignored. Measured 2026-08-31: `autoCompact` was switched on at 07:48Z, and by
  // 23:30Z `clock_events` still held nothing newer than 2026-08-27 - so the honest answer to "is it
  // working?" was that nobody could tell, which is the same shape of defect as a number with no
  // provenance.
  //
  // ⚠️ `post_tokens` is null until a turn measures it, and stays null if none ever does. The
  // boundary record carries `preTokens` and no counterpart, so the compacted size is genuinely
  // unknown until the next turn reports a context. A "post" computed by subtracting an estimate
  // would be the one number on this row that nobody measured.
  //
  // ⚠️ `task_id` is copied rather than reached through the session: a session outlives the run that
  // borrowed it, and a shared session serves more than one task.
  `
  create table compactions (
    id          integer primary key autoincrement,
    session_id  text not null,
    task_id     text,
    trigger     text not null,
    reason      text,
    pre_tokens  integer,
    post_tokens integer,
    duration_ms integer,
    asked_at    integer,
    landed_at   integer,
    ts          integer not null
  );
  create index compactions_task on compactions(task_id, ts desc);
  create index compactions_session on compactions(session_id, ts desc);
  `,

  // 25 - the two clocks a held task never had: when it could next move, and until when a person
  // said to go anyway.
  //
  // ⛔ **`hold_until` exists because `hold_reason` is prose.** The scheduler already knew the answer
  // and threw it away: t71, 2026-09-01T00:31Z, was held with *"ClaudeThird at 92% of its Claude 5h
  // window"* against a reading whose `resets_at` was 2h29m out. Nothing downstream could read that
  // sentence, so `expectedIdleMs` counted the task as `ready now` and told every live session in the
  // fleet that work was imminent - which is exactly the input that suppresses moves 2, 3 and 4 of
  // the cache clock. A queue that cannot move for two and a half hours was being priced as a queue
  // about to move. ⚠️ Descriptive only, like `hold_reason` beside it: nothing gates on it, and it is
  // deliberately **not** `not_before`, because `admit()` reads that field and would flip a held
  // `ready` task to `scheduled` - a status change nobody asked for as a side effect of an
  // explanation.
  //
  // ⛔ **`quota_override_until` is the operator overruling a percentage, and only a percentage.**
  // `QUOTA_HIGH_WATER` is a cliff at 92% with nothing on the far side of it: a pinned task whose one
  // account is at 92% waits for the window with no way to say *"92% is plenty for this"*. A person
  // can see what the fleet cannot - that the remaining 8% is more than the task needs - and until
  // now had no way to say so. ⚠️ A wall-clock deadline, not a flag: it is written from the reset of
  // the very window it overrules, so it expires with that window whether or not anything ran. A
  // permission that outlives its reason is one nobody remembers granting.
  `
  alter table tasks add column hold_until integer;
  alter table tasks add column quota_override_until integer;
  `,

  // 26 - ⛔ **Which pool a window belongs to, kept.** The whole per-pool gate rests on
  // `QuotaWindow.group` — Antigravity meters Gemini apart from Claude/GPT, and `sessionWindowFor`
  // finds a task's own window by asking which group it is in. That field was parsed, carried
  // through the adapter, used once, and then **dropped on the way into this table**, so every
  // reader that goes through the store (which is every gate: `chooseTarget`, the mid-run watchdog,
  // the resume check) saw windows with no group and silently fell back to the *busiest* pool.
  //
  // ⚠️ The effect was a refusal with no cause, and an invisible one: a Gemini task held out because
  // the Claude/GPT window was nearly spent, on pools that do not share. The pool logic was measured
  // against in-memory windows on 2026-08-27 and has been inert against stored ones ever since.
  //
  // ⛔ Nullable, and null keeps its meaning: a single-pool provider's window has no group and must
  // not acquire one.
  `
  alter table quota_samples add column window_group text;
  `,

  // 27 - repair the sessions that were blamed for their own shutdown.
  //
  // ⛔ **`state` was recording an exit code, not an outcome.** `handleExit` marked a session `failed`
  // whenever the process exited non-zero, and killing a process *always* does — so winding a task
  // down, reclaiming its worktree, or the cache clock closing a cold conversation each recorded a
  // failure. Beside it, `reconcileOrphans` marked every still-open row `failed` at startup, and the
  // daemon restarts for reasons the agent has no part in. Measured 2026-08-31 on the author's
  // install: **81 runs with `outcome: 'completed'` sat inside sessions marked `failed`**, against 7
  // whose run had genuinely failed. The Conversations page was a wall of red describing work that
  // had succeeded.
  //
  // ⛔ The runs are the evidence, so the runs decide, and **only where there is evidence**. A session
  // every one of whose runs ended `completed`, `blocked`, `cancelled` or `preempted` was not a
  // process that died on its own; it was one that was asked to stop, which is `closed`. `failed`
  // stays wherever a run actually failed, and `closed`, `live`, `idle` and `starting` rows are not
  // touched at all.
  //
  // ⛔ A session that served **no** run is left exactly as it is. That is every `consult`, `login`
  // and `probe` row, and a dispatch that died before its first turn — there is nothing to read a
  // verdict off, and rewriting those would be inventing one. On the install this was measured
  // against, all 75 wrong work rows have runs, so the conservative rule loses nothing.
  //
  // ⚠️ This rewrites recorded history, which is not a thing to do lightly. It is done because the
  // old value was not a record of anything — it was a restatement of `kill()`'s exit status under a
  // column name that claimed to be a verdict, and leaving 75 wrong rows in place would have meant
  // the repaired UI still looked broken for months.
  `
  update sessions
     set state = 'closed'
   where state = 'failed'
     and exists (select 1 from runs r where r.session_id = sessions.id)
     and not exists (
           select 1 from runs r
            where r.session_id = sessions.id and r.outcome = 'failed'
         );
  `,

  // 28 - the two indexes active time needs, and neither table had one.
  //
  // ⛔ **`questions` and `approvals` are now read by run, and were only ever indexed by task and by
  // openness.** `activetime.ts` asks "what was waiting on a person during these runs" on the path
  // that renders the task ledger, which re-renders on every daemon event — without these, every one
  // of those is a full scan of two tables that are append-only and never pruned. The cost is
  // invisible on this install's 54 tasks and is exactly the kind that is discovered a year later.
  //
  // ⚠️ `runs(task_id, started_at desc)` already exists (`runs_task`), so the other half of the same
  // query was fine. These are the two that were missing.
  `
  create index if not exists questions_run on questions(run_id);
  create index if not exists approvals_run on approvals(run_id);
  `,

  // 29 - a one-line label for a task whose title is a paragraph.
  //
  // ⛔ **A new column rather than a rewrite of `title`, and that is the whole design.** `title` is
  // what `promptFor()` sends to the agent, verbatim, and the task form files an entire textarea into
  // it - so summarising in place would silently shorten the instruction the fleet is working from.
  // This column is written by the controller and read by nothing but the UI, which renders
  // `title_summary` where there is one and `title` where there is not.
  //
  // ⚠️ Nullable, with no default and no backfill. A task that has never been summarised is not a
  // broken row, it is an unsummarised one, and the renderer already has the right thing to show for
  // it - the prompt itself.
  (conn) => {
    if (!hasColumn(conn, 'tasks', 'title_summary')) {
      conn.exec('alter table tasks add column title_summary text;')
    }
  },

  // 30 - default models per pool for Antigravity workers (Gemini: gemini-3.7-flash-medium, Claude/GPT: claude-sonnet-4-6).
  //
  // Automatically enables budget-aware pool balancing across Gemini and Claude/GPT out of the box.
  `
  update workers
     set default_models_json = '{"gemini":"gemini-3.7-flash-medium","claude":"claude-sonnet-4-6"}'
   where adapter_id = 'antigravity-cli'
     and (default_models_json is null or default_models_json = '{}');
  `,

  // 31 - an image pasted onto a message, as a row of its own.
  //
  // ⛔ **Metadata here, bytes on disk.** A pasted screenshot is 1-3 MB and this database is opened
  // by the daemon on every tick; a blob column would bloat the WAL for data that is only ever read
  // whole, by path, and mostly by a CLI rather than by us. `file` is absolute, under
  // `<dataDir>/attachments/`, and is the same path that travels in the prompt text.
  //
  // ⚠️ `message_id` and `task_id` are nullable because an attachment exists *before* the message
  // that carries it does - it is uploaded while somebody is still typing. An unbound row whose
  // form was abandoned is what `prunePending` collects; without the nullable columns the upload
  // would have to invent a message to hang off.
  //
  // ⚠️ `kind` is a column rather than an assumption, so that audio is a value and not a migration.
  //
  // ⛔ `if not exists`, like migration 28 and for the same reason: `versionBefore` lets a test
  // rewind `user_version` and reopen, which replays every migration after the one it wanted — so
  // any migration added later has to survive being run twice. Without it, adding this one broke
  // seven assertions in `sessionstate.test.ts` about a repair three migrations earlier.
  `
  create table if not exists attachments (
    id         text primary key,
    message_id integer references task_messages(id) on delete cascade,
    task_id    text    references tasks(id) on delete cascade,
    kind       text not null,
    media_type text not null,
    file       text not null,
    bytes      integer not null,
    width      integer,
    height     integer,
    created_at integer not null
  );
  create index if not exists attachments_message on attachments(message_id);
  create index if not exists attachments_task on attachments(task_id);
  `,

  // 32 - per-task override of the fleet's automatic-compaction switch.
  //
  // ⛔ **`'inherit'` is the default and is a real value, not a blank.** A task on it follows
  // Settings > Global as that switch changes; a task set explicitly to the same value does not.
  // Backfilling every existing row to `on` or `off` would have frozen the whole board against
  // whatever the switch happened to say on the day of the upgrade.
  //
  // ⚠️ Guarded by `hasColumn` rather than written as a bare `alter table`, like migrations 28 and
  // 31: `versionBefore` lets a test rewind `user_version` and reopen, which replays every migration
  // after the one it wanted, so anything added later has to survive being run twice.
  (conn) => {
    if (!hasColumn(conn, 'tasks', 'auto_compact')) {
      conn.exec("alter table tasks add column auto_compact text not null default 'inherit';")
    }
  },

  // 33 - deduplicate replayed compactions in recorded history.
  //
  // ⛔ **A resumed session re-tailed its transcript from offset 0**, and every `compact_boundary`
  // line written by earlier runs was re-emitted to `noteCompactionLanded`. Without deduplication,
  // each resume created a duplicate row in `compactions` with trigger='auto' and posted a duplicate
  // system message ("Compacted from ... The CLI did this on its own...").
  //
  // This cleans up duplicate landed compaction records for the same session at the same timestamp.
  `
  delete from compactions
   where id not in (
     select min(id) from compactions
      group by session_id, landed_at, coalesce(duration_ms, -1), coalesce(pre_tokens, -1)
   )
   and landed_at is not null;
  `,

  // 34 - Claude Code's `<synthetic>` entries are JSONL bookkeeping, not assistant turns.
  //
  // They carry zero-token `usage` objects, which made older builds store the marker as a session's
  // observed model (and sometimes its effort). Clear that false observation so the Tasks UI falls
  // back to the requested model until a real transcript turn arrives. Safe to replay: updating an
  // already-null value changes nothing.
  `
  update sessions
     set model = null,
         effort = null
   where model = '<synthetic>';

  update turns
     set model = null,
         effort = null,
         tokenizer = null
   where model = '<synthetic>';
  `,

  // 35 - one automatic resolve-and-retry per task.
  //
  // ⛔ A landing failure is often actionable, but retries spend a real agent turn. Persist the ask
  // before re-queueing so a second failure reaches a person instead of recreating the same run forever.
  (conn) => {
    if (!hasColumn(conn, 'tasks', 'resolve_retry_asked_at')) {
      conn.exec('alter table tasks add column resolve_retry_asked_at integer;')
    }
  },

  // 36 - which subscription each run was billed against, so a run can be priced in money.
  //
  // ⛔ **Three columns rather than one JSON blob.** `plan_id` is grouped by, `plan_raw` keeps the
  // vendor's own string unparsed so a future catalogue entry can be matched against history that
  // was written before it existed, and `plan_source` is the *basis* every cost belief in this repo
  // has to carry (AGENTS.md).
  //
  // ⛔ **The plan is stamped, the price is not.** A run's dollars change the moment a *later*
  // overlapping run is discovered, so money is derived on read (daemon/price.ts). What a run was
  // *billed against* does not change, and is the one part worth freezing.
  //
  // The backfill, in priority order — see costmodel.ts `resolvePlan`:
  //
  //   1. the run's own window **shape**, through a catalogue entry's `detect`. ⭐ This is what
  //      splits Codex's free era from its paid one exactly: measured 2026-09-02, every codex run up
  //      to 2026-09-01 21:28Z carried a single `30d` window and every one after carried `5h` + `7d`.
  //   2. the nearest shape-resolved run on the same worker (`neighbour`), which carries that split
  //      across the runs either side that happened to take no reading.
  //   3. the worker's own `identity_json.subscriptionType` (`identity`).
  //   4. the provider's `default_plan` (`default`). ⚠️ Always a paid plan. Guessing *free* would
  //      silently print `n/a` over real money, and this fleet's operator asked for the opposite.
  //
  // ⚠️ Guarded by `hasColumn` and scoped to `plan_id is null`, like migrations 28/31/32: a test can
  // rewind `user_version` and reopen, which replays this, and a second pass must change nothing.
  (conn) => {
    // ⚠️ A string rather than a comment, and one that is actually used. `versionBefore` finds a
    // migration by its own source text, and the bundler strips comments out of a function body —
    // so a function migration that names itself in a comment is a migration no test can rewind to.
    const what = 'which subscription each run was billed against'
    if (!hasColumn(conn, 'runs', 'plan_id')) {
      conn.exec('alter table runs add column plan_id text;')
    }
    if (!hasColumn(conn, 'runs', 'plan_raw')) {
      conn.exec('alter table runs add column plan_raw text;')
    }
    if (!hasColumn(conn, 'runs', 'plan_source')) {
      conn.exec('alter table runs add column plan_source text;')
    }
    backfillRunPlans(conn, what)
  },

  // 37 - remove t163's malformed Antigravity quota read from pricing history.
  //
  // `Quota ava…` was a clipped screen rendering, not the complete `Quota available` value. The
  // permissive parser stored the resulting false 0% Gemini windows at this exact instant, then the
  // price timeline treated the next honest reading as a large spend. The run snapshot is a second
  // input to that same timeline, so clearing only the sample would leave the false delta intact.
  // Every predicate is deliberately exact: this is a repair of observed data, not a heuristic that
  // gets to alter another account's zero reading. Both statements are replay-safe.
  (conn) => {
    const what = 'remove t163 malformed Antigravity quota reading'
    const runId = 'cf22425a-d555-4756-9993-2cd0e5954420'
    const workerId = 'f6ba9f23-3cb1-4c14-a439-5c84ba987be9'
    const sampledAt = 1_788_459_715_254
    conn
      .prepare(
        `update runs set quota_before_json = null
          where id = ? and quota_before_json like ?`
      )
      .run(runId, `%${sampledAt}%`)
    conn
      .prepare(
        `delete from quota_samples
          where worker_id = ? and sampled_at = ?
            and (window_id = '5h:gemini' and label = 'Gemini 5h' and percent = 0
              or window_id = 'weekly:gemini' and label = 'Gemini 7d' and percent = 0
              or window_id = '5h' and label = 'Claude/GPT 5h' and percent = 68.53
              or window_id = 'weekly:claude-and-gpt' and label = 'Claude/GPT 7d' and percent = 100)`
      )
      .run(workerId, sampledAt)
    // Keep the marker in a value that executes: `versionBefore` finds function migrations by their
    // source, and a comment-only name can disappear from a bundled build.
    void what
  },

  // 38 - finish t163's repair after migration 37 named the wrong worker.
  //
  // Migration 37 used an invented UUID in both its SQL and its fixture, so it passed while changing
  // no row in the live database. Keep that migration immutable and repair the observed worker here
  // with the same exact predicates. Databases already at v37 finally lose both inputs that
  // manufactured the price jump; databases without the observed bad reading remain unchanged.
  (conn) => {
    const what = 'finish t163 malformed Antigravity quota repair'
    const runId = 'cf22425a-d555-4756-9993-2cd0e5954420'
    const workerId = 'f6ba9f23-5a03-4d47-a197-4e12ae9963c3'
    const sampledAt = 1_788_459_715_254
    conn
      .prepare(
        `update runs set quota_before_json = null
          where id = ? and worker_id = ? and quota_before_json like ?`
      )
      .run(runId, workerId, `%${sampledAt}%`)
    conn
      .prepare(
        `delete from quota_samples
          where worker_id = ? and sampled_at = ?
            and (window_id = '5h:gemini' and label = 'Gemini 5h' and percent = 0
              or window_id = 'weekly:gemini' and label = 'Gemini 7d' and percent = 0
              or window_id = '5h' and label = 'Claude/GPT 5h' and percent = 68.53
              or window_id = 'weekly:claude-and-gpt' and label = 'Claude/GPT 7d' and percent = 100)`
      )
      .run(workerId, sampledAt)
    void what
  },

  // 39 - peer quality review: a run has a kind, a landed task remembers its commit range, and a
  // grade has somewhere to live.
  //
  // ⛔ **`landed_base_sha` / `landed_head_sha` are the urgent half**, and they are here for a reason
  // that expires: `mergeLocal` fast-forwards the trunk and then deletes the branch, and nothing ever
  // recorded which commits the task produced. `LandingResult.commit` was logged and thrown away and
  // the base was never captured at all, so **every task that lands without these columns is
  // permanently unreviewable** — its commits are in the trunk's history with nothing identifying
  // them. ⚠️ No backfill is possible; `runs.trunk_sha_before` is read at dispatch, *before* the
  // rebase, so it is not a parent of the landed commits and guessing from it would produce a review
  // of the wrong diff. See `review.ts`'s resolution ladder, which refuses rather than guesses.
  //
  // ⛔ **`runs.kind`, and every reader of `runs` had to be visited.** A review is a `runs` row so
  // that `creditTurn` meters it and the thread's timeline numbers it — both already exist and a
  // parallel table would need a second copy of each. The cost is that 25 `from runs` references
  // across seven files meant *work* and now have to say so; the ones where a review would corrupt a
  // number (the estimator's training data, the task's "what ran on it", `activeMs`) carry
  // `kind = 'work'` and are covered by their own tests.
  //
  // ⚠️ Guarded by `hasColumn` / `if not exists` like migrations 28, 31 and 32: `versionBefore` lets
  // a test rewind `user_version` and reopen, replaying every migration after the one it wanted, so
  // anything added here has to survive being run twice.
  (conn) => {
    const what = 'peer quality review tables'
    if (!hasColumn(conn, 'runs', 'kind')) {
      conn.exec("alter table runs add column kind text not null default 'work';")
    }
    for (const column of ['landed_base_sha', 'landed_head_sha', 'quality_review_id', 'quality_reviewer']) {
      if (!hasColumn(conn, 'tasks', column)) {
        conn.exec(`alter table tasks add column ${column} text;`)
      }
    }
    if (!hasColumn(conn, 'tasks', 'quality_review_score')) {
      conn.exec('alter table tasks add column quality_review_score real;')
    }
    if (!hasColumn(conn, 'tasks', 'quality_review_at')) {
      conn.exec('alter table tasks add column quality_review_at integer;')
    }
    conn.exec(`
      create table if not exists quality_reviews (
        id                 text primary key,
        task_id            text not null references tasks(id) on delete cascade,
        run_id             text not null,
        reviewer_worker_id text not null,
        reviewer_adapter   text not null,
        reviewer_model     text,
        subject_adapter    text not null,
        subject_model      text,
        mixed_authorship   integer not null default 0,
        authorship_json    text not null default '[]',
        base_sha           text,
        head_sha           text,
        diff_files         integer,
        diff_insertions    integer,
        diff_deletions     integer,
        diff_truncated     integer not null default 0,
        scores_json        text,
        composite          real,
        summary            text,
        notable_json       text not null default '[]',
        status             text not null,
        failure_reason     text,
        rubric_version     text not null,
        blinded            integer not null default 1,
        blinding_leak      integer not null default 0,
        created_at         integer not null,
        completed_at       integer
      );
      create index if not exists quality_reviews_task on quality_reviews(task_id, created_at desc);
    `)
    void what
  },

  // 40 - a task's headline quality is the mean of every completed, scored peer review.
  (conn) => {
    if (!hasColumn(conn, 'tasks', 'quality_review_count')) {
      conn.exec('alter table tasks add column quality_review_count integer not null default 0;')
    }
    conn.exec(`
      update tasks
         set quality_review_score = (
               select round(avg(q.composite), 1) from quality_reviews q
                where q.task_id = tasks.id and q.status = 'complete' and q.composite is not null
             ),
             quality_review_count = (
               select count(q.composite) from quality_reviews q
                where q.task_id = tasks.id and q.status = 'complete' and q.composite is not null
             )
       where exists (select 1 from quality_reviews q where q.task_id = tasks.id)
    `)
  },

  // 41 - a dependency edge gains a release rule, and a task gains a landing target of its own.
  //
  // ⛔ **`task_deps.require` exists because `admit()` had no way to release an edge onto work that
  // did not succeed.** It counted a prerequisite as met only when the dependency reached
  // `completed`, so a subtask that failed or was cancelled held its dependent at `blocked` for ever
  // — and every held status in this fleet owes an answer to *what ends the hold*. Plan & Split needs
  // the other rule: a planner waits for its children to **settle**, and a child that failed has
  // settled. It is why the planner is told which ones failed rather than never being woken at all.
  //
  // ⛔ **Defaulted to `completed`, which is what makes it inert.** Loosening `admit()` globally
  // would silently change the meaning of every edge already in the fleet: a person who says *"do B
  // after A"* means A succeeded, and releasing B onto a failed A is a different instruction than the
  // one they gave. Only `task_split` writes `settled`; the composer's edges, `attachDependency`'s
  // and `applyDecompose`'s all keep today's meaning without being visited.
  //
  // ⛔ **`tasks.landing_target` is null for every row that exists**, so `landingTargetFor` returns
  // the project's answer unchanged and this column changes nothing until a split sets one. That is
  // deliberate: the resolver has 24 readers and the failure mode when one is missed is two reference
  // points in one finish path with the silent one winning — t22, 2026-08-29.
  //
  // ⚠️ Guarded by `hasColumn` like migrations 28, 31, 32 and 39: `versionBefore` rewinds
  // `user_version` and reopens, replaying every migration after the one it wanted, so this has to
  // survive being run twice.
  (conn) => {
    if (!hasColumn(conn, 'task_deps', 'require')) {
      conn.exec("alter table task_deps add column require text not null default 'completed';")
    }
    if (!hasColumn(conn, 'tasks', 'landing_target')) {
      conn.exec('alter table tasks add column landing_target text;')
    }
    if (!hasColumn(conn, 'tasks', 'child_defaults_json')) {
      conn.exec('alter table tasks add column child_defaults_json text;')
    }
  },

  // 42 - the one-minute, operator-overridable warning before an automatic quota preemption.
  //
  // ⛔ **The countdown is durable evidence, not UI state.** The watchdog runs every ten seconds and
  // re-evaluates the same trigger; without a stored first-seen deadline, every tick (and every daemon
  // restart) could create a fresh minute and the preemption would never land. One JSON value keeps
  // the trigger, explanation, action deadline and eventual resume boundary atomic.
  //
  // ⚠️ Null on every existing task, so this migration changes no run until its watchdog records a
  // warning. Guarded because migration replay is part of this database's test contract.
  (conn) => {
    if (!hasColumn(conn, 'tasks', 'quota_preempt_json')) {
      conn.exec('alter table tasks add column quota_preempt_json text;')
    }
  },

  // 43 - money as the primary cost indicator: the layered dollars, and the meters they come from.
  //
  // ⛔ **Money is layered, and the layers are not interchangeable.** Every agent on this fleet
  // runs on a *subscription*, so a token count is a proxy for a bill nobody pays. What an operator
  // is actually charged is an amortised share of a flat monthly fee **plus** whatever was billed
  // directly on top of it — Claude extra-usage overage, Antigravity cloud credits, Codex credits.
  // The subscription share stays derived on read (daemon/price.ts, migration 36's reasoning still
  // applies to it verbatim); the pay-as-you-go side is *measured*, so it gets columns.
  //
  // ⛔ **`list_usd` is carried and never summed in.** It is the vendor's API-equivalent list
  // price for the same work — what this run *would* have cost on a market-rated API. It answers
  // "is the subscription worth it", which is a different question from "what did this cost me", and
  // adding it to either of the other two would double-count a bill that was never issued.
  //
  // ⚠️ **All three columns are nullable, and `null` is not `0`.** "nothing knows whether this run
  // was on overage" and "this run was measured and drew no overage" are two different facts, and
  // every consumer keeps them apart — exactly as the five `n/a` reasons already do for the
  // subscription share. A default of 0 here would have printed a measurement over an absence.
  //
  // ⛔ **There is deliberately no `overage_usd` column.** The dollars a meter movement is worth are
  // attributed across whichever runs were open across it, so they change the moment a *later*
  // overlapping run is discovered — migration 36's reasoning, unchanged, applied to the second
  // layer. `overageUsd` is derived on read in price.ts off `spend_samples`; a column would be
  // correct only until the next run started on that account. What *is* stamped here is the pair of
  // facts a probe stated about this run alone and that no later run can move.
  //
  // `spend_samples` is the money analogue of `quota_samples`, and deliberately the same shape:
  //
  //   • `direction` because the two kinds of meter move opposite ways. A credit purse *falls* as
  //     money is spent and a rise is a top-up; a cumulative spend counter *rises* and a fall is a
  //     billing-period rollover. Both are "the baseline moved" and both poison the runs across them,
  //     which is why it is one column rather than two tables.
  //   • `balance` is nullable because a probe that ran and found nothing is a fact worth keeping —
  //     the same reason `quota_samples` keeps a row with an `error` and no percent.
  //   • `usd_per_unit` is nullable because a vendor may publish credits with no conversion. Such a
  //     meter is real and unpriceable, and must read `n/a` rather than $0.00.
  //   • `unit` is a column rather than an assumption, so credits are a value and not a migration.
  //
  // ⚠️ Guarded by `hasColumn` and `if not exists`, like migrations 28/31/32/35: `versionBefore`
  // lets a test rewind `user_version` and reopen, which replays every migration after the one it
  // wanted, so anything added later has to survive being run twice.
  (conn) => {
    for (const [column, type] of [
      ['list_usd', 'real'],
      ['on_overage', 'integer'],
      ['overage_status', 'text']
    ] as Array<[string, string]>) {
      if (!hasColumn(conn, 'runs', column)) {
        conn.exec(`alter table runs add column ${column} ${type};`)
      }
    }
    conn.exec(`
      create table if not exists spend_samples (
        id           integer primary key autoincrement,
        worker_id    text not null references workers(id) on delete cascade,
        meter_id     text not null,
        label        text not null,
        unit         text not null,
        balance      real,
        direction    text not null,
        usd_per_unit real,
        source       text not null,
        error        text,
        sampled_at   integer not null
      );
      create index if not exists spend_samples_worker_time
        on spend_samples(worker_id, sampled_at desc);
    `)
  },
  // 44 - grading is an explicit per-worker role with its own model.
  (conn) => {
    const addedModel = !hasColumn(conn, 'workers', 'grading_model')
    if (addedModel) {
      conn.exec('alter table workers add column grading_model text;')
    }
    if (!hasColumn(conn, 'workers', 'grading_enabled')) {
      conn.exec('alter table workers add column grading_enabled integer not null default 1;')
    }
    if (addedModel) {
      conn.exec(`update workers set grading_model = case adapter_id
        when 'claude-code' then 'claude-haiku-4-5'
        when 'antigravity-cli' then 'gemini-3.8-flash-low'
        when 'openai-compatible' then 'gpt-5.4-mini'
        when 'local-llm' then 'qwen3-coder-30b-a3b'
        else null end`)
    }
  },
  // 45 - a routing decision is kept, so the arithmetic can be checked rather than believed.
  //
  // ⛔ The whole breakdown as JSON, not a score column. Every term's weight, value and basis existed
  // for one tick; a table that stored only the total would answer "which worker won" and could never
  // answer "why", which is the only question anybody asks of a routing decision afterwards.
  `
  create table if not exists routing_decisions (
    id               text primary key,
    task_id          text,
    task_seq         integer,
    task_title       text not null,
    project_id       text,
    chosen_worker_id text,
    chosen_label     text,
    objective_json   text not null,
    weights_json     text not null,
    formulas_json    text not null,
    candidates_json  text not null,
    epsilon          real not null,
    basis            text not null,
    warm             integer not null default 0,
    decided_at       integer not null
  );
  create index if not exists routing_decisions_time on routing_decisions(decided_at desc);
  `,
  // 46 - runs store their intermediate streaming activity so it can be inspected after completion.
  (conn) => {
    if (!hasColumn(conn, 'runs', 'activity_json')) {
      conn.exec('alter table runs add column activity_json text;')
    }
  },
  // 47 - the routable-models allowlist: an opt-in list of models a worker may be dispatched on.
  //
  // ⛔ Null or empty means *only what this worker uses today* (`routableModelsFor`). That alone does
  // not make model-aware routing inert — `routableModelsFor` resolves an empty list to the worker's
  // current default, a real model id whose benchmark prior and price both score. What holds the two
  // model-aware terms at zero is `modelRoutingActive()`, fleet-wide, until some worker is widened.
  // The column still defaults to empty rather than "every model this adapter can price", which would
  // silently hand the scorer dozens of candidates a tick the day it landed, several of which nobody
  // chose.
  //
  // ⚠️ Guarded by `hasColumn`, like migrations 28/31/32/35/39/43: `versionBefore` lets a test rewind
  // `user_version` and reopen, which replays every migration after the one it wanted.
  (conn) => {
    if (!hasColumn(conn, 'workers', 'routable_models_json')) {
      conn.exec('alter table workers add column routable_models_json text;')
    }
  },
  // 48 - the commits a task landed, one row each.
  //
  // ⛔ **`landed_base_sha`/`landed_head_sha` are a range, and a task is not always a range.** A
  // task that lands twice - work, then a fix asked for on the same thread - puts two commits on the
  // trunk with somebody else's commits between them, and no single `base..head` names the pair
  // without swallowing the ones in between. Measured on this fleet 2026-09-05: **7** tasks landed
  // more than once, and t124's two landings have five foreign commits between them. The pair of
  // columns stays (every reader of it keeps working, and it is exact for the contiguous case) and
  // this table is what says *which commits*, exactly, with no interpolation.
  //
  // ⛔ **Migration 39 said no backfill was possible, and it was wrong about where the evidence
  // was.** It looked at `runs.trunk_sha_before` - read at dispatch, before the rebase, so not a
  // parent of what landed - and concluded the record was gone. It is not: every successful landing
  // writes ***"Landed as <sha> onto <target>"*** onto the task's own thread, and that message
  // survives the branch, the workspace and the range columns. `salvageLandedCommits` in
  // `taskcommits.ts` reads it back. ⚠️ It attributes the named commit and nothing around it -
  // a landing that put two commits on the target names only its tip, and inventing the rest from
  // adjacency would attribute the 141 commits on `main` that no task landed at all.
  //
  // ⚠️ `if not exists` like migrations 39 and 45: `versionBefore` rewinds `user_version` and
  // reopens, replaying every migration after the one it wanted, so this has to survive running twice.
  `
  create table if not exists task_commits (
    task_id     text not null references tasks(id) on delete cascade,
    sha         text not null,
    subject     text,
    authored_at integer,
    target      text,
    recorded_at integer not null,
    source      text not null default 'landing',
    primary key (task_id, sha)
  );
  create index if not exists task_commits_task on task_commits(task_id, authored_at);
  create index if not exists task_commits_sha on task_commits(sha);
  `,
  // 49 - a task an operator has taken out of the fleet's own statistics.
  //
  // ⛔ **An escape hatch for a measurement that is wrong, not for a result somebody dislikes.** The
  // case it was added for, measured 2026-09-06: t52 reported **639 minutes** of active time against
  // a median of 9.8 for the same model, because a run reaped with *"orchestratord restarted"* had
  // its `ended_at` written at the restart - ten and a half hours after anything was working. That
  // particular reading is now clamped in `activetime.ts`, and this column is for the next one
  // nobody has thought of yet.
  //
  // ⚠️ **Descriptive surfaces only.** `statistics.ts`, `pace.ts` and `quality.ts` skip an excluded
  // task; `estimator.ts` does not, because its samples are token counts and a task excluded for
  // reporting an impossible *duration* still spent exactly the tokens it spent.
  (conn) => {
    if (!hasColumn(conn, 'tasks', 'stats_excluded')) {
      conn.exec('alter table tasks add column stats_excluded integer not null default 0;')
    }
  },
  // 50 - re-decide `blinding_leak` under the definition that replaced bare vendor mentions.
  //
  // ⛔ **30 of this fleet's 32 completed reviews were flagged as leaked, and the flag was wrong
  // about all but a handful.** `statistics.ts` averages *clean* reviews only, so Quality per Task
  // read `ungraded` for every key but one while the grades sat in the table. The old test asked
  // whether the blinded text contained a vendor word anywhere; this repository is *about* coding
  // agents, so `antigravity`, `gemini` and `claude` are ordinary nouns in its diffs.
  // `namesAnAuthor` now looks for the shape of an attribution instead - see `blinding.ts`.
  //
  // ⛔ **Recomputed from the prompt the reviewer was actually given**, which `runs.prompt` still
  // holds, rather than assumed to be false. A row whose run or prompt is gone keeps the flag it
  // has: this migration re-measures where the evidence survives and leaves the rest alone, because
  // clearing a flag nobody could re-check would be inventing a clean review.
  (conn) => {
    const found = conn
      .prepare(
        `select q.id as id, r.prompt as prompt
           from quality_reviews q join runs r on r.id = q.run_id
          where r.prompt is not null`
      )
      .all() as Array<{ id: string; prompt: string }>
    const update = conn.prepare('update quality_reviews set blinding_leak = ? where id = ?')
    for (const r of found) update.run(namesAnAuthor(r.prompt) ? 1 : 0, r.id)
  },
  // 51 - allow marking tasks as non-gradable by human when they have no commits to review.
  //
  // ⛔ **Some tasks complete valid work with no commits** — database-only changes, configuration
  // updates, or other work that doesn't produce code diffs. t203 was wrongly graded as a quality
  // failure when the task never asked for commits. An operator can now mark such tasks as
  // `non_gradable`, and they are excluded from batch grading runs.
  //
  // ⚠️ Existing tasks default to false: a task with no commits is already ungradable by virtue
  // of resolveRange failing, so this column is about *deliberate* exclusion of gradable tasks.
  (conn) => {
    if (!hasColumn(conn, 'tasks', 'non_gradable')) {
      conn.exec('alter table tasks add column non_gradable integer not null default 0;')
    }
  },
  // 52 - close orphaned runs on settled tasks.
  //
  // ⛔ Measured on t255: t249 completed on ClaudeSecond while an earlier run on ClaudeFirst was left
  // with ended_at = null, causing runningTaskReservations on ClaudeFirst to permanently report 1,
  // blocking any future dispatch with "ClaudeFirst at capacity".
  // Re-run safe: replaying this simply updates runs that are still open for settled tasks.
  (conn) => {
    conn.exec(`
      update runs
         set ended_at = (select coalesce(updated_at, started_at) from tasks where tasks.id = runs.task_id),
             outcome = case
               when (select status from tasks where tasks.id = runs.task_id) = 'completed' then 'completed'
               when (select status from tasks where tasks.id = runs.task_id) = 'cancelled' then 'cancelled'
               else 'failed'
             end,
             note = coalesce(note, 'orphaned run closed by migration 52')
       where ended_at is null
         and task_id in (select id from tasks where status in ('completed', 'failed', 'cancelled'));
    `)
  },
  // 53 - what the vendor says about this account spending past its plan limit, and what the operator
  // asked for.
  //
  // ⛔ Two columns, not one, because they answer different questions and are allowed to disagree:
  // `credits_json` is the **reading**, refreshed by the spend probe, and `credits_intent_json` is
  // the **operator's standing intent**. A discrepancy between them is the thing worth reporting, and
  // it is invisible unless both are written down.
  (conn) => {
    if (!hasColumn(conn, 'workers', 'credits_json')) {
      conn.exec('alter table workers add column credits_json text;')
    }
    if (!hasColumn(conn, 'workers', 'credits_intent_json')) {
      conn.exec('alter table workers add column credits_intent_json text;')
    }
  },
  // 54 - direct operator ratings are overall 0–10 judgements, never fabricated rubric scores.
  (conn) => {
    conn.exec(`
      create table if not exists manual_reviews (
        id               text primary key,
        task_id          text not null references tasks(id) on delete cascade,
        subject_adapter  text not null,
        subject_model    text,
        mixed_authorship integer not null default 0,
        score            integer not null check(score >= 0 and score <= 10),
        explanation      text not null,
        created_at       integer not null
      );
      create index if not exists manual_reviews_task on manual_reviews(task_id, created_at desc);
    `)
  },
  // 55 - remote access is machine-local state: never put a network exposure decision in project.json.
  `
    create table if not exists remote_config (
      key text primary key, value text not null, updated_at integer not null
    );
    create table if not exists remote_projects (
      project_id text primary key, enabled integer not null, updated_at integer not null
    );
    create table if not exists remote_devices (
      id text primary key, label text not null, token_hash text not null, created_at integer not null,
      last_seen_at integer, last_address text, revoked_at integer
    );
  `,
  // 56 - web push. Keyed by endpoint because that is what the push service and the browser both
  // treat as the subscription's identity; a device may resubscribe and get a new one.
  `
    create table if not exists remote_push_subscriptions (
      endpoint text primary key, device_id text not null, p256dh text not null, auth text not null,
      created_at integer not null
    );
    create index if not exists remote_push_device on remote_push_subscriptions(device_id);
  `,
  // 57 - stop a pre-t317 Plan & Split planner's clock at the split it filed.
  //
  // ⛔ **The retrospective half of `endPlannerForSplit`.** Until t317 the control plane wrote
  // `blocked` and relied on the planner reading "stop now" and exiting; the run was closed by
  // `onSessionExit`, so `ended_at` recorded the moment the CLI's idle timer fired rather than the
  // moment the planner delegated. `activetime.ts` derives every duration from `started_at` and
  // `ended_at`, so those runs report the wait as work. Measured on this install 2026-09-08: **4**
  // runs (t191, t226, t292, t310) carrying **47.3-47.9 minutes** of nothing each - the same figure
  // four times over, which is one idle timeout and not four coincidences.
  //
  // ⛔ **Moved to a measurement, never to an estimate.** `applySplit` files every child in one pass,
  // so the newest child created inside the run's own span *is* where `endPlannerForSplit` would put
  // the end today. A run with no such child is left exactly as it is: there is no evidence of when
  // its split happened, and inventing one would be the kind of reading this repairs. `max` and not
  // `min`, because a planner may have called `task_create` earlier in the same run and that child
  // is not the split.
  //
  // ⚠️ Matched on the exact note `turnend.ts` wrote for this case and nothing else writes, and
  // guarded by `ended_at >` the split, so replaying it moves nothing a second time.
  (conn) => {
    const legacyNote =
      'The agent filed its plan as subtasks and stopped, as instructed. This task waits for ' +
      'them and comes back by itself.'
    const splitAt = `select max(c.created_at) from tasks c
                      where c.parent_task_id = runs.task_id
                        and c.created_at >= runs.started_at
                        and c.created_at <= runs.ended_at`
    const changed = conn
      .prepare(
        `update runs
            set ended_at = (${splitAt})
          where kind = 'work'
            and outcome = 'blocked'
            and note = ?
            and ended_at is not null
            and task_id in (select id from tasks where kind = 'plan')
            and ended_at > coalesce((${splitAt}), ended_at)`
      )
      .run(legacyNote)
    const moved = Number(changed.changes ?? 0)
    if (moved > 0) log.info(`planner-split repair: ended ${moved} planner run(s) at their split`)
  },
  // 58 - peer-review effort is independent from work effort because its model is independent too.
  (conn) => {
    if (!hasColumn(conn, 'workers', 'grading_effort')) {
      conn.exec('alter table workers add column grading_effort text;')
    }
  },
  // 59 - the per-account run index, because `runs_key` answers a different question.
  //
  // ⛔ **Every "what has this *worker* done lately" query was a full table scan plus a sort.**
  // `runs_task` is keyed on the task and `runs_key` on (adapter, model), so `typicalReviewMs` —
  // `worker_id` + `kind` + `outcome`, newest first — matched neither. Measured on this install
  // 2026-09-09 against 796 runs: `explain query plan` said `SCAN runs` + `USE TEMP B-TREE FOR ORDER
  // BY`, and 2,576 of those calls (322 tasks × 8 workers, one `quality.queue`) cost **5.0s**. The
  // caller no longer asks it per task, but the query is a fleet-wide shape and the next caller
  // should not have to know it was a trap.
  //
  // ⚠️ `if not exists` like migrations 39, 45 and 46: `versionBefore` lets a test rewind
  // `user_version` and reopen, which replays this against a database that already has the index.
  `create index if not exists runs_worker on runs(worker_id, kind, outcome, started_at desc);`,
  // 60 - ChatGPT Codex retired GPT-5.4 Mini; API-key Codex did not.
  //
  // OpenAI's Codex model documentation, read 2026-09-09, directs ChatGPT-authenticated users to
  // replace `gpt-5.4-mini` with `gpt-5.6-luna` after the former retired on 2026-08-31. This is
  // deliberately a data repair, not a new global default alone: a persisted grading choice outranks
  // `defaultGradingModel`, so leaving it intact would keep retrying the exact rejected model.
  //
  // ⛔ API-key Codex is explicitly unaffected. `identity_json` is the vendor-auth evidence this
  // process already records; a missing identity is unknown, not permission to rewrite a choice.
  // The predicate is safe to replay: after one pass no matching ChatGPT row remains.
  (conn) => {
    conn.prepare(
      `update workers
          set grading_model = 'gpt-5.6-luna'
        where adapter_id = 'openai-compatible'
          and grading_model = 'gpt-5.4-mini'
          and identity_json is not null
          and identity_json not like '%API Key%'`
    ).run()
  },
  // 61 - title-only consults name their own cheap model instead of borrowing the controller's.
  //
  // A null is deliberate for adapters without a measured small model: title generation stays
  // optional rather than silently falling back to a provider default of unknown cost.
  (conn) => {
    if (!hasColumn(conn, 'workers', 'summarising_model')) {
      conn.exec('alter table workers add column summarising_model text;')
    }
    conn.exec(`update workers set summarising_model = case adapter_id
      when 'claude-code' then 'claude-haiku-4-5'
      when 'antigravity-cli' then 'gemini-3.8-flash-low'
      when 'openai-compatible' then 'gpt-5.6-luna'
      when 'local-llm' then 'qwen3-coder-30b-a3b'
      else summarising_model end
      where summarising_model is null;`)
  },
  // 62 - concise system thread events keep their evidence in expandable detail.
  (conn) => {
    const what = 'concise system thread events'
    if (!hasColumn(conn, 'task_messages', 'event')) {
      conn.exec('alter table task_messages add column event text;')
    }
    if (!hasColumn(conn, 'task_messages', 'detail')) {
      conn.exec('alter table task_messages add column detail text;')
    }
    void what
  },
  // 63 - a conversation lands more than once, so its branch needs a number after the seq.
  //
  // ⛔ Guarded by `hasColumn` like every additive column here. `null` reads as 1 in `toTask`, so
  // every existing row keeps the branch name `branchNameFor` has always given it.
  (conn) => {
    if (!hasColumn(conn, 'tasks', 'branch_unit')) {
      conn.exec('alter table tasks add column branch_unit integer;')
    }
    conn.exec('update tasks set branch_unit = 1 where branch_unit is null;')
  },
  // 64 - a conversation stays open after it lands, so no conversation carries a real level any more.
  //
  // ⛔ **A deliberate reset, not a cleanup.** Before this build the thread's Commit and Land buttons
  // wrote the chosen level onto `tasks.finish_policy`, which took the task out of
  // `isOpenConversation` for ever: the kind stopped answering `await-human`, the conversation
  // contract was withdrawn, and one landing ended the chat. Landing no longer writes a level at all,
  // so a row left carrying one is a record of a mechanism that no longer exists — and left alone it
  // would keep a conversation the operator is still talking in under the one-shot work contract.
  // ⚠️ Scoped to `kind = 'conversation'`; nothing else has ever had its level written by a button.
  (conn) => {
    conn.exec("update tasks set finish_policy = 'inherit' where kind = 'conversation';")
  },
  // 65 - a task's headline quality counts the operator's own rating alongside its peer grades.
  //
  // ⚠️ Until this build `manual_reviews` fed the Analytics aggregate but not `tasks.quality_review_*`,
  // so a task rated by hand showed `—` in the Quality column. The text is `TASK_QUALITY_RECOMPUTE_SQL`
  // from `review.ts`, scoped to rows that have a rating; every other row's mean is unchanged.
  // Replay-safe: the statement is idempotent.
  (conn) => {
    conn.exec(`${TASK_QUALITY_RECOMPUTE_SQL}
       where exists (select 1 from manual_reviews m where m.task_id = tasks.id)`)
  },
  // 66 - a task's commits are listed in the order the trunk carries them, not by author date.
  //
  // ⛔ **Author date is not trunk order, and a rebase is what separates them.** `task_commits` was
  // read back `order by authored_at`, on the reasoning that a rebase rewrites every sha and
  // preserves every author date — true, and not the same as preserving their sequence. Measured on
  // this fleet 2026-09-11: `e2b23ce` was authored at 15:41 and committed at 22:43 after a branch
  // sat open for seven hours, so the trunk carries it *after* `a591e0e` (authored 22:25) while the
  // pane drew it three rows earlier. `position` is the index `git log --reverse base..head` gave it
  // at the moment it landed, which is the order the target actually holds.
  //
  // ⚠️ Null on every row written before this, and `taskCommits` falls back to the author date for
  // those — the old ordering, unchanged, for the landings nobody can re-enumerate.
  (conn) => {
    if (!hasColumn(conn, 'task_commits', 'position')) {
      conn.exec('alter table task_commits add column position integer;')
    }
  },
  // 67 - a pull request outlives the run that opened it and must be reconciled by exact identity.
  `create table if not exists task_deliveries (
    id                text primary key,
    task_id           text not null references tasks(id) on delete cascade,
    project_id        text not null references projects(id) on delete cascade,
    provider          text not null,
    url               text not null unique,
    target            text not null,
    branch            text not null,
    head_sha          text not null,
    state             text not null default 'open',
    merge_sha         text,
    observed_at       integer,
    observation_error text,
    reconciled_at     integer,
    created_at        integer not null,
    updated_at        integer not null
  );
  create index if not exists task_deliveries_pending
    on task_deliveries(state, reconciled_at, observed_at);`,
  // 68 - a debate keeps its roster, its round budget, its exchange rule and its verdict in one place.
  //
  // ⛔ One column rather than five, because they are read and written together and never
  // separately: `openDebate` writes the whole blob, `nextRound` bumps one field inside it, and no
  // query has ever needed to filter tasks by a debate's exchange rule. A malformed blob reads as
  // *no debate* (`readDebateState`) rather than throwing, on the same rule `child_defaults_json`
  // already keeps — a task that cannot be listed because its settings did not parse is worse than
  // a debate that has to be re-filed.
  //
  // ⚠️ Guarded by `hasColumn` like migrations 28/31/32/35/39/43/63: `versionBefore` lets a test
  // rewind `user_version` and reopen, replaying every migration after the one it wanted.
  (conn) => {
    if (!hasColumn(conn, 'tasks', 'debate_json')) {
      conn.exec('alter table tasks add column debate_json text;')
    }
  },
  // 69 - a merged pull request whose local branch could not be retired says why, once.
  //
  // ⛔ `retire_blocked` is the sentence the reconciler last gave for keeping the branch. Before it,
  // a refusal left nothing behind: t389's PR merged (2026-09-12) while the operator's own trunk had
  // the branch checked out, `reconciled_at` stayed null, every five-minute sweep refused again in
  // silence, and Loose ends offered **Land it** for work that had already landed.
  //
  // ⚠️ And a data repair: a row whose URL is not a pull request was never a delivery. t389's second
  // landing recorded `…/issues/133` — lifted from the *command line* quoted in gh's "already exists"
  // error — and `gh pr view` failed on it every sweep. Replay-safe: the delete is idempotent.
  (conn) => {
    if (!hasColumn(conn, 'task_deliveries', 'retire_blocked')) {
      conn.exec('alter table task_deliveries add column retire_blocked text;')
    }
    conn.exec(`delete from task_deliveries where url not glob 'http*://*/pull/[0-9]*';`)
  },
  // 70 - trunk mode: where a task's agent works, and what the trunk held when a run started there.
  //
  // ⛔ `workspace_mode` is `inherit` on every existing row, which resolves through the project to
  // `worktree` — exactly what every task did before. `trunk_dirty_before_json` is the list of files
  // already uncommitted in the trunk when a trunk run started: the operator's, not the agent's, so
  // the finish neither asks the agent to commit them nor calls them its loose ends.
  //
  // ⚠️ Guarded by `hasColumn` like migrations 28/31/32/35/39/43/63/68: `versionBefore` rewinds.
  (conn) => {
    if (!hasColumn(conn, 'tasks', 'workspace_mode')) {
      conn.exec("alter table tasks add column workspace_mode text not null default 'inherit';")
    }
    if (!hasColumn(conn, 'runs', 'trunk_dirty_before_json')) {
      conn.exec('alter table runs add column trunk_dirty_before_json text;')
    }
  },
  // 71 - a paired credential says which policy it gets: the phone allowlist or desktop parity.
  //
  // ⛔ Every existing row is a phone, because only phones could pair before this. The kind is decided
  // by the pairing code the host issued, never by what the redeeming client claims.
  //
  // ⚠️ Guarded by `hasColumn`: `versionBefore` rewinds `user_version` and replays.
  (conn) => {
    if (!hasColumn(conn, 'remote_devices', 'kind')) {
      conn.exec("alter table remote_devices add column kind text not null default 'phone';")
    }
  },
  // 72 - clock-asked compactions that named no task get their session's own back (t446).
  //
  // ⛔ The clock compacts between runs, when there is no open run, and the ask was attributed with
  // `runForSession` — open runs only — so eleven asks fleet-wide (2026-09-14) recorded `task_id`
  // null. The landed ones never appeared on any task's thread, and the visible preemption ask read
  // as failed forever while the retry that actually compacted the session sat orphaned beside it.
  // The owner is the session's latest run, the same fallback the ask uses from here on.
  //
  // ⚠️ Data-only and idempotent: re-running matches no null rows. The `exists` keeps rows whose
  // session never served a run untouched rather than writing null over null.
  (conn) => {
    conn.exec(`
      update compactions set task_id = (
        select task_id from runs
        where session_id = compactions.session_id
        order by started_at desc limit 1
      )
      where task_id is null and trigger = 'clock'
        and exists (select 1 from runs where session_id = compactions.session_id);
    `)
  },
  // 73 - the Quality Review page's own index, so its scan of every finished task is a seek, not a sort.
  //
  // ⛔ **Measured, not guessed** (t453): every read `quality.ts` runs to draw or page the review
  // queue — `queueRows`, `reviewCounts`, `ungradedTasks`, `batchCandidates` — filters `tasks` by
  // `status = 'completed'` and orders by `updated_at desc`. `tasks_status` (migration 20) covers the
  // filter but not the order, so SQLite fell back to `USE TEMP B-TREE FOR ORDER BY` over every
  // matching row; `explain query plan` against 8,000 seeded rows confirmed both the sort step and
  // its disappearance once this index exists. Partial on `deleted_at is null` because that is the
  // one predicate every one of those callers shares; `stats_excluded` is not, since a few `n = 0`
  // counts want to see excluded rows too, so it stays a post-filter.
  //
  // ⚠️ This was never the loading time's largest cost — see the N+1 fix in `tasks.ts`
  // (`getTasksByIds`) and `reviewQueue`'s call site, landed in the same commit — but it is real, it
  // compounds as the fleet's task history grows, and it costs nothing this table wasn't already
  // paying to maintain.
  (conn) => {
    conn.exec(`
      create index if not exists tasks_review_queue on tasks(status, updated_at desc)
        where deleted_at is null;
    `)
  },
  // 74 - a local worker's model is whatever its server serves, not a name a migration wrote (t486).
  //
  // ⛔ Migrations 44 and 61 pinned `qwen3-coder-30b-a3b` on every local-llm worker as its grading
  // and summarising model, and the cost model listed that one id, so it was also the only default a
  // person could pick. llama.cpp ignores the `model` field on a single-model server, so a Qwen3.8-27B
  // endpoint answered every request and every run, cost row and quality grade recorded the 30B
  // coder. Null now means "the server's model": the bridge asks `/v1/models`, names what it found on
  // `init`, and `noteModelChosen` records it. Only the pinned literal is cleared - a model a person
  // chose under the new `local-llm:` namespace is theirs and stays.
  (conn) => {
    for (const column of ['default_model', 'grading_model', 'summarising_model']) {
      conn.exec(
        `update workers set ${column} = null where adapter_id = 'local-llm' and ${column} = 'qwen3-coder-30b-a3b'`
      )
    }
  },
  // 75 - the operator's project order is fleet state, not a preference of one window (t512).
  // Guarded because migration replay is part of this database's test contract.
  (conn) => {
    if (!hasColumn(conn, 'projects', 'sort_order')) {
      conn.exec(`alter table projects add column sort_order integer not null default 0`)
      const projects = conn.prepare('select id from projects order by created_at, id').all() as Array<{ id: string }>
      const write = conn.prepare('update projects set sort_order = ? where id = ?')
      projects.forEach((project, index) => write.run(index, project.id))
    }
  },
  // 76 - a failed probe can say *why* in a way scoring can trust, not just a person reading the log.
  //
  // ⛔ **The vendor's own "nothing published yet" is different from an ordinary probe failure, and
  // that difference used to die in a free-text `error` string.** Muse Code blanks its whole `/usage`
  // panel until a window's first turn completes, which `usageUnavailable` already recognised well
  // enough to write a clear sentence — but the fact never survived past the log line. `prepaid`
  // (scoring.ts) then scored the account as if nothing at all were known about it, when what is
  // actually known is stronger: the window has rolled over with nothing spent in it yet. `vendor_silent`
  // carries that distinction into the row so a later reader (scoring, not just a person) can act on it.
  // Guarded because migration replay is part of this database's test contract.
  (conn) => {
    if (!hasColumn(conn, 'quota_samples', 'vendor_silent')) {
      conn.exec(`alter table quota_samples add column vendor_silent integer`)
    }
  },
  // 77 - unattended authority moved from the project to the account it actually describes (t545).
  //
  // ⛔ **The grandfather rule from the project-level setting, applied per adapter instead of once.**
  // `full-user` was the absent-key default for every project, because defaulting a running fleet to
  // the safer value on upgrade is "worse than the disclosure" — the same reasoning applies here, per
  // worker, with one exception: Codex is the only adapter that has ever actually run sandboxed
  // (`headlessAuthority: 'sandboxed'`; every other adapter has always run `full-user` regardless of
  // what any project asked, because it has no sandboxed mode to fall back to). Backfilling every
  // existing Codex worker to `full-user` would hand it `--dangerously-bypass-approvals-and-sandbox`
  // on its very next dispatch with nobody having asked for it, which is not grandfathering — it is a
  // silent escalation this migration exists to avoid. So Codex workers backfill to the mode they
  // have always run in (`sandboxed-only`), and every other adapter backfills to the mode it has
  // always run in too (`full-user`). Guarded because migration replay is part of this database's
  // test contract.
  (conn) => {
    if (!hasColumn(conn, 'workers', 'unattended_authority')) {
      conn.exec(`alter table workers add column unattended_authority text`)
      conn.exec(
        `update workers set unattended_authority = case when adapter_id = 'openai-compatible' ` +
          `then 'sandboxed-only' else 'full-user' end`
      )
    }
  },
  // 78 - the landing the Commit button promised, remembered until it happens (t581).
  //
  // ⛔ **An ask the tool made of itself, and it had nowhere to live.** Pressing Commit on a
  // conversation asks the agent for a commit and tells it *not* to merge or push; on an adapter
  // with MCP the agent then calls `land_work`, and on one without — muse-code, codex — nothing in
  // the tool ever acted on the level the operator chose. t578 sat with one squashed commit on its
  // branch, an agent that had said *"the commit is ready to land"*, and no landing.
  //
  // ⛔ In the row rather than in daemon memory, because a restart between the ask and the turn
  // ending would otherwise drop it silently — and AGENTS.md's rule is to record the ask *with the
  // evidence that would prove it landed* and re-read on the far side of the wait, which
  // `landAfterCommitTurn` does. Null on every existing row: no landing is owed to a press nobody made.
  //
  // ⚠️ Guarded by `hasColumn` like migrations 28/31/32/35/39/43/63/68/70: `versionBefore` rewinds.
  (conn) => {
    if (!hasColumn(conn, 'tasks', 'land_after_turn')) {
      conn.exec('alter table tasks add column land_after_turn text;')
    }
  },
  // 79 - model capability classes per worker (t620).
  //
  // ⛔ Allows operators to classify models into 'high', 'med', and 'low' capability tiers
  // per worker account. Overrides built-in benchmark/heuristic defaults.
  // Guarded because migration replay is part of this database's test contract.
  (conn) => {
    if (!hasColumn(conn, 'workers', 'model_classes_json')) {
      conn.exec('alter table workers add column model_classes_json text;')
    }
  },
  // 80 - routable model reasoning effort levels per worker (t622).
  //
  // ⛔ Allows operators to configure preferred reasoning effort levels per routable model
  // on a worker account.
  // Guarded because migration replay is part of this database's test contract.
  (conn) => {
    if (!hasColumn(conn, 'workers', 'model_efforts_json')) {
      conn.exec('alter table workers add column model_efforts_json text;')
    }
  },
  // 81 - one model table per worker: (model, effort) rows with a class and an auto-route flag, and
  // a judgment model beside the grading one (t638).
  //
  // ⛔ Migrations 47/79/80 kept three per-model maps, which could not say "opus at high *and* at
  // medium". Each worker's three maps are folded into `model_routes_json` by `routesFromLegacy` —
  // routable models become auto rows, a model that only had an effort or a class becomes a manual
  // row — and then **cleared**, so a `versionBefore` replay cannot fold stale maps back over a table
  // somebody has since edited. The old columns stay; nothing reads them.
  // Guarded because migration replay is part of this database's test contract.
  (conn) => {
    for (const column of ['model_routes_json', 'judgment_model', 'judgment_effort']) {
      if (!hasColumn(conn, 'workers', column)) conn.exec(`alter table workers add column ${column} text;`)
    }
    const legacy = conn
      .prepare(
        `select id, routable_models_json, model_efforts_json, model_classes_json from workers
          where routable_models_json is not null or model_efforts_json is not null or model_classes_json is not null`
      )
      .all() as Array<{
      id: string
      routable_models_json: string | null
      model_efforts_json: string | null
      model_classes_json: string | null
    }>
    // ⚠️ A map that does not parse is dropped, not thrown on: a migration that fails here would stop
    // the daemon opening its own database over one worker's settings.
    const parse = <T>(text: string | null): T | null => {
      try {
        return text ? (JSON.parse(text) as T) : null
      } catch {
        return null
      }
    }
    const write = conn.prepare(
      `update workers set model_routes_json = ?, routable_models_json = null, model_efforts_json = null,
                          model_classes_json = null
        where id = ?`
    )
    for (const r of legacy) {
      const routes = routesFromLegacy(
        parse<string[]>(r.routable_models_json),
        parse<Record<string, string | null>>(r.model_efforts_json),
        parse<Record<string, ModelClass>>(r.model_classes_json)
      )
      write.run(routes.length > 0 ? JSON.stringify(routes) : null, r.id)
    }
  },
  // 82 - unblend Antigravity model effort into explicit effort levels (t645).
  //
  // ⛔ Antigravity previously encoded effort into model IDs (e.g. `gemini-3.8-flash-high`).
  // Now effort is selectable via `--effort`, and models are clean base names.
  // Migrates existing Antigravity workers' model_routes_json, default_models_json,
  // default_model / default_effort, grading_model / grading_effort, summarising_model,
  // and judgment_model / judgment_effort.
  // Guarded for replay-safety: if run again on already migrated models, nothing changes.
  (conn) => {
    const parse = <T>(text: string | null): T | null => {
      try {
        return text ? (JSON.parse(text) as T) : null
      } catch {
        return null
      }
    }
    const splitEffort = (model: string | null): { base: string; effort: string } | null => {
      if (!model) return null
      const m = /^(.*)-(high|medium|med|low)$/.exec(model)
      if (!m || !m[1] || !m[2]) return null
      return { base: m[1], effort: m[2] === 'med' ? 'medium' : m[2] }
    }

    const rows = conn
      .prepare(
        `select id, default_model, default_effort, default_models_json, model_routes_json,
                grading_model, grading_effort, summarising_model, judgment_model, judgment_effort
         from workers where adapter_id = 'antigravity-cli'`
      )
      .all() as Array<{
      id: string
      default_model: string | null
      default_effort: string | null
      default_models_json: string | null
      model_routes_json: string | null
      grading_model: string | null
      grading_effort: string | null
      summarising_model: string | null
      judgment_model: string | null
      judgment_effort: string | null
    }>

    const update = conn.prepare(
      `update workers
       set default_model = ?, default_effort = ?, default_models_json = ?, model_routes_json = ?,
           grading_model = ?, grading_effort = ?, summarising_model = ?, judgment_model = ?, judgment_effort = ?
       where id = ?`
    )

    for (const r of rows) {
      let defaultModel = r.default_model
      let defaultEffort = r.default_effort
      const defSplit = splitEffort(defaultModel)
      if (defSplit) {
        defaultModel = defSplit.base
        if (!defaultEffort) defaultEffort = defSplit.effort
      }

      let defaultModelsJson = r.default_models_json
      const defModels = parse<Record<string, string>>(defaultModelsJson)
      if (defModels) {
        let changed = false
        for (const [pool, m] of Object.entries(defModels)) {
          const s = splitEffort(m)
          if (s) {
            defModels[pool] = s.base
            changed = true
          }
        }
        if (changed) defaultModelsJson = JSON.stringify(defModels)
      }

      let modelRoutesJson = r.model_routes_json
      const routes = parse<Array<{ model: string; effort: string | null; modelClass?: ModelClass | null; auto?: boolean }>>(
        modelRoutesJson
      )
      if (routes && Array.isArray(routes)) {
        const seen = new Set<string>()
        const deduped: typeof routes = []
        for (const route of routes) {
          const s = splitEffort(route.model)
          const model = s ? s.base : route.model
          const effort = route.effort ?? (s ? s.effort : null)
          const key = `${model}:${effort ?? ''}`
          if (!seen.has(key)) {
            seen.add(key)
            deduped.push({ ...route, model, effort })
          }
        }
        modelRoutesJson = JSON.stringify(deduped)
      }

      let gradingModel = r.grading_model
      let gradingEffort = r.grading_effort
      const gradSplit = splitEffort(gradingModel)
      if (gradSplit) {
        gradingModel = gradSplit.base
        if (!gradingEffort) gradingEffort = gradSplit.effort
      }

      let summarisingModel = r.summarising_model
      const sumSplit = splitEffort(summarisingModel)
      if (sumSplit) {
        summarisingModel = sumSplit.base
      }

      let judgmentModel = r.judgment_model
      let judgmentEffort = r.judgment_effort
      const judgSplit = splitEffort(judgmentModel)
      if (judgSplit) {
        judgmentModel = judgSplit.base
        if (!judgmentEffort) judgmentEffort = judgSplit.effort
      }

      update.run(
        defaultModel,
        defaultEffort,
        defaultModelsJson,
        modelRoutesJson,
        gradingModel,
        gradingEffort,
        summarisingModel,
        judgmentModel,
        judgmentEffort,
        r.id
      )
    }
  },
  // 83 - title summaries are a model/effort pair, like every other purpose (t663).
  //
  // Old selectable model-table rows predate per-row effort and stored null. A null can no longer
  // name a row on a model that offers levels: preserve the operator's model but make the neutral,
  // explicit `medium` choice (or the middle declared level where medium is absent).
  (conn) => {
    if (!hasColumn(conn, 'workers', 'summarising_effort')) {
      conn.exec('alter table workers add column summarising_effort text;')
    }
    const modelForAdapter: Record<string, string> = {
      'claude-code': 'anthropic.subscription.2026-08',
      'antigravity-cli': 'google.antigravity.2026-08',
      'openai-compatible': 'openai.codex.2026-08',
      'muse-code': 'meta.muse.2026-09'
    }
    const effortFor = (adapterId: string, model: string | null): string | null => {
      if (!model) return null
      const id = modelForAdapter[adapterId]
      if (!id) return null
      const levels = costModel(id).modelSpec(model)?.effort_levels ?? []
      if (levels.length === 0) return null
      return levels.includes('medium') ? 'medium' : (levels[Math.floor(levels.length / 2)] ?? null)
    }
    const rows = conn.prepare('select id, adapter_id, summarising_model, summarising_effort, model_routes_json from workers').all() as Array<{
      id: string; adapter_id: string; summarising_model: string | null; summarising_effort: string | null; model_routes_json: string | null
    }>
    const update = conn.prepare('update workers set summarising_effort = ?, model_routes_json = ? where id = ?')
    for (const row of rows) {
      let routesJson = row.model_routes_json
      try {
        const routes = routesJson ? JSON.parse(routesJson) as Array<{ model: string; effort: string | null }> : null
        if (routes) {
          let changed = false
          const seen = new Set<string>()
          const deduped: typeof routes = []
          for (const route of routes) {
            if (route.effort === null) {
              const effort = effortFor(row.adapter_id, route.model)
              if (effort) { route.effort = effort; changed = true }
            }
            const key = `${route.model}:${route.effort ?? ''}`
            if (seen.has(key)) { changed = true; continue }
            seen.add(key)
            deduped.push(route)
          }
          if (changed) routesJson = JSON.stringify(deduped)
        }
      } catch {
        // A malformed legacy table is left to the normal reader rather than blocking startup.
      }
      update.run(row.summarising_effort ?? effortFor(row.adapter_id, row.summarising_model), routesJson, row.id)
    }
  },
  // 84 - delegation from any task (t704). One row per `task_split` a work task or conversation
  // filed: the caller, the pieces, whether a person's `/delegate` asked for it, and when the caller
  // was told they had all settled. ⛔ `reported_at` is the ask recorded with its evidence — the
  // settle listener writes it *before* waking the caller, so a second settle cannot wake it twice.
  // ⚠️ `if not exists`, like migrations 39/45/46: `versionBefore` rewinds and replays.
  `create table if not exists delegations (
    id text primary key,
    task_id text not null references tasks(id),
    child_ids_json text not null,
    requested integer not null default 0,
    created_at integer not null,
    reported_at integer
  );
  create index if not exists delegations_task on delegations(task_id);`,
  // 85 - commits a task was once recorded as landing and was shown not to own (t734). t731's landing
  // moved nothing and recorded t729's `ab96d6f5` as its own; a sweep found 19 tasks carrying another
  // task's commits. ⛔ A row here is what stops `salvageLandedCommits` — which re-reads every *"Landed
  // as <sha>"* thread line on every boot — from writing the same false attribution straight back.
  // ⚠️ `if not exists`, like 84: `versionBefore` rewinds and replays.
  `create table if not exists disowned_commits (
    task_id text not null references tasks(id) on delete cascade,
    sha text not null,
    reason text not null,
    disowned_at integer not null,
    primary key (task_id, sha)
  );`,
  // 86 - a project can be deleted from the sidebar or Project Settings (t906). ⛔ Soft: the row
  // stays, because tasks, runs and landings name it and `getProject` must still answer for them.
  // A deleted project is in no list; adding its folder again restores it, history and all.
  // ⚠️ Guarded by `hasColumn`: `versionBefore` rewinds `user_version` and replays.
  (conn) => {
    if (!hasColumn(conn, 'projects', 'deleted_at')) {
      conn.exec(`alter table projects add column deleted_at integer`)
    }
  },
  // 87 - the provider failing an account's last turn (t961), so a worker's status can say
  // *unavailable since* instead of *ready* while every turn bounces. ⛔ Not health: health is a
  // dispatch gate and an outage never is. ⚠️ Guarded by `hasColumn`: `versionBefore` replays.
  (conn) => {
    if (!hasColumn(conn, 'workers', 'outage_json')) {
      conn.exec(`alter table workers add column outage_json text`)
    }
  },
  // 88 - where a project's scratchpad lives, when it is not the private default (t994). `path` is
  // relative to the project root; no row is `<data dir>/scratchpads/<id>.md`. ⛔ This install only:
  // never `project.json`, which is committed. ⚠️ `if not exists`: `versionBefore` replays.
  `create table if not exists scratchpads (
    project_id text primary key references projects(id),
    path text not null,
    updated_at integer not null
  );`,
  // 89 - GPT 6.1 Sol replaces GPT 6 Sol as a Codex worker's default model.
  //
  // codex-cli 0.162.1 lists `gpt-6.1-sol` at priority 1 and keeps `gpt-6-sol` below it, so this is
  // a succession, not a retirement: only the stored *default* moves. ⛔ The model table
  // (`model_routes_json`) and the grading, summarising and judgment choices are the operator's own
  // and stay as written; a `gpt-6-sol` row is still a valid pick. `default_effort` carries over
  // because both models declare the same six levels. ⚠️ Replay-safe: after one pass no row
  // matches. A worker whose plan does not list the new model is refused at filing with the usual
  // *does not offer* message until its next identity refresh reads the CLI's cache.
  `update workers
      set default_model = 'gpt-6.1-sol'
    where adapter_id = 'openai-compatible'
      and default_model = 'gpt-6-sol';`,
  // 90 - model tags replace the single capability class (t1042, plan t1024).
  //
  // Every stored worker row becomes a pair carrying `tags` — its *effective* class as one tag, the
  // override or else the built-in for its model, so an old `high` row is still `High` and routes
  // exactly where it did. ⛔ Only rows that exist are rewritten: a worker with no `model_routes_json`
  // stays null and so stays out of Auto Model; this must never opt an untouched table in. Task
  // constraints, a task's piece defaults and a quota warning's redirect carry the class as
  // `modelClass` / `reassignModelClass`; each becomes the one-tag requirement `modelTags` /
  // `reassignModelTags`. No custom tag is ever inferred. ⚠️ Replay-safe: a rewritten value has no
  // class key left to match, a row that already has `tags` keeps exactly those, and the `like` only
  // selects rows that still need it. `versionBefore` replays this.
  (conn) => {
    const rewrite = (table: string, id: string, column: string, value: string): void => {
      conn.prepare(`update ${table} set ${column} = ? where id = ?`).run(value, id)
    }
    const workerRows = conn
      .prepare("select id, model_routes_json from workers where model_routes_json like '%odelClass%'")
      .all() as Array<{ id: string; model_routes_json: string }>
    for (const w of workerRows) {
      try {
        rewrite('workers', w.id, 'model_routes_json', JSON.stringify(readRoutes(JSON.parse(w.model_routes_json))))
      } catch {
        // A malformed legacy table is left to the normal reader rather than blocking startup.
      }
    }
    const upgrade = (json: string, classKey: string, tagsKey: string): string => {
      const value = upgradeLegacyClass(JSON.parse(json) as object, classKey, tagsKey) as Record<string, unknown>
      const nested = value.pieceConstraints
      if (nested && typeof nested === 'object') value.pieceConstraints = upgradeLegacyClass(nested, classKey, tagsKey)
      return JSON.stringify(value)
    }
    const taskRows = conn
      .prepare(
        `select id, constraints_json, child_defaults_json, quota_preempt_json from tasks
          where constraints_json like '%odelClass%' or child_defaults_json like '%odelClass%'
             or quota_preempt_json like '%odelClass%'`
      )
      .all() as Array<{
      id: string
      constraints_json: string
      child_defaults_json: string | null
      quota_preempt_json: string | null
    }>
    for (const t of taskRows) {
      try {
        if (t.constraints_json?.includes('odelClass')) {
          rewrite('tasks', t.id, 'constraints_json', upgrade(t.constraints_json, 'modelClass', 'modelTags'))
        }
        if (t.child_defaults_json?.includes('odelClass')) {
          rewrite('tasks', t.id, 'child_defaults_json', upgrade(t.child_defaults_json, 'modelClass', 'modelTags'))
        }
        if (t.quota_preempt_json?.includes('odelClass')) {
          rewrite(
            'tasks',
            t.id,
            'quota_preempt_json',
            upgrade(t.quota_preempt_json, 'reassignModelClass', 'reassignModelTags')
          )
        }
      } catch {
        // An unreadable blob is read as absent by the same readers; it cannot block a start.
      }
    }
  },
  // 91 - a display cache, never authority to spend a review turn (t1043).
  `create table if not exists review_range_cache (
     task_id text primary key references tasks(id) on delete cascade,
     fingerprint text not null,
     ok integer not null,
     reason text not null,
     checked_at integer not null
   );`,
  // 92 - what answering a question should *do*, kept with the question (t1137).
  //
  // A `warmstart-agent` helper call cannot wait on a person, so its approval cards are filed and
  // the run ends: a `request_directory` grant is applied when the operator answers, and an approved
  // `task_split` is filed when the resumed agent names the card. Both need what was asked for —
  // the path, the pieces — after the call that asked has gone. ⚠️ Nullable, and null on every
  // ordinary question. Guarded by `hasColumn`: `versionBefore` replays.
  (conn) => {
    if (!hasColumn(conn, 'questions', 'action_json')) {
      conn.exec(`alter table questions add column action_json text`)
    }
  },
  // 93 - replace rejected Antigravity Claude 4.6 worker choices (t1239).
  // agy 1.4.5's model list (2026-10-24) offers Claude 5.5 with explicit effort.
  // Only worker configuration moves; task pins and historical runs/sessions keep their evidence.
  (conn) => {
    const replacements = new Map([
      ['claude-sonnet-4-6', 'claude-sonnet-5-5'],
      ['claude-opus-4-6-thinking', 'claude-opus-5-5']
    ])
    for (const [oldModel, newModel] of replacements) {
      for (const purpose of ['default', 'grading', 'summarising', 'judgment']) {
        conn.prepare(`update workers
          set ${purpose}_model = ?, ${purpose}_effort = coalesce(${purpose}_effort, 'medium')
          where adapter_id = 'antigravity-cli' and ${purpose}_model = ?`).run(newModel, oldModel)
      }
    }
    const rows = conn.prepare(`select id, default_models_json, model_routes_json
      from workers where adapter_id = 'antigravity-cli'`).all() as Array<{
      id: string; default_models_json: string | null; model_routes_json: string | null
    }>
    for (const row of rows) {
      if (row.default_models_json) {
        const defaults = JSON.parse(row.default_models_json) as Record<string, string | null>
        let changed = false
        for (const [pool, model] of Object.entries(defaults)) {
          const replacement = model ? replacements.get(model) : undefined
          if (replacement) {
            defaults[pool] = replacement
            changed = true
          }
        }
        if (changed) conn.prepare('update workers set default_models_json = ? where id = ?')
          .run(JSON.stringify(defaults), row.id)
      }
      if (row.model_routes_json) {
        const routes = JSON.parse(row.model_routes_json) as Array<{ model: string; effort: string | null }>
        let changed = false
        for (const route of routes) {
          const replacement = replacements.get(route.model)
          if (replacement) {
            route.model = replacement
            route.effort ??= 'medium'
            changed = true
          }
        }
        if (changed) conn.prepare('update workers set model_routes_json = ? where id = ?')
          .run(JSON.stringify(routes), row.id)
      }
    }
  },
  // Operator-provided subscription price, snapshotted for each new run.
  (conn) => {
    if (!hasColumn(conn, 'workers', 'pricing_override_json')) conn.exec('alter table workers add column pricing_override_json text')
    if (!hasColumn(conn, 'runs', 'pricing_override_json')) conn.exec('alter table runs add column pricing_override_json text')
  },
  // 95 - Gemini 4 Hydrogen (High) replaces Gemini 3.8 Flash as Antigravity worker default model (t1346).
  //
  // agy 1.5.7 offers `gemini-4-hydrogen` with selectable effort (`low`|`medium`|`high`|`xhigh`).
  // Hydrogen (High) is the new default model. Worker defaults on `gemini-3.8-flash` move to
  // `gemini-4-hydrogen` with effort `high`, and `default_models_json` updates its `gemini` pool entry.
  (conn) => {
    conn.prepare(`update workers
      set default_model = 'gemini-4-hydrogen', default_effort = 'high'
      where adapter_id = 'antigravity-cli'
        and default_effort is null
        and (default_model = 'gemini-3.8-flash' or (default_model is null and default_models_json is not null))`).run()
    const rows = conn.prepare(`select id, default_models_json
      from workers where adapter_id = 'antigravity-cli' and default_models_json is not null`).all() as Array<{
      id: string; default_models_json: string
    }>
    for (const row of rows) {
      const defaults = JSON.parse(row.default_models_json) as Record<string, string | null>
      if (defaults.gemini === 'gemini-3.8-flash') {
        defaults.gemini = 'gemini-4-hydrogen'
        conn.prepare('update workers set default_models_json = ? where id = ?')
          .run(JSON.stringify(defaults), row.id)
      }
    }
  },
  // 96: VCS migration history (`vcsmigration.ts`)
  `
    create table if not exists vcs_migrations (
      id text primary key,
      project_id text not null references projects(id) on delete cascade,
      from_vcs text not null check (from_vcs in ('git', 'jj')),
      to_vcs text not null check (to_vcs in ('git', 'jj')),
      status text not null check (status in ('completed', 'rolled_back')),
      started_at integer not null,
      finished_at integer not null,
      detail_json text not null
    );
    create index if not exists vcs_migrations_project on vcs_migrations (project_id, finished_at desc);
  `,
  // 97: Subtask progress brief alarms (`subtaskbrief.ts`)
  `
    create table if not exists delegation_brief_alarms (
      task_id text primary key references tasks(id) on delete cascade,
      enabled integer not null default 1,
      interval_minutes integer not null default 30,
      early_on_settle integer not null default 1,
      last_brief_at integer,
      next_brief_at integer not null,
      reported_settled_json text not null default '[]',
      created_at integer not null,
      updated_at integer not null
    );
    create index if not exists delegation_brief_alarms_due on delegation_brief_alarms (enabled, next_brief_at);
  `,
  // 98: Track follow-up messages explicitly queued mid-turn (`task.message { delivery: 'queue' }`)
  // so turn-end handlers distinguish user-queued replies from prior retry/resolution messages.
  // ⚠️ Guarded by `hasColumn`: `versionBefore` rewinds `user_version` and replays.
  (conn) => {
    if (!hasColumn(conn, 'task_messages', 'queued')) {
      conn.exec(`alter table task_messages add column queued integer not null default 0`)
    }
  },
  // 99: Named custom orchestrator presets per worker (`orchestrator_presets_json`, t1451).
  // ⚠️ Guarded by `hasColumn`: `versionBefore` rewinds `user_version` and replays.
  (conn) => {
    if (!hasColumn(conn, 'workers', 'orchestrator_presets_json')) {
      conn.exec(`alter table workers add column orchestrator_presets_json text`)
    }
  },
  // 100: Keep queued follow-up prompts (`queued = 1`) ordered after the turn they waited behind,
  // even once `markDelivered` sets `delivered_at` and clears `queued` (t1464).
  // ⚠️ Guarded by `hasColumn`: `versionBefore` rewinds `user_version` and replays.
  (conn) => {
    if (!hasColumn(conn, 'task_messages', 'sort_order')) {
      conn.exec(`alter table task_messages add column sort_order integer`)
    }
  },
  // 101: Remove legacy `draft` task status (t1608). Existing drafts rest at `paused_user` so
  // historical rows never auto-dispatch on upgrade, and `cancel_json.restingState` is rewritten
  // to `paused_user` to match the narrowed `RestingState` union. Replay-safe.
  (conn) => {
    conn
      .prepare(
        `update tasks
            set status = 'paused_user',
                hold_reason = coalesce(hold_reason, 'Draft status was removed — resume to queue this task')
          where status = 'draft'`
      )
      .run()
    const cancelled = conn
      .prepare(`select id, cancel_json from tasks where cancel_json is not null`)
      .all() as Array<{ id: string; cancel_json: string }>
    const updateCancel = conn.prepare(`update tasks set cancel_json = ? where id = ?`)
    for (const r of cancelled) {
      try {
        const parsed = JSON.parse(r.cancel_json) as Record<string, unknown> | null
        if (parsed && typeof parsed === 'object' && parsed.restingState === 'draft') {
          updateCancel.run(JSON.stringify({ ...parsed, restingState: 'paused_user' }), r.id)
        }
      } catch {
        // Leave unparseable historical blobs untouched.
      }
    }
  }
]

/**
 * How many migrations this build carries, which is the `user_version` a current database is at.
 *
 * ⛔ Exported so a test can rewind to "just before the last one" without hard-coding its number.
 * `sessionstate.test.ts` drives the repair migration by rewinding and reopening — the only way to
 * exercise the SQL that actually ships rather than a copy of it — and a literal there would quietly
 * become a test of whichever migration somebody adds next.
 */
export const MIGRATION_COUNT = MIGRATIONS.length

/**
 * The `user_version` to rewind to in order to run a particular migration again.
 *
 * ⛔ **Found by its own text, not by counting from either end.** A test that re-runs a data repair
 * has to name *which* migration it means, and both obvious ways of doing that go stale: an index
 * typed in as a number turns into a test of somebody else's migration the moment one is inserted,
 * and `MIGRATION_COUNT - 1` — "the last one" — turns into a test of somebody else's migration the
 * moment one is appended. Measured on 2026-09-01: two branches added a migration 27 in parallel,
 * the rebase made the repair 27 and an index migration 28, and `MIGRATION_COUNT - 1` quietly began
 * re-running the indexes and asserting the repair's outcome.
 *
 * Returns the index *before* the matching migration, which is exactly the `user_version` that makes
 * `migrate()` run it and nothing earlier. Throws rather than returning -1: a fragment that matches
 * nothing means the test is pinning a migration that no longer exists, and silently rewinding to 0
 * would try to re-create every table.
 */
export function versionBefore(fragment: string): number {
  // ⚠️ A function migration is searched by its own source. `Function.prototype.toString` returns
  // the body verbatim, comments included, so a migration that has to be a function to be
  // replay-safe is still nameable by a test — which the string-only version quietly was not.
  const index = MIGRATIONS.findIndex((m) =>
    (typeof m === 'string' ? m : m.toString()).includes(fragment)
  )
  if (index < 0) throw new Error(`no migration contains ${JSON.stringify(fragment)}`)
  return index
}

let handle: DatabaseSync | null = null

export function openDb(path = paths.db): DatabaseSync {
  ensureDir(dirname(path))
  const db = new DatabaseSync(path)
  db.exec('pragma journal_mode = wal')
  db.exec('pragma synchronous = normal')
  db.exec('pragma foreign_keys = on')
  migrate(db)
  handle = db
  repointIsolationRoots(db)
  describeDb(db, path)
  return db
}

/**
 * Say which file this is and what was in it, once, at open.
 *
 * ⛔ **The one line that settles "is the fleet gone".** 2026-09-10 cost a day to the question of
 * which database the running daemon had opened: an agent measuring `%APPDATA%\warmstart` from inside
 * the Claude desktop app was reading a *container's* copy of it, every measurement correct and every
 * one about the wrong file, while the operator looked at a populated fleet and was told it was empty.
 * Nothing in the log named the path, so there was no way to tell the two apart from the evidence.
 * The fix is not a better measurement, it is the daemon stating its own premise.
 *
 * ⚠️ `size` is the main file only. Writes land in the `-wal` sidecar first, so a busy database can
 * report a smaller number here than its bytes on disk - this is for telling two files apart, not for
 * accounting. An unreadable stat is reported as `size unknown` rather than throwing: a log line may
 * never be the reason a daemon fails to open its store.
 */
function describeDb(conn: DatabaseSync, path: string): void {
  const count = (table: string): number =>
    (conn.prepare(`select count(*) as n from ${table}`).get() as { n: number }).n
  let size = 'unknown'
  try {
    size = `${Math.round(statSync(path).size / 1024)} KB`
  } catch {
    // Reported as unknown below.
  }
  log.info(
    `opened ${path} (${size}): ${count('workers')} worker(s), ${count('projects')} project(s), ` +
      `${count('tasks')} task(s), ${count('runs')} run(s)`
  )
}

/**
 * Fix worker paths left behind by a data-directory rename.
 *
 * ⛔ `isolation_root` is stored absolute, so moving the data directory would otherwise point every
 * worker at a path that no longer exists - and an isolation root is where a vendor CLI keeps that
 * account's credential. The move happens in paths.ts before this database is even open; this is the
 * other half of it.
 *
 * ⚠️ **Every previous root, not just the last one.** There have been two renames
 * (`agentyard` -> `warmstart` -> `warmstart`), and an install that skipped a release
 * carries rows written under either older name. Checking only the newest legacy root would leave the
 * oldest installs - exactly the ones with the most history to lose - pointing at nothing.
 *
 * ⚠️ Prefix-matched against *legacy* roots only, and skipped entirely for a root the user chose by
 * hand with `WARMSTART_DATA_DIR`. A worker whose root the user picked is theirs, wherever it lives,
 * and must not be rewritten.
 */
export function repointIsolationRoots(conn: DatabaseSync): void {
  const current = dataDir()
  const update = conn.prepare('update workers set isolation_root = ? where id = ?')
  for (const legacy of legacyDataDirs()) {
    if (legacy === current) continue
    const stale = conn
      .prepare('select id, isolation_root from workers where isolation_root like ?')
      .all(`${legacy}${sep}%`) as { id: string; isolation_root: string }[]
    if (stale.length === 0) continue
    for (const w of stale) {
      update.run(join(current, w.isolation_root.slice(legacy.length + 1)), w.id)
    }
    log.info(`repointed ${stale.length} worker isolation root(s) from ${legacy} to ${current}`)
  }
}

export function db(): DatabaseSync {
  if (!handle) throw new Error('database not open')
  return handle
}

export function closeDb(): void {
  handle?.close()
  handle = null
}

function migrate(conn: DatabaseSync): void {
  const row = conn.prepare('pragma user_version').get() as { user_version: number } | undefined
  const current = row?.user_version ?? 0
  if (current > MIGRATIONS.length) {
    // A newer build has already been here. Refusing beats silently corrupting its data.
    throw new Error(
      `database schema v${current} is newer than this build understands (v${MIGRATIONS.length}). ` +
        'Upgrade Warmstart, or point WARMSTART_DATA_DIR somewhere else.'
    )
  }
  if (current >= MIGRATIONS.length) return
  if (current === 0) {
    conn.exec('begin')
    try {
      for (let v = 0; v < MIGRATIONS.length; v++) {
        const migration = MIGRATIONS[v]
        if (!migration) continue
        if (typeof migration === 'string') conn.exec(migration)
        else migration(conn)
      }
      conn.exec(`pragma user_version = ${MIGRATIONS.length}`)
      conn.exec('commit')
    } catch (err) {
      conn.exec('rollback')
      throw err
    }
    log.info(`migrated database v0 -> v${MIGRATIONS.length}`)
    return
  }
  for (let v = current; v < MIGRATIONS.length; v++) {
    const migration = MIGRATIONS[v]
    if (!migration) continue
    conn.exec('begin')
    try {
      if (typeof migration === 'string') conn.exec(migration)
      else migration(conn)
      conn.exec(`pragma user_version = ${v + 1}`)
      conn.exec('commit')
    } catch (err) {
      conn.exec('rollback')
      throw err
    }
  }
  log.info(`migrated database v${current} -> v${MIGRATIONS.length}`)
}

/** `node:sqlite` returns null-prototype rows; this makes them ordinary objects for the rest of the code. */
export function rows<T>(list: unknown[]): T[] {
  return list.map((r) => ({ ...(r as object) }) as T)
}

export function row<T>(value: unknown): T | null {
  return value == null ? null : ({ ...value } as T)
}
