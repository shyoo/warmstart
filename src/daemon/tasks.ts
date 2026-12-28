import { randomBytes, randomUUID } from 'node:crypto'
import { isOrchestratorModelId } from '@shared/orchestrator.js'
import {
  PRIORITY_ORDER,
  ROOT_MANDATE,
  taskTypeLabel,
  readDebateState,
  statusesForViews,
  viewForStatus,
  type Budget,
  type ChildDefaults,
  type DebateState,
  type DependencyRequirement,
  type FinishPolicy,
  type Mandate,
  type MandateOperation,
  type Objective,
  type Principal,
  type Priority,
  type Project,
  type Run,
  type RunKind,
  type RunOutcome,
  type RunQuota,
  type Task,
  type TaskConstraints,
  type TaskKind,
  type MessageEvent,
  type TaskMessage,
  type TaskPage,
  type ProjectActivity,
  DERIVED_TASK_SORTS,
  TASK_STATUS_SORT_RANK,
  hasPendingSchedule,
  isLiveActivityStatus,
  projectTrunkOnly,
  projectUsesGitBranches,
  type TaskSort,
  type TaskStatus,
  type TaskView,
  type Vcs
} from '@shared/tasks.js'
export { projectUsesGitBranches }
export type { Vcs }
import { asTierTag, cleanTags, upgradeLegacyClass } from '@shared/modeltags.js'
import type { DelegationPolicyInput } from '@shared/protocol.js'
import { timingForRuns, timingForTasks, ZERO_TIMING, type ActiveTiming } from './activetime.js'
import { attachmentsFor, bindAttachments } from './attachments.js'
import { db, row, rows } from './db.js'
import { costModel } from './costmodel.js'
import { bumpPricingEpoch, priceForRun, priceForTask, subscriptionOf } from './price.js'
import { emit } from './events.js'
import { log } from './log.js'
import { getProject } from './projects.js'
import { branchNameFor, branchTitleFor } from './worktrees.js'
import { consumeRunActivity, hasTrackedActivity, lastActivityAt, markThreadMessage } from './activity.js'

/**
 * Tasks.
 *
 * A task is a **thread of work with an assignee**, not a prompt: it carries a conversation,
 * dependencies, a schedule, resource requirements, an authority and a budget.
 *
 * Any principal can file one - you, the controller, or an agent mid-run - which is the loop that
 * makes this useful and also the thing that could run away. It is bounded **by construction rather
 * than by heuristics**: mandates narrow with every generation, budgets are inherited *shares* so a
 * subtree cannot outspend its root, fan-out is capped, cycles are rejected on the edge that would
 * create them, and near-duplicates are merged at admission.
 */

const NEAR_DUPLICATE_WINDOW_MS = 6 * 60 * 60 * 1000

interface TaskRow {
  id: string
  seq: number
  project_id: string | null
  title: string
  title_summary: string | null
  kind: string
  status: string
  priority: string
  created_by_json: string
  parent_task_id: string | null
  lineage_depth: number
  assignee: string | null
  assignee_hint: string | null
  last_run_worker_id?: string | null
  last_run_model?: string | null
  last_run_effort?: string | null
  grading_worker_id?: string | null
  manual_review_count?: number | null
  mandate_json: string
  budget_json: string
  not_before: number | null
  deadline: number | null
  requires_json: string
  constraints_json: string
  verification: string
  finish_policy: string
  session_sharing: string
  completion_mode: string
  workspace_mode?: string | null
  auto_compact: string
  objective_json: string | null
  finish_asked_at: number | null
  conflict_asked_at: number | null
  resolve_retry_asked_at: number | null
  preemptible: number
  est_tokens: number | null
  cancel_json: string | null
  handoff_note: string | null
  hold_reason: string | null
  hold_until: number | null
  quota_override_until: number | null
  quota_preempt_json: string | null
  branch: string | null
  branch_unit: number | null
  land_after_turn: string | null
  landing_target: string | null
  child_defaults_json: string | null
  debate_json: string | null
  landed_base_sha: string | null
  landed_head_sha: string | null
  quality_review_id: string | null
  quality_review_score: number | null
  quality_review_count: number
  quality_review_at: number | null
  quality_reviewer: string | null
  stats_excluded: number | null
  non_gradable: number | null
  deleted_at: number | null
  created_at: number
  updated_at: number
  first_run_at: number | null
  last_run_ended_at: number | null
}

/**
 * Every read of a task, so a task always knows when work on it started and stopped.
 *
 * ⛔ Two correlated subqueries rather than two columns on `tasks`. Duration is a fact about the
 * *runs*, and a copy on the task would be one more thing to keep in step with them - the class of
 * bug migration 5 already had to repair once, on counters that only ever added.
 *
 * ⚠️ `last_run_ended_at` reads the **latest** run's `ended_at`, not `max(ended_at)`. `max` skips
 * nulls, so a task whose newest attempt is still running would inherit the end time of the attempt
 * before it and render as finished while it was working.
 *
 * ⛔ `kind = 'work'` on all four, and this is the answer to *"who did this task"*. A quality review
 * is a run on the task by a **different agent** (that is the whole point of it), so without the
 * filter a reviewed task reports the *reviewer's* model as its own and the Worker column starts
 * lying on every reviewed row — quietly, and only after somebody presses the review button.
 */
const TASK_SELECT = `
  select t.*,
    (select min(started_at) from runs r where r.task_id = t.id and r.kind = 'work') as first_run_at,
    (select r.ended_at from runs r where r.task_id = t.id and r.kind = 'work'
      order by r.started_at desc limit 1) as last_run_ended_at,
    (select r.worker_id from runs r where r.task_id = t.id and r.kind = 'work'
      order by r.started_at desc limit 1) as last_run_worker_id,
    (select r.model from runs r where r.task_id = t.id and r.kind = 'work'
      order by r.started_at desc limit 1) as last_run_model,
    (select s.effort from runs r left join sessions s on s.id = r.session_id where r.task_id = t.id and r.kind = 'work'
      order by r.started_at desc limit 1) as last_run_effort,
    (select q.reviewer_worker_id from quality_reviews q
      where q.task_id = t.id and q.status = 'pending'
      order by q.created_at desc limit 1) as grading_worker_id,
    (select count(*) from manual_reviews m where m.task_id = t.id) as manual_review_count
  from tasks t`

/**
 * ⛔ **The timing is passed in, never computed here.** Active time needs the task's runs and every
 * question and approval raised during them; deriving it inside a per-row mapper would be the N+1
 * that `first_run_at`'s correlated subquery exists to avoid, on the list that re-renders on every
 * daemon event. `toTasks` batches it into two queries for any number of rows.
 *
 * ⚠️ The default is `ZERO_TIMING` — an honest "not measured" for the one caller that maps a row
 * purely to answer a routing predicate, and which never shows a duration. Anything an operator
 * reads must go through `toTasks`.
 */
/**
 * The money half of a budget, folded over the task's runs.
 *
 * ⛔ Attached on read and never written back. `creditTurn` writes the two token fields by name for
 * exactly this reason — round-tripping a derived total through `budget_json` would freeze an
 * estimate that is supposed to move when a parallel run is discovered.
 *
 * ⚠️ `spentUsdPartial` is the difference between "this task cost $0.10" and "this task cost at
 * least $0.10": true whenever any of its runs could not be priced at all.
 *
 * ⛔ `spentListUsd` rides along and is **not** part of `spentUsd` — it is what the task would have
 * cost on a market-rated API, which is a different question from what it cost. `spentOverageUsd`
 * *is* part of `spentUsd`: the share of it that a vendor billed directly rather than amortised out
 * of the subscription. See `RunPrice` and daemon/price.ts.
 */
function withPrice(budget: Budget, taskId: string): Budget {
  const price = priceForTask(taskId)
  if (!price) {
    return {
      ...budget,
      spentUsd: null,
      spentUsdEstimated: false,
      spentUsdPartial: false,
      spentOverageUsd: null,
      spentListUsd: null
    }
  }
  return {
    ...budget,
    spentUsd: price.usd,
    spentUsdEstimated: price.estimated,
    spentUsdPartial: price.partial,
    spentOverageUsd: price.overageUsd,
    spentListUsd: price.listUsd
  }
}

function toTask(r: TaskRow, timing: ActiveTiming = ZERO_TIMING): Task {
  return {
    id: r.id,
    seq: r.seq,
    projectId: r.project_id,
    title: r.title,
    // ⚠️ Null on every row written before migration 29, and on every task the controller has never
    // been asked about. The renderer reads that as "show the title", not as missing data.
    titleSummary: r.title_summary ?? null,
    kind: (r.kind as TaskKind) ?? 'work',
    status: r.status as TaskStatus,
    priority: r.priority as Priority,
    createdBy: JSON.parse(r.created_by_json) as Principal,
    parentTaskId: r.parent_task_id,
    lineageDepth: r.lineage_depth,
    assignee: r.assignee,
    assigneeHint: r.assignee_hint,
    mandate: JSON.parse(r.mandate_json) as Mandate,
    budget: withPrice(JSON.parse(r.budget_json) as Budget, r.id),
    dependsOn: dependenciesOf(r.id),
    notBefore: r.not_before,
    deadline: r.deadline,
    requires: JSON.parse(r.requires_json) as Task['requires'],
    constraints: upgradeLegacyClass(JSON.parse(r.constraints_json) as TaskConstraints),
    verification: r.verification as Task['verification'],
    // ⚠️ Coalesced rather than trusted. A row written before migration 9 has no value, and `inherit`
    // is the honest reading of a task that has never expressed a preference.
    finishPolicy: (r.finish_policy || 'inherit') as Task['finishPolicy'],
    sessionSharing: (r.session_sharing || 'inherit') as Task['sessionSharing'],
    completionMode: (r.completion_mode || 'inherit') as Task['completionMode'],
    workspaceMode: (r.workspace_mode === 'trunk' || r.workspace_mode === 'worktree'
      ? r.workspace_mode
      : 'inherit'),
    // ⚠️ Coalesced for the same reason as the three above: a row written before migration 32
    // carries no value, and `inherit` is the honest reading of a task that never expressed one.
    autoCompact: (r.auto_compact || 'inherit') as Task['autoCompact'],
    objective: r.objective_json ? (JSON.parse(r.objective_json) as Task['objective']) : 'inherit',
    finishAskedAt: r.finish_asked_at,
    conflictAskedAt: r.conflict_asked_at,
    resolveRetryAskedAt: r.resolve_retry_asked_at,
    preemptible: r.preemptible === 1,
    estTokens: r.est_tokens,
    cancel: r.cancel_json ? (JSON.parse(r.cancel_json) as Task['cancel']) : null,
    handoffNote: r.handoff_note,
    holdReason: r.hold_reason,
    holdUntil: r.hold_until,
    quotaOverrideUntil: r.quota_override_until,
    quotaPreemptWarning: r.quota_preempt_json
      ? upgradeLegacyClass(JSON.parse(r.quota_preempt_json) as NonNullable<Task['quotaPreemptWarning']>, 'reassignModelClass', 'reassignModelTags')
      : null,
    branch: r.branch,
    // ⚠️ `null` reads as 1: every row written before migration 63, which is every task that has
    // never landed twice. See `Task.branchUnit`.
    branchUnit: r.branch_unit ?? 1,
    // ⚠️ Null on every row written before migration 78, and on every task nobody has pressed
    // Commit on. See `Task.landAfterTurn`.
    landAfterTurn: (r.land_after_turn as FinishPolicy | null) ?? null,
    landingTarget: r.landing_target ?? null,
    childDefaults: parseChildDefaults(r.child_defaults_json),
    debate: parseDebate(r.debate_json),
    landedBaseSha: r.landed_base_sha ?? null,
    landedHeadSha: r.landed_head_sha ?? null,
    qualityReviewId: r.quality_review_id ?? null,
    qualityScore: r.quality_review_score ?? null,
    qualityReviewCount: r.quality_review_count ?? 0,
    qualityReviewedAt: r.quality_review_at ?? null,
    qualityReviewer: r.quality_reviewer ?? null,
    qualityManualCount: r.manual_review_count ?? 0,
    gradingWorkerId: r.grading_worker_id ?? null,
    excludedFromStats: r.stats_excluded === 1,
    nonGradable: r.non_gradable === 1,
    firstRunAt: r.first_run_at,
    lastRunEndedAt: r.last_run_ended_at,
    activeMs: timing.activeMs,
    activeSince: timing.activeSince,
    ranOn: r.last_run_worker_id ?? null,
    ranModel: r.last_run_model ?? null,
    ranEffort: isOrchestratorModelId(r.last_run_model) ? null : (r.last_run_effort ?? null),
    deletedAt: r.deleted_at,
    createdAt: r.created_at,
    updatedAt: r.updated_at,
    lastActivityAt: isLiveActivityStatus(r.status as TaskStatus) ? lastActivityAt(r.id) : null
  }
}

/**
 * ⚠️ A malformed blob reads as *no defaults*, never as a throw. This column is written by a form and
 * read on every task load; a task that cannot be listed because its settings did not parse is a
 * worse failure than one that files its pieces on the project's defaults.
 */
function parseChildDefaults(json: string | null): ChildDefaults | null {
  if (!json) return null
  try {
    const parsed = JSON.parse(json) as ChildDefaults | null
    return parsed && typeof parsed === 'object' ? upgradeLegacyClass(parsed) : null
  } catch {
    return null
  }
}

/**
 * ⚠️ Unreadable reads as *no debate*, for the reason `parseChildDefaults` gives: this column is on
 * every task load, and a row that will not parse must still list.
 */
function parseDebate(json: string | null): DebateState | null {
  if (!json) return null
  try {
    return readDebateState(JSON.parse(json))
  } catch {
    return null
  }
}

/** Rows to tasks, with active timing resolved for the whole set in two queries rather than 2N. */
function toTasks(list: TaskRow[]): Task[] {
  const timings = timingForTasks(list.map((r) => r.id))
  return list.map((r) => toTask(r, timings.get(r.id) ?? ZERO_TIMING))
}

function dependenciesOf(taskId: string): string[] {
  return rows<{ depends_on: string }>(
    db().prepare('select depends_on from task_deps where task_id = ?').all(taskId)
  ).map((r) => r.depends_on)
}

export function listTasks(
  opts: { includeDeleted?: boolean; projectId?: string; completedLimit?: number } = {}
): Task[] {
  const clauses: string[] = []
  const args: Array<string | number> = []
  if (!opts.includeDeleted) clauses.push('deleted_at is null')
  if (opts.projectId) {
    clauses.push('project_id = ?')
    args.push(opts.projectId)
  }
  const whereBase = clauses.map((c) => `t.${c}`)
  if (opts.completedLimit === undefined) {
    const where = whereBase.length ? `where ${whereBase.join(' and ')}` : ''
    return toTasks(
      rows<TaskRow>(db().prepare(`${TASK_SELECT} ${where} order by t.created_at asc, t.seq asc`).all(...args))
    )
  }
  const limit = Math.max(0, Math.floor(opts.completedLimit))
  const openWhere = `where ${["t.status not in ('completed', 'cancelled')", ...whereBase].join(' and ')}`
  const openRows = rows<TaskRow>(
    db().prepare(`${TASK_SELECT} ${openWhere} order by t.created_at asc, t.seq asc`).all(...args)
  )
  if (limit === 0) {
    return toTasks(openRows)
  }
  const doneWhere = `where ${["t.status in ('completed', 'cancelled')", ...whereBase].join(' and ')}`
  const doneRows = rows<TaskRow>(
    db()
      .prepare(`${TASK_SELECT} ${doneWhere} order by t.updated_at desc, t.seq desc limit ?`)
      .all(...args, limit)
  )
  const combined = [...openRows, ...doneRows].sort(
    (a, b) => a.created_at - b.created_at || a.seq - b.seq
  )
  return toTasks(combined)
}

/** All non-deleted direct child tasks of a parent, ordered by sequence number ascending. */
export function childTasksOf(parentTaskId: string): Task[] {
  return toTasks(
    rows<TaskRow>(
      db()
        .prepare(`${TASK_SELECT} where t.parent_task_id = ? and t.deleted_at is null order by t.seq asc`)
        .all(parentTaskId)
    )
  )
}

/**
 * The phone's project overview is deliberately a projection of durable task and run records,
 * rather than the live event socket: it remains useful after the phone reconnects.  A task can
 * contribute its filing, current state, and each run boundary; the caller receives only the most
 * recent bounded slice, newest first.
 */
export function projectActivity(projectId: string, limit = 200): ProjectActivity[] {
  const cap = Math.min(Math.max(limit, 1), 200)
  const entries: ProjectActivity[] = []
  for (const task of listTasks({ projectId })) {
    const title = task.titleSummary ?? task.title
    entries.push({ id: `filed:${task.id}`, taskId: task.id, taskSeq: task.seq, title, kind: 'filed', at: task.createdAt })
    if (task.status === 'completed') {
      entries.push({ id: `completed:${task.id}:${task.updatedAt}`, taskId: task.id, taskSeq: task.seq, title, kind: 'completed', at: task.updatedAt, activeMs: task.activeMs, priceUsd: task.budget.spentUsd })
    } else if (task.updatedAt > task.createdAt) {
      entries.push({ id: `status:${task.id}:${task.updatedAt}`, taskId: task.id, taskSeq: task.seq, title, kind: 'status_changed', at: task.updatedAt, status: task.status })
    }
    for (const run of runsFor(task.id)) {
      entries.push({ id: `run-start:${run.id}`, taskId: task.id, taskSeq: task.seq, title, kind: 'run_started', at: run.startedAt })
      if (run.endedAt !== null) entries.push({ id: `run-end:${run.id}`, taskId: task.id, taskSeq: task.seq, title, kind: 'run_finished', at: run.endedAt })
    }
  }
  return entries.sort((a, b) => b.at - a.at || b.taskSeq - a.taskSeq).slice(0, cap)
}

/**
 * How many rows one page holds, whatever it was asked for.
 *
 * ⛔ A bound, not a preference. This is reachable from anything that can call the RPC, and an
 * unbounded page size is a request to serialise the whole table into a websocket frame — the same
 * trap `conversationLimit` exists for. Exported so the clamp is checkable without filing five
 * hundred tasks to observe it.
 */
export function taskPageSize(asked?: number): number {
  return Math.min(Math.max(asked ?? 50, 1), 200)
}

/**
 * Order the columns SQLite cannot see.
 *
 * ⛔ **`null` sorts last in both directions, and that is not the same as sorting as zero.** A task
 * with no price was not free and one with no active time was not instant — `AGENTS.md` says this
 * about every absent number, and a sort is the one place where treating an unknown as a zero puts it
 * confidently at one end of the list. ⚠️ `seq` breaks every tie, in the same direction as the
 * column, so a page over an unchanged set comes back in the same order twice.
 */
function sortDerived(tasks: Task[], sort: TaskSort, asc: boolean): Task[] {
  const value = (t: Task): number | string | null => {
    if (sort === 'took') return t.activeMs > 0 ? t.activeMs : null
    if (sort === 'price') return t.budget.spentUsd ?? null
    if (sort === 'dep') return t.dependsOn.length
    if (sort === 'worker') return t.ranOn ?? t.assignee ?? null
    if (sort === 'kind') return taskTypeLabel(t)
    // `from`: who filed it. The table prints three words for this, and they are what it sorts by.
    return t.createdBy.kind
  }
  const sign = asc ? 1 : -1
  return [...tasks].sort((a, b) => {
    const x = value(a)
    const y = value(b)
    if (x === null && y === null) return (a.seq - b.seq) * sign
    if (x === null) return 1
    if (y === null) return -1
    const diff =
      typeof x === 'string' && typeof y === 'string'
        ? x.localeCompare(y)
        : (x as number) - (y as number)
    return diff !== 0 ? diff * sign : (a.seq - b.seq) * sign
  })
}

const STATUS_SORT_SQL = `case t.status ${Object.entries(TASK_STATUS_SORT_RANK)
  .map(([status, rank]) => `when '${status}' then ${rank}`)
  .join(' ')} else 0 end`

/**
 * One page of tasks, filtered by bucket.
 *
 * ⛔ Filtered and paged **here**, not in the renderer. The list re-fetches on every `task.changed`
 * the fleet emits — which on a working fleet is several a second — and shipping every task in a
 * project across that boundary each time to throw most of them away is a cost that grows with
 * exactly the thing this feature exists to survive.
 *
 * ⚠️ `views: []` means no filter, not "nothing matches". All is the empty selection; see TASK_VIEWS.
 */
export function pageTasks(
  opts: {
    projectId?: string
    includeDeleted?: boolean
    views?: readonly TaskView[]
    sort?: TaskSort
    /** `true` for ascending. Defaults to descending, which is what every column here wants. */
    asc?: boolean
    limit?: number
    offset?: number
    query?: string
  } = {}
): TaskPage {
  const clauses: string[] = []
  const args: Array<string | number> = []
  if (!opts.includeDeleted) clauses.push('t.deleted_at is null')
  if (opts.projectId) {
    clauses.push('t.project_id = ?')
    args.push(opts.projectId)
  }
  const q = opts.query?.trim()
  if (q) {
    const num = /^#?t?(\d+)$/i.exec(q)?.[1]
    if (num) {
      clauses.push('(t.seq = ? or t.title like ? or (t.branch is not null and t.branch like ?))')
      args.push(Number(num), `%${q}%`, `%${q}%`)
    } else {
      clauses.push('(t.title like ? or (t.branch is not null and t.branch like ?))')
      args.push(`%${q}%`, `%${q}%`)
    }
  }
  // ⚠️ The scope every count is taken over: the project, search query and the deleted rule, but never the bucket
  // selection. Built before the status clause is added for exactly that reason.
  const scope = clauses.length ? `where ${clauses.join(' and ')}` : ''
  const scopeArgs = [...args]

  const statuses = statusesForViews(opts.views ?? [])
  if (statuses.length > 0) {
    clauses.push(`t.status in (${statuses.map(() => '?').join(',')})`)
    args.push(...statuses)
  }
  const where = clauses.length ? `where ${clauses.join(' and ')}` : ''

  const total = (
    db().prepare(`select count(*) as n from tasks t ${where}`).get(...args) as { n: number }
  ).n

  // ⛔ `seq` is the tie-break on every sort, never the clock alone. Two tasks filed in the same
  // millisecond - which the plan decomposer does routinely - would otherwise come back in whatever
  // order SQLite felt like, and a pager over an unstable order silently drops and repeats rows
  // between pages.
  const column: Partial<Record<TaskSort, string>> = {
    seq: 't.seq',
    // ⚠️ `nocase`, because a table sorted by title otherwise puts every capitalised prompt above
    // every lower-case one, which reads as two lists rather than one.
    title: 't.title collate nocase',
    status: STATUS_SORT_SQL,
    // ⛔ Nulls last in both directions. An ungraded task is not a task that scored zero, and letting
    // 200 of them head the descending sort would bury the column's whole purpose.
    quality: 't.quality_review_score',
    created: 't.created_at',
    updated: 't.updated_at'
  }
  // ⛔ Validated, not trusted. These params arrive over the RPC and nothing between here and the
  //    socket checks them; an unrecognised value would otherwise fall through to the derived branch
  //    and be ordered by whatever its last `else` happened to be.
  const asked = opts.sort ?? 'updated'
  const sort: TaskSort =
    asked in column || DERIVED_TASK_SORTS.includes(asked) ? asked : 'updated'
  const dir = opts.asc ? 'asc' : 'desc'
  let sql = column[sort]
  const orderArgs: Array<string | number> = []
  if (sort === 'updated' && hasTrackedActivity()) {
    const activeIds = rows<{ id: string }>(
      db().prepare("select id from tasks where status in ('running', 'assigned')").all()
    )
    const live: Array<[string, number]> = []
    for (const { id } of activeIds) {
      const ts = lastActivityAt(id)
      if (ts !== null) live.push([id, ts])
    }
    if (live.length > 0) {
      const branches = live.map(([id, ts]) => {
        orderArgs.push(id, ts, ts)
        return 'when ? then case when ? > t.updated_at then ? else t.updated_at end'
      })
      sql = `case when t.status in ('running', 'assigned') then case t.id ${branches.join(' ')} else t.updated_at end else t.updated_at end`
    }
  }
  // ⛔ `seq` is the tie-break in the same direction as the column, never the clock alone — see above.
  const order = sql
    ? `order by ${sql} ${dir}${sort === 'quality' ? ' nulls last' : ''}, t.seq ${dir}`
    : ''
  const limit = taskPageSize(opts.limit)
  // ⚠️ Clamped although SQLite already tolerates a negative OFFSET by ignoring it. That tolerance is
  // not something to build on, and no test can pin it — a test for this passed with the clamp
  // deleted, so it was removed rather than left standing as coverage nobody had.
  const offset = Math.max(opts.offset ?? 0, 0)

  /**
   * ⛔ **The derived columns are sorted after the rows are built, not by SQLite.** Active time, a
   * price, display type, the dependency count and the account a task last ran on are resolved from
   * loaded tasks; there is no matching SQL `order by`. So the whole filtered set is
   * loaded, ordered, and sliced here. ⚠️ Bounded by the filter the operator is already looking at
   * (242 tasks on this install, one batched timing query and one memoised pricing pass between
   * them), and paid only while a derived header is the chosen sort.
   */
  const tasks = sql
    ? toTasks(
        rows<TaskRow>(
          db().prepare(`${TASK_SELECT} ${where} ${order} limit ? offset ?`).all(...args, ...orderArgs, limit, offset)
        )
      )
    : sortDerived(
        toTasks(rows<TaskRow>(db().prepare(`${TASK_SELECT} ${where}`).all(...args))),
        sort,
        opts.asc === true
      ).slice(offset, offset + limit)

  const counts: Record<TaskView, number> = { active: 0, needs_you: 0, blocked: 0, done: 0, failed: 0 }
  const grouped = rows<{ status: TaskStatus; n: number }>(
    db().prepare(`select t.status, count(*) as n from tasks t ${scope} group by t.status`).all(...scopeArgs)
  )
  for (const g of grouped) {
    const view = viewForStatus(g.status)
    // ⚠️ A status in no bucket is dropped rather than being folded into the nearest one. It would be
    // a status somebody added without touching TASK_VIEWS, and quietly attributing its rows to a
    // bucket that does not contain them would make the chips disagree with the table they filter.
    if (view) counts[view] += g.n
  }

  return { tasks, total, counts }
}

export function getTask(id: string): Task | null {
  const r = row<TaskRow>(db().prepare(`${TASK_SELECT} where t.id = ?`).get(id))
  return r ? (toTasks([r])[0] ?? null) : null
}

/**
 * `getTask`, by the `t<seq>` number the board shows. `seq` is install-wide, so one number names
 * one task — which is what makes it the reference an agent can repeat back over MCP.
 */
export function getTaskBySeq(seq: number): Task | null {
  const r = row<TaskRow>(db().prepare(`${TASK_SELECT} where t.seq = ?`).get(seq))
  return r ? (toTasks([r])[0] ?? null) : null
}

/**
 * `getTask`, for a whole list, in a bounded number of queries rather than one per id.
 *
 * ⛔ **Exists because a caller looped `getTask` over a page of ids.** Each call re-runs
 * `TASK_SELECT`'s five correlated subqueries *and* its own single-id `timingForTasks` — the batching
 * `toTasks` exists for never engages when it is handed one row at a time. `quality.ts`'s review queue
 * did exactly this over every finished task on every 3s poll; this is the batched replacement.
 */
export function getTasksByIds(ids: string[]): Map<string, Task> {
  const out = new Map<string, Task>()
  const unique = Array.from(new Set(ids))
  if (unique.length === 0) return out
  const found: TaskRow[] = []
  for (let i = 0; i < unique.length; i += 400) {
    const chunk = unique.slice(i, i + 400)
    const marks = chunk.map(() => '?').join(', ')
    found.push(...rows<TaskRow>(db().prepare(`${TASK_SELECT} where t.id in (${marks})`).all(...chunk)))
  }
  for (const task of toTasks(found)) out.set(task.id, task)
  return out
}

export function requireTask(id: string): Task {
  const t = getTask(id)
  if (!t) throw new Error(`no task '${id}'`)
  return t
}

function nextSeq(): number {
  const r = db().prepare('select coalesce(max(seq), 0) as n from tasks').get() as { n: number }
  return r.n + 1
}

// ---------------------------------------------------------------------------- mandates

/**
 * Narrow a mandate for a child. ⛔ **Never widens.** A creator cannot grant an operation it does not
 * hold, and depth is spent, not reset - which is what stops a chain of agents from talking itself
 * back up to full authority one hop at a time.
 */
export function narrowMandate(parent: Mandate, requested?: Partial<Mandate>): Mandate {
  const allowed = (requested?.allowed ?? parent.allowed).filter((op) => parent.allowed.includes(op))
  const projectIds: Mandate['projectIds'] = Array.isArray(parent.projectIds)
    ? Array.isArray(requested?.projectIds)
      ? requested.projectIds.filter((id) => parent.projectIds.includes(id))
      : parent.projectIds
    : requested?.projectIds !== undefined
      ? requested.projectIds
      : parent.projectIds
  return {
    allowed,
    projectIds,
    maxLineageDepth: Math.min(requested?.maxLineageDepth ?? parent.maxLineageDepth, parent.maxLineageDepth),
    maxChildren: Math.min(requested?.maxChildren ?? parent.maxChildren, parent.maxChildren)
  }
}

export function mandateAllows(task: Task, op: MandateOperation): boolean {
  return task.mandate.allowed.includes(op)
}

/**
 * A child's budget is a *share* of what the parent has left, not a fresh grant. However many nodes
 * a subtree grows, it cannot spend more than its root was given.
 */
function shareBudget(parent: Budget, share = 0.5): Budget {
  const remaining = Math.max(0, parent.grantedTokens - parent.spentTokens)
  return { grantedTokens: Math.floor(remaining * share), spentTokens: 0 }
}

// ---------------------------------------------------------------------------- creation

export interface CreateTaskInput {
  title: string
  projectId?: string | null
  createdBy?: Principal
  parentTaskId?: string | null
  priority?: Priority
  assigneeHint?: string | null
  dependsOn?: string[]
  notBefore?: number | null
  deadline?: number | null
  requires?: Task['requires']
  constraints?: TaskConstraints
  verification?: Task['verification']
  finishPolicy?: Task['finishPolicy']
  sessionSharing?: Task['sessionSharing']
  completionMode?: Task['completionMode']
  workspaceMode?: Task['workspaceMode']
  objective?: Task['objective']
  autoCompact?: Task['autoCompact']
  preemptible?: boolean
  estTokens?: number | null
  mandate?: Partial<Mandate>
  budgetTokens?: number
  status?: 'paused_user' | 'ready'
  kind?: TaskKind
  prompt?: string
  /** The ref this task's work lands onto. Null/absent takes the project's — see `landingTargetFor`. */
  landingTarget?: string | null
  /** What each piece of a Plan & Split inherits. Only a `plan` task carries one. */
  childDefaults?: ChildDefaults | null
  /** The roster, rounds, exchange rule and verdict. Only a `debate` task carries one. */
  debate?: DebateState | null
  /**
   * This task's work cannot be peer-reviewed, and that is known at the moment it is filed.
   *
   * ⛔ Set by `openDebate` on every seat. `resolveRange` needs commits to grade and a seat has
   * none, so every seat would enter the review queue and fail out of it — which is exactly what
   * migration 51's column exists to prevent, one step earlier than an operator ticking a box.
   */
  nonGradable?: boolean
  /**
   * The share of the parent's remaining budget this child gets, as `1/n`.
   *
   * ⛔ **A split divides equally; `shareBudget`'s halving is for a chain, not a fan.** Evaluated in
   * creation order, halving gives five children 50 / 25 / 12.5 / 6.25 / 3.1% of what the parent had
   * — which is not a division of anything, it is a decay. ⚠️ Moot while human root tasks are created
   * with `grantedTokens: 0`, and still worth being right: the arithmetic is one line and a quiet
   * wrong answer stays wrong.
   */
  budgetShare?: number
  /**
   * ⛔ Set false by `task_split` alone. `findNearDuplicate` merges an agent-filed task whose title
   * matches a live one and returns the **existing** task — inside a split that silently drops a piece
   * of work and leaves the planner waiting on a task belonging to something else entirely.
   */
  mergeDuplicates?: boolean
  /** Images already uploaded through `attachment.create`, bound to this task's first message. */
  attachmentIds?: string[]
  /** Initial delegation policy (on/off plus optional allowed tiers and specific models). */
  delegationPolicy?: DelegationPolicyInput
}

export function mintDelegationToken(): string {
  return `dlg_${randomBytes(12).toString('base64url')}`
}

export function normalizeAllowedTiers(tiers: readonly string[]): string[] {
  return cleanTags(tiers.map(asTierTag))
}

export function normalizeAllowedModels(
  models: ReadonlyArray<{ model: string; effort?: string | null }>
): Array<{ model: string; effort: string | null }> {
  return models
    .filter((m) => m && typeof m.model === 'string' && m.model.trim())
    .map((m) => ({
      model: m.model.trim(),
      effort: typeof m.effort === 'string' && m.effort.trim() ? m.effort.trim() : null
    }))
}

/**
 * A parent whose children are cut from **its** branch and merge back into it.
 *
 * ⛔ Two kinds, one rule. A Plan & Split planner integrates its pieces; a debate organizer that
 * answers *Split the work* does exactly the same thing with exactly the same branch topology, and
 * writing the second case as a separate `if` in `plannerBranchFor`, `createTask` and `validateSplit`
 * is three chances for them to disagree about where a child is cut from. A base and a measurement
 * that disagree is t22, and it reports success.
 */
export function isIntegrationParent(task: Pick<Task, 'kind'> | null | undefined): boolean {
  return task?.kind === 'plan' || task?.kind === 'debate'
}

/**
 * A parent whose children's work has to come back to **it** before it reaches the trunk (`plan` or
 * `debate`). See `docs/landing.md`.
 */
export function integratesChildren(
  task: Pick<Task, 'kind'> | null | undefined
): boolean {
  return isIntegrationParent(task)
}

export function isSplitWork(task: Task): boolean {
  if (!task.parentTaskId) return false
  const parent = getTask(task.parentTaskId)
  return Boolean(parent && parent.projectId === task.projectId && isIntegrationParent(parent))
}

export function plannerBranchFor(project: Project, task: Task): string | null {
  if (isIntegrationParent(task)) {
    return task.branch ?? (projectUsesGitBranches(project) ? branchNameFor(task.seq, branchTitleFor(project, task.title), task.branchUnit) : null)
  }
  if (task.parentTaskId) {
    const parent = getTask(task.parentTaskId)
    if (parent && parent.projectId === task.projectId && isIntegrationParent(parent)) {
      return parent.branch ?? (projectUsesGitBranches(project) ? branchNameFor(parent.seq, branchTitleFor(project, parent.title), parent.branchUnit) : null)
    }
  }
  return null
}

export function createTask(input: CreateTaskInput): Task {
  const title = input.title.trim()
  if (!title) throw new Error('a task needs a title')

  const createdBy: Principal = input.createdBy ?? { kind: 'human' }
  const parent = input.parentTaskId ? requireTask(input.parentTaskId) : null
  const effectiveProjectId = input.projectId ?? parent?.projectId ?? null

  let mandate: Mandate
  let budget: Budget
  let lineageDepth = 0

  if (parent) {
    if (!mandateAllows(parent, 'spawn_tasks')) {
      throw new Error(`task ${parent.seq} has no authority to create tasks`)
    }
    if (Array.isArray(parent.mandate.projectIds)) {
      if (!effectiveProjectId || !parent.mandate.projectIds.includes(effectiveProjectId)) {
        throw new Error(`task ${parent.seq} has no authority to create tasks in that project`)
      }
    }
    lineageDepth = parent.lineageDepth + 1
    if (lineageDepth > parent.mandate.maxLineageDepth) {
      throw new Error(
        `lineage depth ${lineageDepth} exceeds the mandate limit of ${parent.mandate.maxLineageDepth}`
      )
    }
    const activeChildren = countUnsettledChildren(parent.id)
    if (activeChildren >= parent.mandate.maxChildren) {
      throw new Error(`task ${parent.seq} has reached its fan-out cap of ${parent.mandate.maxChildren}`)
    }
    mandate = narrowMandate(parent.mandate, input.mandate)
    budget = shareBudget(parent.budget, input.budgetShare ?? 0.5)
  } else {
    // A human-authored root task holds full authority by default; the controller narrows from there.
    mandate = narrowMandate(ROOT_MANDATE, input.mandate)
    budget = { grantedTokens: input.budgetTokens ?? 0, spentTokens: 0 }
  }

  if (input.delegationPolicy) {
    const { on, allowedTiers: rawTiers, allowedModels: rawModels } = input.delegationPolicy
    if (on === true && ((parent && !mandateAllows(parent, 'spawn_tasks')) || !mandate.allowed.includes('spawn_tasks'))) {
      throw new Error(
        parent
          ? `task ${parent.seq} has no authority to delegate, so its child cannot be given that authority`
          : 'cannot enable delegation when the task mandate forbids spawn_tasks'
      )
    }
    const allowed = on === false ? mandate.allowed.filter((op) => op !== 'spawn_tasks') : mandate.allowed
    const allowedTiers = rawTiers !== undefined ? normalizeAllowedTiers(rawTiers) : (mandate.allowedTiers ?? [])
    const allowedModels = rawModels !== undefined ? normalizeAllowedModels(rawModels) : (mandate.allowedModels ?? [])
    const canSpawn = allowed.includes('spawn_tasks')
    const delegationToken =
      canSpawn && (on === true || allowedTiers.length > 0 || allowedModels.length > 0)
        ? mintDelegationToken()
        : undefined
    mandate = {
      ...mandate,
      allowed,
      ...(allowedTiers.length > 0 ? { allowedTiers } : {}),
      ...(allowedModels.length > 0 ? { allowedModels } : {}),
      ...(delegationToken ? { delegationToken } : {})
    }
  }

  // Near-duplicate merge at admission. Agents re-file the same idea; two rows for one intent is
  // noise, and noise is what makes a task list stop being read. Scoped to the target project so
  // filing the same kind of task into a different project is never collapsed onto the parent's.
  const duplicate = input.mergeDuplicates === false ? null : findNearDuplicate(title, effectiveProjectId)
  if (duplicate && createdBy.kind !== 'human') {
    log.info(`merged near-duplicate task "${title}" into t${duplicate.seq}`)
    addMessage(duplicate.id, 'system', 'A duplicate of this task was filed and merged', null, [], { detail: `"${title}"` })
    return duplicate
  }

  const id = randomUUID()
  const seq = nextSeq()
  const now = Date.now()
  const project = effectiveProjectId ? getProject(effectiveProjectId) : null
  // ⛔ Refused at the door, not held forever at dispatch: a worktree needs a pool member and a
  // trunk-only project has none. `inherit` still resolves through the project default, so only an
  // explicit pin is an instruction that cannot be carried out.
  if (project && input.workspaceMode === 'worktree' && projectTrunkOnly(project)) {
    throw new Error(
      `${project.name} is trunk-only (no worktree pool): file this task into the trunk, or ` +
        `raise the workspace pool in Project settings`
    )
  }
  const sameProjectAsParent = Boolean(parent && parent.projectId === effectiveProjectId)
  const effectiveLandingTarget =
    input.landingTarget ??
    (sameProjectAsParent && integratesChildren(parent)
      ? (parent!.branch ?? (projectUsesGitBranches(project) ? branchNameFor(parent!.seq, branchTitleFor(project, parent!.title), parent!.branchUnit) : null))
      : null)

  // ⛔ **`task_split` is an MCP tool, and a plan task has no other route to file its pieces.**
  // Debate mode supports non-MCP organizers through a terminal arbitration fallback
  // (`DEBATE ROUND CONTINUE:` / `DEBATE ROUND CONVERGED:`), so only `plan` requires `mcp`.
  // `needs` is the capability gate `scoreCandidate` already enforces per worker; this is the one
  // place that a plan task's own requirement gets written into it.
  const effectiveConstraints =
    input.kind === 'plan'
      ? { ...input.constraints, needs: Array.from(new Set([...(input.constraints?.needs ?? []), 'mcp'])) }
      : input.constraints ?? {}

  db()
    .prepare(
      `insert into tasks (id, seq, project_id, title, kind, status, priority, created_by_json,
                          parent_task_id, lineage_depth, assignee_hint, mandate_json, budget_json,
                          not_before, deadline, requires_json, constraints_json, verification,
                          finish_policy, session_sharing, completion_mode, objective_json, auto_compact,
                          preemptible, est_tokens, landing_target, child_defaults_json, debate_json,
                          non_gradable, workspace_mode, created_at, updated_at)
       values (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)`
    )
    .run(
      id,
      seq,
      effectiveProjectId,
      title,
      input.kind ?? 'work',
      input.status ?? 'ready',
      input.priority ?? 'P2',
      JSON.stringify(createdBy),
      parent?.id ?? null,
      lineageDepth,
      input.assigneeHint ?? null,
      JSON.stringify(mandate),
      JSON.stringify(budget),
      input.notBefore ?? null,
      input.deadline ?? null,
      JSON.stringify(input.requires ?? []),
      JSON.stringify(effectiveConstraints),
      input.verification ?? 'auto',
      // ⚠️ `inherit` by default, which is not the same as picking the fleet value: a task that has
      // never expressed a preference follows its project as the project changes.
      input.finishPolicy ?? 'inherit',
      input.sessionSharing ?? 'inherit',
      input.completionMode ?? 'inherit',
      input.objective && input.objective !== 'inherit' ? JSON.stringify(input.objective) : null,
      input.autoCompact ?? 'inherit',
      input.preemptible === false ? 0 : 1,
      input.estTokens ?? null,
      effectiveLandingTarget,
      input.childDefaults ? JSON.stringify(input.childDefaults) : null,
      input.debate ? JSON.stringify(input.debate) : null,
      input.nonGradable ? 1 : 0,
      input.workspaceMode ?? 'inherit',
      now,
      now
    )

  for (const dep of input.dependsOn ?? []) addDependency(id, dep)
  const initialText = input.prompt?.trim() || title
  if (initialText) {
    const role: TaskMessage['role'] =
      createdBy.kind === 'human'
        ? 'human'
        : createdBy.kind === 'controller'
          ? 'controller'
          : 'agent'
    addMessage(id, role, initialText, null, input.attachmentIds ?? [])
  }

  const task = admit(id)
  log.info(`created task t${task.seq}: ${task.title}`)
  // ⚠️ Creation emitted nothing until 2026-08-26, so a new task existed for every pane that happened
  // to re-fetch and for no other. The list that filed it refreshed itself and looked correct, which
  // is what hid it: every *other* view - another window, a sidebar counting work with no project -
  // stayed stale until something unrelated changed.
  emit({ type: 'task.changed', task })
  return task
}

/**
 * The fan-out cap bounds work that is still outstanding, not a task's permanent family tree.
 *
 * A Plan & Split planner is resumed after its pieces settle so it can review their result. At that
 * point its old pieces no longer consume a delegation slot: refusing a follow-up merely because
 * five completed rows remain made the cap a lifetime limit and stranded the resolution turn.
 */
function countUnsettledChildren(parentId: string): number {
  const r = db()
    .prepare(
      `select count(*) as n from tasks
        where parent_task_id = ? and deleted_at is null
          and status not in ('completed', 'failed', 'cancelled')`
    )
    .get(parentId) as { n: number }
  return r.n
}

function findNearDuplicate(title: string, projectId: string | null): Task | null {
  const since = Date.now() - NEAR_DUPLICATE_WINDOW_MS
  const candidates = rows<TaskRow>(
    db()
      .prepare(
        `select * from tasks
          where deleted_at is null and created_at > ?
            and status not in ('completed','cancelled','failed')
            and (project_id is ? or ? is null)`
      )
      .all(since, projectId, projectId)
  )
  const norm = (s: string) => s.toLowerCase().replace(/[^a-z0-9]+/g, ' ').trim()
  const target = norm(title)
  const found = candidates.find((c) => norm(c.title) === target)
  return found ? (toTasks([found])[0] ?? null) : null
}

// ---------------------------------------------------------------------------- dependencies

/**
 * Add an edge, rejecting anything that would close a cycle. Checked here rather than at dispatch
 * because a cycle discovered by the scheduler is a deadlock; a cycle discovered at the edge is an
 * error message.
 */
export function addDependency(
  taskId: string,
  dependsOn: string,
  require: DependencyRequirement = 'completed'
): void {
  if (taskId === dependsOn) throw new Error('a task cannot depend on itself')
  requireTask(taskId)
  requireTask(dependsOn)
  if (reaches(dependsOn, taskId)) {
    throw new Error('that dependency would create a cycle')
  }
  db()
    .prepare('insert or ignore into task_deps (task_id, depends_on, require) values (?, ?, ?)')
    .run(taskId, dependsOn, require)
}

/**
 * What a single edge counts as met, read straight from `task_deps` rather than off the `Task`.
 *
 * ⚠️ Deliberately not on the `Task` object. `dependsOn` is a `string[]` read by the composer, the
 * dependency picker and the flow view, and widening it to carry a per-edge rule would have made
 * every one of those readers care about something none of them decide. `admit()` is the only caller
 * that needs the rule, so the rule is fetched where it is used.
 */
function requirementsFor(taskId: string): Array<{ dependsOn: string; require: DependencyRequirement }> {
  return rows<{ depends_on: string; require: string }>(
    db().prepare('select depends_on, require from task_deps where task_id = ?').all(taskId)
  ).map((r) => ({
    dependsOn: r.depends_on,
    require: r.require === 'settled' ? 'settled' : 'completed'
  }))
}

export function removeDependency(taskId: string, dependsOn: string): void {
  db().prepare('delete from task_deps where task_id = ? and depends_on = ?').run(taskId, dependsOn)
}

/**
 * Add an edge **by hand**, and let admission act on it at once.
 *
 * ⛔ `addDependency` is the edge write and nothing else - it runs inside `createTask`, before the
 * row has a derived status to recompute. A person adding a prerequisite to a task that already
 * exists is asking for two things: the edge, and the consequence. Without the `admit()` here a
 * `ready` task handed a fresh unmet prerequisite would sit in the queue and be dispatched, which is
 * the exact failure `admitDependents` was written to fix at the other end of the same edge.
 *
 * ⚠️ `admit()` refuses every status in `TERMINAL_OR_HELD`, so this does **not** claw back a run
 * already in flight - deliberately. The edge is recorded and takes effect on the next dispatch; the
 * system message says so, because a control that silently did nothing would be worse than one that
 * refused.
 */
export function attachDependency(taskId: string, dependsOn: string): Task {
  const before = requireTask(taskId)
  const dep = requireTask(dependsOn)
  addDependency(taskId, dependsOn)
  const task = admit(taskId)
  addMessage(taskId, 'system', `Now waits on t${dep.seq}`, null, [], {
    detail:
      task.status === 'blocked' && before.status !== 'blocked'
        ? `${dep.title}. Admitted automatically when it completes.`
        : `${dep.title}.` +
          (TERMINAL_OR_HELD.includes(before.status)
            ? ' This task is past admission, so the prerequisite applies to its next dispatch.'
            : '')
  })
  // ⚠️ Emitted even when the status did not move. `setStatus` emits on a transition; an edge added
  // to a running task is a change to the task nothing else would broadcast, and the pane showing it
  // is the one the person is looking at.
  const latest = requireTask(taskId)
  emit({ type: 'task.changed', task: latest })
  log.info(`t${latest.seq} now depends on t${dep.seq}`)
  return latest
}

/** Drop an edge by hand, re-admitting in case it was the last thing holding the task. */
export function detachDependency(taskId: string, dependsOn: string): Task {
  requireTask(taskId)
  const dep = getTask(dependsOn)
  removeDependency(taskId, dependsOn)
  admit(taskId)
  const task = requireTask(taskId)
  addMessage(
    taskId,
    'system',
    dep ? `No longer waits on t${dep.seq}` : 'A prerequisite was removed',
    null,
    [],
    dep ? { detail: dep.title } : {}
  )
  emit({ type: 'task.changed', task })
  log.info(`t${task.seq} no longer depends on ${dep ? `t${dep.seq}` : dependsOn}`)
  return task
}

/** Is `to` reachable from `from` by following dependency edges? */
function reaches(from: string, to: string): boolean {
  const seen = new Set<string>()
  const stack = [from]
  while (stack.length) {
    const current = stack.pop()
    if (!current || seen.has(current)) continue
    seen.add(current)
    if (current === to) return true
    stack.push(...dependenciesOf(current))
  }
  return false
}

export function dependentsOf(taskId: string): string[] {
  return rows<{ task_id: string }>(
    db().prepare('select task_id from task_deps where depends_on = ?').all(taskId)
  ).map((r) => r.task_id)
}

/**
 * How many tasks are actually held up by this one.
 *
 * ⛔ `blocked` only, and deleted rows excluded. A dependent that has already run is released by
 * nothing — counting it would tell an operator that finishing this task frees work which is in fact
 * long finished, on the one screen where that number decides which button they press.
 */
export function blockedDependentsOf(taskId: string): number {
  const r = db()
    .prepare(
      `select count(*) as n from task_deps d join tasks t on t.id = d.task_id
        where d.depends_on = ? and t.status = 'blocked' and t.deleted_at is null`
    )
    .get(taskId) as { n: number }
  return r.n
}

// ---------------------------------------------------------------------------- admission

/** Statuses admission must not touch: they were reached deliberately and are not derived. */
const TERMINAL_OR_HELD: TaskStatus[] = [
  'assigned',
  'running',
  'awaiting_human',
  'landing_queued',
  'paused_quota',
  'paused_user',
  'cancelling',
  'cancelled',
  'completed',
  'failed'
]

/**
 * The statuses a `settled` edge releases on: the work stopped, however it stopped.
 *
 * ⛔ `cancelling` is **not** here. It is a wind-down in progress, not a resting state, and a planner
 * woken by it would read a child's result while that child was still being stopped.
 */
const SETTLED_STATUSES: TaskStatus[] = ['completed', 'failed', 'cancelled']

/**
 * The edges this task still waits on.
 *
 * ⛔ **The rule is per edge, and `completed` is still the default.** A `settled` edge — written
 * only by `task_split` — releases on any terminal state, because a planner waiting on its children
 * has to be woken by the ones that *failed* too; that is the whole point of the resolution turn.
 * A `completed` edge keeps the meaning a person means by "do B after A", so loosening this
 * globally would have silently rewritten every edge already in the fleet.
 */
export function unmetPrerequisites(task: Task): Array<{ dependsOn: string; require: DependencyRequirement }> {
  return requirementsFor(task.id).filter((edge) => {
    const dep = getTask(edge.dependsOn)
    if (!dep) return true
    return edge.require === 'settled' ? !SETTLED_STATUSES.includes(dep.status) : dep.status !== 'completed'
  })
}

/**
 * Recompute a task's derived status. `blocked`, `scheduled` and `ready` are *facts about the world*
 * - unmet dependencies, a future start time, neither - and are never set by hand.
 */
export function admit(taskId: string): Task {
  const task = requireTask(taskId)
  if (TERMINAL_OR_HELD.includes(task.status)) return task

  // ⛔ **A conversation's delegation edges release it; they never park it** (t713). A conversation
  // that delegated rests `blocked` on its pieces, but only from the end of its own turn
  // (`endConversationTurn`). A person who writes to it meanwhile requeues it to `ready`, and a piece
  // settling before that turn is dispatched must not push it back to `blocked` and strand the reply.
  const unmet = unmetPrerequisites(task).filter(
    (edge) => !(task.kind === 'conversation' && task.status !== 'blocked' && edge.require === 'settled')
  )

  const next: TaskStatus = unmet.length
    ? 'blocked'
    : task.notBefore && task.notBefore > Date.now()
      ? 'scheduled'
      : 'ready'

  return next === task.status ? task : setStatus(taskId, next)
}

/**
 * Re-admit everything waiting on this task.
 *
 * ⛔ **Called by `setStatus` on every transition into a settled status, so no path that finishes a
 * task has to remember it.** Several did not — see the header on `setStatus`. Callers may still call
 * it directly for a resting state that is not settled (`cancelTask` does, for `paused_user`); it is
 * idempotent, because `admit()` recomputes from the world and writes nothing when the answer has not
 * changed.
 *
 * ⛔ `admit()`, which recomputes each dependent's status **from the world**. The scheduler carried a
 * private copy of this for months that re-set each dependent to the status it already had — a no-op
 * dressed as an admission — so a completed task never unblocked anything and the DAG never advanced
 * past its first edge. Found 2026-08-27 by a test written for something else entirely. The correct
 * implementation was here, exported, and called by nobody.
 *
 * ⚠️ Nothing else re-admits a `blocked` task: `admitScheduled()` only looks at `scheduled` ones. This
 * is the single path, so a second copy of it is a second chance to get it wrong.
 */
export function admitDependents(taskId: string): void {
  for (const id of dependentsOf(taskId)) admit(id)
}

/**
 * The other half of the clock tick: a quota pause whose reset has arrived.
 *
 * ⛔ **Nothing did this, and three places said it did.** `preempt` parks a task as `paused_quota`
 * carrying `not_before = resetsAt`, and its own comment reads *"it carries `not_before = resets_at`
 * and resumes itself"*. It did not. `admitScheduled` selects `status = 'scheduled'` only; `admit`
 * refuses every status in `TERMINAL_OR_HELD`, which includes this one; and `resumeTask` accepts only
 * `paused_user` and `cancelled`. So `not_before` on a `paused_quota` row was read by **nothing** —
 * the task's thread promised *"Resuming automatically after the reset"*, Settings promised it
 * restarts itself, and the only way out was for a person to type something at it.
 *
 * ⭐ Measured on t60, 2026-08-31: paused 05:09:25Z with `not_before` 06:40:00Z, still `paused_quota`
 * at 06:44:50Z — five minutes past its own resume time, on a worker whose window had reset.
 *
 * ⚠️ It goes to `ready`, not straight to a worker: the dispatch gate re-reads the quota and may
 * still decline, which is the honest outcome and a visible one — a task held at `ready` carries the
 * reason on its row, where `paused_quota` for ever carried nothing.
 *
 * ⚠️ A null `not_before` resumes too, matching `admitScheduled`'s own predicate. A quota pause with
 * no reset time has no other way out at all, and leaving it parked for ever is the worse of the two
 * wrong answers.
 */
export function resumeQuotaPaused(released?: (task: Task) => string | null): number {
  const parked = rows<TaskRow>(
    db()
      .prepare(`${TASK_SELECT} where t.status = 'paused_quota' order by t.created_at asc, t.seq asc`)
      .all()
  )
  const now = Date.now()
  let resumed = 0
  for (const r of parked) {
    const onTime = r.not_before === null || r.not_before <= now
    // ⭐ **A clock is evidence, not the only evidence.** `not_before` is a *prediction* made at the
    // moment of parking, and on the overrun path it can be a pure guess — a rate-limit warning with
    // no reset time attached parks the task five hours out by arithmetic, not by measurement. So a
    // task whose account has since been read and found to be *empty* stayed parked for hours with
    // 0% used and no button; that is the failure this second test exists for. Measured by hand on
    // 2026-08-31: a manual probe read 0% of the window and nothing resumed.
    //
    // ⚠️ The predicate is passed in rather than computed here, because deciding whether a *worker*
    // has room is the scheduler's question and it needs the model, the pool and the gate to answer
    // it. This module owns only the transition.
    const early = onTime ? null : released?.(toTask(r)) ?? null
    if (!onTime && !early) continue

    db().prepare('update tasks set not_before = null where id = ?').run(r.id)
    // ⛔ *"The window has reset"* only when a reset time was recorded and has passed. With none there
    // is nothing it could have reset from — t753 (2026-09-26) was told this six seconds after its
    // pause, by an account reading 99% — so that case says only what is known.
    const headline = early
      ? 'Back in the queue ahead of its own timer'
      : r.not_before === null
        ? 'Back in the queue'
        : 'Back in the queue: the quota window has reset'
    const why = early
      ? early
      : r.not_before === null
        ? 'This quota pause carried no reset time to wait for, so it is not held.'
        : 'The quota window this task was waiting on has reset.'
    addMessage(r.id, 'system', headline, null, [], {
      detail: `${why} The dispatch gate reads the quota again, so a worker still over its limit will ` +
        'hold it rather than run it.'
    })
    setStatus(r.id, 'ready', { assignee: null })
    resumed += 1
  }
  return resumed
}

/**
 * Every task parked on a quota window, with the account it is waiting on and when it is due back.
 *
 * ⛔ What the quota poller schedules its next look from. A task parked until 06:39 whose account is
 * next read at 06:58 is a task that waited nineteen minutes past its own release for nothing, on a
 * fleet whose entire premise is unattended progress across windows.
 */
export function quotaParkedTasks(): Array<{ task: Task; workerId: string | null; at: number | null }> {
  return listTasks()
    .filter((t) => t.status === 'paused_quota')
    .map((task) => ({
      task,
      workerId: task.ranOn ?? task.assignee ?? task.constraints.workerId ?? task.assigneeHint ?? null,
      at: task.notBefore ?? null
    }))
}

/** The scheduler's clock tick: `scheduled` tasks whose `not_before` has arrived become `ready`. */
export function admitScheduled(): number {
  const due = rows<TaskRow>(
    db()
      .prepare(
        "select * from tasks where status = 'scheduled' and (not_before is null or not_before <= ?) order by created_at asc, seq asc"
      )
      .all(Date.now())
  )
  for (const r of due) admit(r.id)
  return due.length
}

/**
 * The other half of the clock tick: a `blocked` task whose prerequisites are, in fact, all done.
 *
 * ⛔ **The backstop, not the mechanism.** `setStatus` admits dependents the moment a task settles,
 * and that is what makes the DAG advance. This exists because a `blocked` task holds no clock, no
 * worker and no session — nothing about it expires — so a single missed admission strands it for
 * ever, and the missed admissions found so far (t192 → t193, 2026-09-04) were only noticed by a
 * person looking at the board hours later. A ten-second query is cheaper than that.
 *
 * ⚠️ It also repairs rows stranded by the versions that had the bug, on the first tick after this
 * ships, without a migration: their prerequisites have already settled and `admit()` reads the
 * world rather than a history.
 *
 * ⚠️ Costs nothing to run and nothing to be wrong about: `admit()` recomputes each row from its
 * edges and writes only on a change, so a tick that finds every block genuine emits no event. Zero
 * tokens, which is the bar every loop in this system is held to.
 */
export function admitBlocked(): number {
  const held = rows<TaskRow>(
    db()
      .prepare(
        "select * from tasks where status = 'blocked' and deleted_at is null order by created_at asc, seq asc"
      )
      .all()
  )
  let released = 0
  for (const r of held) {
    if (admit(r.id).status !== 'blocked') {
      released += 1
      log.warn(
        `t${r.seq} was blocked behind prerequisites that are all complete — released by the ` +
          'admission sweep. Something completed without admitting its dependents.'
      )
    }
  }
  return released
}

type SettledListener = (taskId: string, status: TaskStatus) => void
const settledListeners: SettledListener[] = []

export function onTaskSettled(listener: SettledListener): void {
  settledListeners.push(listener)
}

type RunStartListener = (taskId: string) => void
const runStartListeners: RunStartListener[] = []

export function onRunStart(listener: RunStartListener): void {
  runStartListeners.push(listener)
}

/**
 * Write a task's status, and let the DAG act on it.
 *
 * ⛔ **A transition into a settled status admits this task's dependents, here, once.** It used to be
 * the caller's job, and there are seven places that settle a task — most of them forgot. Measured
 * 2026-09-04: t192 was landed by hand from `awaiting_human` (`relandTask` in scheduler.ts), reached
 * `completed`, and t193 sat at `blocked` for seven hours behind a prerequisite that was finished;
 * `decomposeTask` in judgment.ts had the same hole, so a decomposed parent released nothing either,
 * and on the `failed` and `cancelled` paths a `settled` edge — the one `task_split` writes, whose
 * whole purpose is to wake a planner whatever its pieces did — was released by nothing outside
 * `cancelTask`. The bug is not that a call was missing; it is that *remembering* was the mechanism,
 * on a graph whose whole purpose is to advance without being remembered.
 *
 * ⚠️ All three of `SETTLED_STATUSES`, not `completed` alone — `admit()` still decides per edge, so an
 * ordinary `completed` edge is unmoved by a dependency that failed.
 *
 * ⚠️ On a real transition only. `setStatus` is also how a status is re-written with new fields, and
 * a settled task re-written is not a second settling; walking its dependents again would be work
 * with no possible effect, on every such write.
 *
 * ⚠️ No recursion to worry about: `admit()` only ever writes `blocked`, `scheduled` or `ready`, so a
 * dependent admitted here cannot admit anything in turn.
 *
 * ⚠️ It fires *before* the caller finishes tidying up — closing the run, releasing the workspace.
 * A dependent therefore reaches `ready` a moment before the slot its prerequisite was holding comes
 * free, and the next tick may find nothing to run it in. That is a hold, not a failure: the task
 * carries the reason on its row and the tick after that dispatches it. The alternative — admitting
 * only after every caller's cleanup — is the arrangement that just cost seven hours.
 */
export function setStatus(taskId: string, status: TaskStatus, extra: Partial<Task> = {}): Task {
  const current = requireTask(taskId)
  // ⚠️ `'assignee' in extra`, not `?? current`. A task going back into the queue has to *lose* its
  // assignee, and coalesce cannot express that - it read a deliberate `null` as "leave it alone",
  // which left a re-routed task showing the worker that had just failed to run it.
  const assignee = 'assignee' in extra ? (extra.assignee ?? null) : current.assignee
  db()
    .prepare(
      `update tasks set status = ?, assignee = ?, branch = coalesce(?, branch),
                        handoff_note = coalesce(?, handoff_note), hold_reason = ?, hold_until = ?,
                        quota_preempt_json = null, updated_at = ?
        where id = ?`
    )
    .run(
      status,
      assignee,
      extra.branch ?? null,
      extra.handoffNote ?? null,
      // ⛔ Set here or cleared here, never left over. A reason belongs to the state that produced it,
      // so it moves atomically with the status: a caller that has one passes it, and every caller
      // that does not clears whatever the last state was explaining.
      extra.holdReason ?? null,
      // ⚠️ And its clock with it. `hold_until` says when the sentence in `hold_reason` stops being
      // true; carrying one over a transition would leave a deadline explaining a hold that ended.
      extra.holdUntil ?? null,
      Date.now(),
      taskId
    )
  const task = requireTask(taskId)
  emit({ type: 'task.changed', task })
  // ⛔ The spine of the log. A task's life is a sequence of these transitions and nothing was
  // recording them, so the log could show a dispatch and a failure with no account of the states in
  // between — and after a restart there was no way to reconstruct what a task had been through.
  // ⚠️ Only on a real change: `setStatus` is also how a status is *re-*written with new fields, and
  // logging `running -> running` on every one of those would bury the transitions that matter.
  if (current.status !== status) {
    log.info(
      `t${task.seq} ${current.status} -> ${status}` +
        (task.holdReason ? ` (${task.holdReason})` : '') +
        (assignee && assignee !== current.assignee ? ` on ${assignee.slice(0, 8)}` : '')
    )
  }
  // ⛔ Last, and only on the transition. See the header: this is the one place a task that has come
  // to rest reaches the tasks waiting on it, whichever path produced it.
  // ⚠️ Every settled status, not only `completed`, because a `settled` edge releases on all three —
  // a planner waiting on its pieces has to be woken by the ones that failed. `admit()` still decides
  // per edge, so an ordinary `completed` edge is unmoved by a failure.
  if (current.status !== status && SETTLED_STATUSES.includes(status)) {
    // ⛔ When a task settles, ensure all of its runs are closed. A completed, failed or cancelled
    // task must never leave open runs dangling in the database.
    for (const run of runsFor(taskId)) {
      if (!run.endedAt) {
        const outcome: RunOutcome =
          status === 'completed' ? 'completed' : status === 'cancelled' ? 'cancelled' : 'failed'
        finishRun(run.id, outcome, `task settled as ${status}`)
      }
    }
    admitDependents(taskId)
    for (const fn of settledListeners) fn(taskId, status)
  }
  return task
}

/**
 * Say why a task that is eligible to run is not running.
 *
 * ⛔ Not a status. The task really is `ready` - the scheduler would dispatch it this second if a
 * worker could take it - and inventing a status for "ready but nothing free" would put a lie in the
 * DAG to fix a gap in the UI. This is the *reason*, attached to the state that is already true.
 *
 * ⚠️ Writes only on a change, and every `setStatus` clears it. A tick that finds the same three
 * workers still at capacity must not emit a task event every ten seconds for as long as they are.
 */
export function setHoldReason(taskId: string, reason: string | null, until: number | null = null): void {
  const current = getTask(taskId)
  // ⚠️ Both halves compared, because they change independently: a hold whose sentence is unchanged
  // can still have acquired a clock — the second tick after a quota reading arrives says the same
  // words about a window it can now name the reset of.
  if (!current || (current.holdReason === reason && current.holdUntil === until)) return
  db()
    .prepare('update tasks set hold_reason = ?, hold_until = ? where id = ?')
    .run(reason, until, taskId)
  const task = getTask(taskId)
  if (task) emit({ type: 'task.changed', task })
}

/**
 * Record a person's decision to spend into a nearly-full window on this task.
 *
 * ⛔ **Written as a deadline taken from the window it overrules**, so the permission cannot outlive
 * its own reason. `null` withdraws it. See `Task.quotaOverrideUntil` for what it does and — more
 * importantly — the four gates it deliberately does not touch.
 */
export function setQuotaOverride(taskId: string, until: number | null): Task {
  requireTask(taskId)
  db()
    .prepare(
      `update tasks
          set quota_override_until = ?,
              quota_preempt_json = case when ? is not null then null else quota_preempt_json end,
              updated_at = ?
        where id = ?`
    )
    .run(until, until, Date.now(), taskId)
  const task = requireTask(taskId)
  emit({ type: 'task.changed', task })
  return task
}

/** Record or clear the durable grace period before an automatic quota preemption. */
export function setQuotaPreemptWarning(
  taskId: string,
  warning: Task['quotaPreemptWarning']
): Task {
  const current = requireTask(taskId)
  if (JSON.stringify(current.quotaPreemptWarning) === JSON.stringify(warning)) return current
  db()
    .prepare('update tasks set quota_preempt_json = ?, updated_at = ? where id = ?')
    .run(warning ? JSON.stringify(warning) : null, Date.now(), taskId)
  const task = requireTask(taskId)
  emit({ type: 'task.changed', task })
  return task
}

/**
 * Choose where this task's agent works.
 *
 * ⛔ **Refused once the task has run.** A task that has worked in a worktree owns a branch with its
 * commits on it, and one that has worked in the trunk has commits on the target with no branch at
 * all; neither can be carried to the other by changing a column. File a new task instead.
 */
export function setWorkspaceMode(taskId: string, mode: Task['workspaceMode']): Task {
  const current = requireTask(taskId)
  if (!['inherit', 'worktree', 'trunk'].includes(mode)) {
    throw new Error(`not a workspace mode: ${String(mode)}`)
  }
  if (current.workspaceMode === mode) return current
  if (runsFor(taskId).some((r) => r.kind === 'work' || !r.kind)) {
    throw new Error(
      `t${current.seq} has already run, so where it works is fixed — file a new task to work elsewhere`
    )
  }
  // ⛔ Same refusal as at creation: pinning a worktree on a project with no pool is an instruction
  // that cannot be carried out, and holding it silently would wedge the task.
  if (mode === 'worktree' && current.projectId) {
    const project = getProject(current.projectId)
    if (project && projectTrunkOnly(project)) {
      throw new Error(
        `${project.name} is trunk-only (no worktree pool): run t${current.seq} in the trunk, or ` +
          `raise the workspace pool in Project settings`
      )
    }
  }
  db()
    .prepare('update tasks set workspace_mode = ?, updated_at = ? where id = ?')
    .run(mode, Date.now(), taskId)
  const task = requireTask(taskId)
  emit({ type: 'task.changed', task })
  return task
}

/** Is a person's quota override on this task still live? ⚠️ One reading of the clock, everywhere. */
export function quotaOverridden(task: Task, now = Date.now()): boolean {
  return task.quotaOverrideUntil !== null && task.quotaOverrideUntil > now
}

/**
 * Does a person's quota override still mean anything once the task's constraints change to `next`?
 *
 * ⛔ **An override is a decision about one account's window, so it leaves with the account** (t910,
 * 2026-10-03). t909 was overridden at the water mark, then reassigned to ClaudeFirst, which had
 * quota to spare; the override stayed on the row, so the thread kept drawing *Quota gate —
 * overridden* beside a run whose account was not gated by anything. It also would have quietly
 * exempted the new account from the 92% gate and the mid-run preempt, which nobody had agreed to.
 * Every reassignment — Reassign, the retry/resolve paths, the preemption hand-off — writes through
 * `updateTask`, so this is the one place that has to know.
 *
 * ⚠️ Only the *pin* is compared. A model or effort change keeps the same window. An Auto task pinned
 * to the account it is already on (the composer's pills offer exactly that) keeps its override too,
 * because the window it overruled is the one it is still on.
 */
function quotaOverrideSurvives(current: Task, next: Task['constraints']): boolean {
  if (current.quotaOverrideUntil === null) return true
  const was = current.constraints.workerId ?? null
  const now = next.workerId ?? null
  if (was === now) return true
  return was === null && now !== null && (current.assignee === now || current.ranOn === now)
}

export function updateTask(
  id: string,
  patch: Partial<
    Pick<
      Task,
      | 'title'
      | 'titleSummary'
      | 'priority'
      | 'projectId'
      | 'notBefore'
      | 'deadline'
      | 'assigneeHint'
      | 'verification'
      | 'finishPolicy'
      | 'sessionSharing'
      | 'completionMode'
      | 'objective'
      | 'autoCompact'
      | 'preemptible'
      | 'estTokens'
      | 'constraints'
    >
  > & { prompt?: string }
): Task {
  const current = requireTask(id)
  const nextTitle = patch.title !== undefined ? patch.title.trim() || current.title : current.title
  /**
   * ⛔ **Rewriting the title drops the summary.** A label is a claim about a particular piece of
   * text; once an operator edits that text the old one-line description is a statement about work
   * nobody asked for any more, and a stale label is worse than none because the board still looks
   * authoritative. Cleared rather than re-derived, because re-deriving costs a controller turn and
   * the honest fallback - showing the new title - is already right.
   *
   * ⚠️ An explicit `titleSummary` in the same patch wins: that is the controller writing a label for
   * a title it has just read, which is the one case where the two are in step.
   */
  const nextSummary =
    patch.titleSummary !== undefined
      ? patch.titleSummary?.trim() || null
      : nextTitle === current.title
        ? current.titleSummary
        : null
  const nextConstraints = patch.constraints ?? current.constraints
  db()
    .prepare(
      `update tasks set title = ?, title_summary = ?, priority = ?, project_id = ?,
                        not_before = ?, deadline = ?,
                        assignee_hint = ?, verification = ?, finish_policy = ?,
                        session_sharing = ?, completion_mode = ?, objective_json = ?,
                        auto_compact = ?, preemptible = ?,
                        est_tokens = ?, constraints_json = ?, quota_override_until = ?, updated_at = ?
        where id = ?`
    )
    .run(
      nextTitle,
      nextSummary,
      patch.priority ?? current.priority,
      patch.projectId !== undefined ? patch.projectId : current.projectId,
      patch.notBefore !== undefined ? patch.notBefore : current.notBefore,
      patch.deadline !== undefined ? patch.deadline : current.deadline,
      patch.assigneeHint !== undefined ? patch.assigneeHint : current.assigneeHint,
      patch.verification ?? current.verification,
      patch.finishPolicy ?? current.finishPolicy,
      patch.sessionSharing ?? current.sessionSharing,
      patch.completionMode ?? current.completionMode,
      patch.objective !== undefined
        ? patch.objective === 'inherit' || patch.objective === null
          ? null
          : JSON.stringify(patch.objective)
        : current.objective === 'inherit' || !current.objective
          ? null
          : JSON.stringify(current.objective),
      patch.autoCompact ?? current.autoCompact,
      (patch.preemptible ?? current.preemptible) ? 1 : 0,
      patch.estTokens !== undefined ? patch.estTokens : current.estTokens,
      JSON.stringify(nextConstraints),
      quotaOverrideSurvives(current, nextConstraints) ? current.quotaOverrideUntil : null,
      Date.now(),
      id
    )

  if (patch.prompt !== undefined) {
    const promptText = patch.prompt.trim() || patch.title?.trim() || current.title
    const firstMsg = db()
      .prepare('select id from task_messages where task_id = ? order by id limit 1')
      .get(id) as { id: number } | undefined
    if (firstMsg) {
      db().prepare('update task_messages set text = ? where id = ?').run(promptText, firstMsg.id)
    } else if (promptText) {
      addMessage(id, 'human', promptText)
    }
  }

  const task = admit(id)
  emit({ type: 'task.changed', task })
  return task
}

/** The note a preempted or cancelled run leaves so its successor does not rediscover the branch. */
/**
 * Remember which commits a task landed.
 *
 * ⛔ **The one write that makes a landed task reviewable, and it has no second chance.** Every
 * successful strategy retires the branch straight after the merge, and from that moment the task's
 * commits sit in the trunk's history with nothing pointing at them. There is no backfill: the only
 * other SHA on record, `runs.trunk_sha_before`, is read at dispatch — before the rebase — so it is
 * not a parent of what landed, and diffing from it would produce somebody else's changes.
 *
 * ⚠️ Writes only what it was given, and `coalesce` keeps an earlier answer rather than blanking it:
 * a strategy that could not resolve one of the two (a PR flow with no merge base yet) must not
 * erase a range a previous landing of the same task recorded.
 */
export function recordLandedRange(taskId: string, base: string | null, head: string | null): void {
  if (!base && !head) return
  db()
    .prepare(
      `update tasks
          set landed_base_sha = coalesce(?, landed_base_sha),
              landed_head_sha = coalesce(?, landed_head_sha),
              updated_at = ?
        where id = ?`
    )
    .run(base, head, Date.now(), taskId)
}

/**
 * Take a task out of the fleet's own statistics, or put it back.
 *
 * ⛔ **Its own writer rather than a field on `updateTask`.** That function re-admits the task —
 * `admit(id)` re-runs eligibility and can move its status — and a display-only flag has no business
 * being able to do that. ⚠️ It does bump `updated_at`, which is what the statistics window orders
 * by, so a task toggled here moves to the front of the sample: it is out of the numbers either way,
 * and a flag whose write was invisible to the reader would be worse.
 */
export function setTaskStatsExcluded(taskId: string, excluded: boolean): Task {
  db()
    .prepare('update tasks set stats_excluded = ?, updated_at = ? where id = ?')
    .run(excluded ? 1 : 0, Date.now(), taskId)
  const task = requireTask(taskId)
  emit({ type: 'task.changed', task })
  return task
}

export function setTaskHandoff(taskId: string, note: string): void {
  db().prepare('update tasks set handoff_note = ?, updated_at = ? where id = ?')
    .run(note, Date.now(), taskId)
  const task = getTask(taskId)
  if (task) emit({ type: 'task.changed', task })
}

/**
 * Move a task onto its next numbered branch, without touching its status.
 *
 * ⛔ **Both fields in one write, because they are one fact.** `branch` is the name and `branchUnit`
 * is what re-derives that name anywhere the column is null — a prompt, a loose end, a recovery
 * instruction. Writing one without the other gives two answers to *which branch is this task on*,
 * and the stale one is the one the derivations use.
 *
 * ⛔ **Not `setStatus`.** The one caller is a conversation landing, whose whole contract is that the
 * task's status and run are left exactly as they were; `setStatus` would also clear `hold_reason`
 * and fire `admitDependents`.
 */
export function setTaskBranch(taskId: string, branch: string, unit: number): Task {
  db()
    .prepare('update tasks set branch = ?, branch_unit = ?, updated_at = ? where id = ?')
    .run(branch, unit, Date.now(), taskId)
  const task = requireTask(taskId)
  emit({ type: 'task.changed', task })
  return task
}

/**
 * Record — or clear — the landing a **Commit** press owes this conversation once its turn ends.
 *
 * ⛔ **A promise, not a decision.** Nothing here reads the workspace or judges anything; it writes
 * down which level the operator asked for so the far side of the wait can re-read the tree and act.
 * See `Task.landAfterTurn` and `landAfterCommitTurn`.
 *
 * ⚠️ `updated_at` moves with it, because the thread card re-reads `pendingWork` off that column —
 * a promise nobody can see is how the loop this fixes started.
 */
export function setLandAfterTurn(taskId: string, policy: FinishPolicy | null): Task {
  db()
    .prepare('update tasks set land_after_turn = ?, updated_at = ? where id = ?')
    .run(policy, Date.now(), taskId)
  const task = requireTask(taskId)
  emit({ type: 'task.changed', task })
  return task
}

/**
 * Drop a scheduled task's start time so it is admitted now (t759).
 *
 * ⛔ The schedule is *cleared*, not moved to the present: `admit()` derives `scheduled` from
 * `not_before` alone, so a start time left in the row would be a second place a later admission
 * could read it back from. It goes through `admit()` rather than straight to `ready`, so a task with
 * unmet prerequisites lands at `blocked` and says why, instead of skipping the edge it waits on.
 *
 * ⚠️ A `blocked` task carrying a start time is cleared too: unmet prerequisites outrank the clock,
 * so a task filed with both reads `blocked` and would still wait for its start time after the
 * edges clear. A `paused_quota` row's `not_before` is a quota reset, not a schedule, and is left
 * alone; anything else is returned unchanged.
 */
export function startScheduledNow(id: string): Task {
  const task = requireTask(id)
  if (!hasPendingSchedule(task)) return task
  db().prepare('update tasks set not_before = null where id = ?').run(id)
  addMessage(id, 'system', 'Schedule cancelled: started now', null, [], {
    detail: task.notBefore
      ? `It was scheduled for ${new Date(task.notBefore).toISOString()}. It is queued now and the scheduler dispatches it when a worker can take it.`
      : 'It is queued now and the scheduler dispatches it when a worker can take it.'
  })
  return admit(id)
}

// ---------------------------------------------------------------------------- thread

/**
 * Put a message on a task's thread.
 *
 * ⛔ `attachmentIds` are bound in the same call that writes the row, never afterwards. An
 * attachment belongs to *a message*: bound later it would be an image sitting in the thread with no
 * position in it, and `promptFor` — which decides what travels by asking which messages are
 * outstanding — would have nothing to hang it on.
 */
export function addMessage(
  taskId: string,
  role: TaskMessage['role'],
  text: string,
  runId: string | null = null,
  attachmentIds: string[] = [],
  options: { event?: MessageEvent; detail?: string; queued?: boolean } = {}
): number {
  const maxOrder = (
    db()
      .prepare('select coalesce(max(coalesce(sort_order, id)), 0) as maxOrder from task_messages where task_id = ?')
      .get(taskId) as { maxOrder: number }
  ).maxOrder
  const sortOrder = maxOrder + 1
  const info = db()
    .prepare(
      'insert into task_messages (task_id, role, text, run_id, event, detail, queued, sort_order, ts) values (?,?,?,?,?,?,?,?,?)'
    )
    .run(
      taskId,
      role,
      text,
      runId,
      options.event ?? null,
      options.detail ?? null,
      options.queued ? 1 : 0,
      sortOrder,
      Date.now()
    )
  const id = Number(info.lastInsertRowid)
  if (attachmentIds.length > 0) bindAttachments(attachmentIds, taskId, id)
  // ⛔ A queued follow-up has not entered the running turn yet, so activity streamed during the
  // remainder of that turn belongs before it (t1464). `markDelivered` advances the anchor on send.
  if (!options.queued) markThreadMessage(taskId, id)
  return id
}

/**
 * A task's thread, in the causal order turns took place.
 *
 * ⛔ **Save/delivery order, not stamp order.** Every writer stamps `Date.now()`, so the two agree —
 * until they don't: t696 showed a completion stamped Oct 9 07:13 PM rendered *below* replies stamped
 * 07:38 PM, and a clock that steps backwards stamps a new message older than the reply it answers.
 * Follow-up prompts queued mid-turn (`queued = 1`) are inserted before the active turn finishes, so
 * pending queued rows sit after delivered/turn-end messages and `markDelivered` advances their
 * `sort_order` behind whatever reply landed while they waited (t1464).
 */
export function messagesFor(taskId: string): TaskMessage[] {
  const messages = rows<{
    id: number
    task_id: string
    role: string
    text: string
    run_id: string | null
    event: MessageEvent | null
    detail: string | null
    delivered_at: number | null
    queued?: number | null
    ts: number
  }>(
    db()
      .prepare(
        `select * from task_messages
         where task_id = ?
         order by case when queued = 1 and delivered_at is null then 1 else 0 end,
                  coalesce(sort_order, id),
                  id`
      )
      .all(taskId)
  )
  // ⚠️ One query for every attachment on the thread, not one per message. This runs on the path
  // that renders a task page, which re-renders on every daemon event.
  const attachments = attachmentsFor(messages.map((r) => r.id))
  return messages.map((r) => ({
    id: r.id,
    taskId: r.task_id,
    role: r.role as TaskMessage['role'],
    text: r.text,
    event: r.event,
    detail: r.detail,
    runId: r.run_id,
    deliveredAt: r.delivered_at,
    ...(r.queued ? { queued: true } : {}),
    ts: r.ts,
    attachments: attachments.get(r.id) ?? []
  }))
}

/**
 * The last message added to a task, by row id. Used to mark a note delivered the moment it lands in
 * a live session rather than guessing at it later by timestamp.
 */
export function lastMessageId(taskId: string): number | null {
  const r = db()
    .prepare('select max(id) as id from task_messages where task_id = ?')
    .get(taskId) as { id: number | null }
  return r.id ?? null
}

export function markDelivered(ids: number[]): void {
  if (ids.length === 0) return
  const now = Date.now()
  const readStmt = db().prepare(
    'select id, task_id, queued, delivered_at, coalesce(sort_order, id) as seq from task_messages where id = ?'
  )
  const maxStmt = db().prepare(
    'select coalesce(max(coalesce(sort_order, id)), 0) as maxOrder from task_messages where task_id = ?'
  )
  const deliverStmt = db().prepare('update task_messages set delivered_at = ?, queued = 0 where id = ?')
  const deliverAfterStmt = db().prepare(
    'update task_messages set delivered_at = ?, queued = 0, sort_order = ? where id = ?'
  )
  const rowsToDeliver = ids
    .map((id) =>
      readStmt.get(id) as
        | { id: number; task_id: string; queued: number; delivered_at: number | null; seq: number }
        | undefined
    )
    .filter((r): r is NonNullable<typeof r> => Boolean(r))
    // Preserve FIFO order if multiple queued follow-ups are delivered together.
    .sort((a, b) => a.seq - b.seq || a.id - b.id)

  for (const row of rowsToDeliver) {
    if (row.queued && row.delivered_at === null) {
      const nextOrder = (maxStmt.get(row.task_id) as { maxOrder: number }).maxOrder + 1
      deliverAfterStmt.run(now, nextOrder, row.id)
      markThreadMessage(row.task_id, row.id)
    } else {
      deliverStmt.run(now, row.id)
    }
  }
}

/**
 * Follow-up human messages explicitly queued during an active turn (`delivery: 'queue'`) and still
 * awaiting delivery.
 */
export function queuedHumanFollowups(taskId: string): TaskMessage[] {
  return messagesFor(taskId).filter((m) => Boolean(m.queued) && m.deliveredAt === null)
}

/** Mark an undelivered message as queued behind an active turn. */
export function markMessageQueued(id: number): void {
  db()
    .prepare('update task_messages set queued = 1 where id = ? and delivered_at is null')
    .run(id)
}

// ---------------------------------------------------------------------------- runs

interface RunRow {
  id: string
  kind?: string | null
  task_id: string | null
  project_id: string | null
  session_id: string | null
  worker_id: string
  started_at: number
  ended_at: number | null
  outcome: string | null
  quota_unverified: number
  input_tokens: number
  output_tokens: number
  cache_read_tokens: number
  cache_write_tokens: number
  cost_model_id: string | null
  note: string | null
  quota_before_json: string | null
  quota_after_json: string | null
  objective_json?: string | null
  started_warm: number | null
  adapter_id?: string | null
  model?: string | null
  trunk_sha_before?: string | null
  trunk_dirty_before_json?: string | null
  prompt?: string | null
  plan_id?: string | null
  plan_raw?: string | null
  plan_source?: string | null
  activity_json?: string | null
}

/**
 * ⛔ `blockedMs` is passed in for the same reason `toTask` takes its timing: it needs the questions
 * and approvals raised during this run, and a query per row would run once per run of every task in
 * the ledger. `toRuns` batches it; the default is a measured-nothing rather than a guess, and is
 * only reached by the single-row readers the scheduler uses, which never render a duration.
 */
function toRun(r: RunRow, blockedMs = 0): Run {
  return {
    id: r.id,
    taskId: r.task_id ?? '',
    sessionId: r.session_id,
    workerId: r.worker_id,
    // ⚠️ Coalesced, not trusted. Every row written before migration 39 was work, because work was
    // the only thing a run could be.
    kind: (r.kind as Run['kind']) ?? 'work',
    startedAt: r.started_at,
    endedAt: r.ended_at,
    outcome: r.outcome as RunOutcome | null,
    quotaUnverified: r.quota_unverified === 1,
    inputTokens: r.input_tokens,
    outputTokens: r.output_tokens,
    cacheReadTokens: r.cache_read_tokens,
    cacheWriteTokens: r.cache_write_tokens,
    costModelId: r.cost_model_id,
    note: r.note,
    quotaBefore: r.quota_before_json ? (JSON.parse(r.quota_before_json) as RunQuota) : null,
    quotaAfter: r.quota_after_json ? (JSON.parse(r.quota_after_json) as RunQuota) : null,
    objective: r.objective_json ? (JSON.parse(r.objective_json) as Objective) : null,
    trunkShaBefore: r.trunk_sha_before ?? null,
    trunkDirtyBefore: r.trunk_dirty_before_json
      ? (JSON.parse(r.trunk_dirty_before_json) as string[])
      : null,
    // ⛔ Null is not false. Every run that predates the column recorded nothing, and saying `cold`
    // for those would be a measurement nobody took.
    startedWarm: r.started_warm === null ? null : r.started_warm === 1,
    adapterId: r.adapter_id ?? null,
    model: r.model ?? null,
    prompt: r.prompt ?? null,
    activity: r.activity_json ? (JSON.parse(r.activity_json) as Array<{ text: string; ts: number }>) : null,
    // ⛔ Derived on read, never a column. A run's dollars change the moment a *later* overlapping
    // run is discovered — see daemon/price.ts. The whole pass is memoised against an epoch, so this
    // is a map lookup on every row after the first.
    price: priceForRun(r.id),
    blockedMs
  }
}

/** Rows to runs, with the time each spent waiting on a person resolved for the whole set at once. */
function toRuns(list: RunRow[]): Run[] {
  const timings = timingForRuns(
    list.map((r) => ({ id: r.id, startedAt: r.started_at, endedAt: r.ended_at }))
  )
  return list.map((r) => toRun(r, timings.get(r.id)?.blockedMs ?? 0))
}

/**
 * Attach a quota reading to a run.
 *
 * ⛔ Two calls, never one. `before` is written at dispatch and `after` once the run has ended; a run
 * carrying only one of them is a number with nothing to subtract from, which is what the UI used to
 * show. The caller decides *when*, because the two readings are taken for different reasons and at
 * moments only the scheduler knows.
 */
export function setRunQuota(runId: string, which: 'before' | 'after', quota: RunQuota | null): void {
  const column = which === 'before' ? 'quota_before_json' : 'quota_after_json'
  db()
    .prepare(`update runs set ${column} = ? where id = ?`)
    .run(quota ? JSON.stringify(quota) : null, runId)
  // ⭐ The first moment the window *shape* is known, which is stronger evidence than the vendor's
  // identity string: the shape came from this run, the string is a belief about now. Only ever
  // upgrades — a plan already resolved from a shape is left alone.
  if (quota) stampPlan(runId, quota.windows.map((w) => w.id))
  bumpPricingEpoch()
  const run = row<RunRow>(db().prepare('select * from runs where id = ?').get(runId))
  if (run) emit({ type: 'run.changed', run: toRun(run) })
}

/**
 * Record which subscription a run is billed against.
 *
 * ⛔ Never overwrites a `window_shape` verdict with a weaker one. The order of evidence is the same
 * one migration 35 backfills with, and it is in costmodel.ts `resolvePlan` rather than here.
 */
function stampPlan(runId: string, windowIds: string[]): void {
  const r = row<RunRow>(
    db()
      .prepare('select id, worker_id, cost_model_id, plan_source from runs where id = ?')
      .get(runId)
  )
  if (!r || !r.cost_model_id) return
  if (r.plan_source === 'window_shape' || r.plan_source === 'override') return
  let cm
  try {
    cm = costModel(r.cost_model_id)
  } catch {
    return
  }
  const identity = row<{ identity_json: string | null }>(
    db().prepare('select identity_json from workers where id = ?').get(r.worker_id)
  )
  const raw = subscriptionOf(identity?.identity_json ?? null)
  const plan = cm.resolvePlan({ subscriptionType: raw, windowIds })
  if (!plan) return
  db()
    .prepare('update runs set plan_id = ?, plan_raw = ?, plan_source = ? where id = ?')
    .run(plan.id, raw, plan.source, runId)
}

export function startRun(input: {
  taskId: string
  workerId: string
  sessionId: string | null
  projectId: string | null
  quotaUnverified: boolean
  costModelId: string | null
  /**
   * Did this run inherit a conversation, or build one from nothing?
   *
   * ⚠️ Two ways to be warm and they cost the same: continuing in a session that never closed, and
   * resuming one that did. Both skip the cold prefix, which is what this records.
   */
  startedWarm?: boolean | undefined
  /**
   * Where the trunk's landing target stood as this run began.
   *
   * ⚠️ Undefined where no reading could be taken — a projectless task, a non-git project, a target
   * that does not resolve. The finish check reads null as "cannot say" and declines to fire.
   */
  trunkShaBefore?: string | null | undefined
  /** See `Run.trunkDirtyBefore`. Only a trunk-mode dispatch passes one. */
  trunkDirtyBefore?: string[] | null | undefined
  /** The actual prompt sent to the agent CLI for this run. */
  prompt?: string | null | undefined
  /** The effective optimization objective vector active when this run was dispatched. */
  objective?: Objective | null | undefined
  /**
   * What this run is. ⚠️ Defaults to `'work'`, which is what every caller but the reviewer means.
   *
   * ⛔ A review is a run so that the one metering path meters it and the one timeline numbers it.
   * See `RunKind`, and the `kind = 'work'` filters this column forced onto every query that means
   * work.
   */
  kind?: RunKind | undefined
}): Run {
  // ⛔ A task executes sequentially. If an earlier run on this task was left open
  // (e.g. interrupted, reassigned, or exited without terminal report), finish it now.
  for (const existing of runsFor(input.taskId)) {
    if (!existing.endedAt) {
      finishRun(existing.id, 'terminated', 'interrupted by a new run on this task')
    }
  }
  const id = randomUUID()
  const key = runKey(input.workerId, input.sessionId)
  db()
    .prepare(
      `insert into runs (id, task_id, project_id, session_id, worker_id, started_at,
                         quota_unverified, cost_model_id, started_warm, adapter_id, model,
                         trunk_sha_before, prompt, objective_json, kind, trunk_dirty_before_json)
       values (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)`
    )
    .run(
      id,
      input.taskId,
      input.projectId,
      input.sessionId,
      input.workerId,
      Date.now(),
      input.quotaUnverified ? 1 : 0,
      input.costModelId,
      input.startedWarm === undefined ? null : input.startedWarm ? 1 : 0,
      // ⛔ Stamped here rather than joined later. The session this run is about to use will be closed
      // and eventually rewritten; the record of who spent the tokens has to outlive it, because the
      // estimator's per-agent factor is only as good as the key on the oldest run it can still read.
      key.adapterId,
      key.model,
      input.trunkShaBefore ?? null,
      input.prompt ?? null,
      input.objective ? JSON.stringify(input.objective) : null,
      input.kind ?? 'work',
      input.trunkDirtyBefore ? JSON.stringify(input.trunkDirtyBefore) : null
    )
  const override = row<{ pricing_override_json: string | null }>(db().prepare('select pricing_override_json from workers where id = ?').get(input.workerId))?.pricing_override_json
  if (override) {
    db().prepare("update runs set pricing_override_json = ?, plan_source = 'override' where id = ?").run(override, id)
  } else {
    stampPlan(id, [])
  }
  bumpPricingEpoch()
  for (const fn of runStartListeners) fn(input.taskId)
  const run = requireRun(id)
  emit({ type: 'run.changed', run })
  return run
}

/**
 * Which agent and model a run is about to be charged to.
 *
 * ⚠️ The model is read from the session and is often still null at dispatch: Antigravity names its
 * own model on the transcript's first usage record, so nothing knows it until a turn has landed.
 * `finishRun` asks again. Null after that is a real answer - a run that never said what it was.
 */
function runKey(workerId: string, sessionId: string | null): {
  adapterId: string | null
  model: string | null
} {
  const session = sessionId
    ? (db().prepare('select adapter_id, model from sessions where id = ?').get(sessionId) as
        | { adapter_id: string; model: string | null }
        | undefined)
    : undefined
  if (session) return { adapterId: session.adapter_id, model: session.model }
  const worker = db().prepare('select adapter_id from workers where id = ?').get(workerId) as
    | { adapter_id: string }
    | undefined
  return { adapterId: worker?.adapter_id ?? null, model: null }
}

export function finishRun(id: string, outcome: RunOutcome, note?: string): Run {
  const act = consumeRunActivity(id)
  const activityJson = act.length > 0 ? JSON.stringify(act) : null
  db()
    .prepare(
      'update runs set ended_at = ?, outcome = ?, note = coalesce(?, note), activity_json = coalesce(?, activity_json) where id = ?'
    )
    .run(Date.now(), outcome, note ?? null, activityJson, id)
  // ⛔ Asked a second time, because the first answer was taken before the run had spoken. A session
  // learns its model from the transcript, so on every provider that names its own this is where the
  // key is actually filled in. `coalesce` never overwrites what dispatch already knew.
  db()
    .prepare(
      `update runs
          set adapter_id = coalesce(adapter_id,
                (select s.adapter_id from sessions s where s.id = runs.session_id)),
              model = coalesce(model,
                (select s.model from sessions s where s.id = runs.session_id))
        where id = ?`
    )
    .run(id)
  // ⚠️ The run's own end moves the boundary every *other* run on that account is split against, so
  // the memo has to go — not just this run's entry.
  bumpPricingEpoch()
  const run = requireRun(id)
  emit({ type: 'run.changed', run })
  return run
}

export function requireRun(id: string): Run {
  const r = row<RunRow>(db().prepare('select * from runs where id = ?').get(id))
  if (!r) throw new Error(`no run '${id}'`)
  return toRun(r)
}

export function runsFor(taskId: string): Run[] {
  return toRuns(
    rows<RunRow>(
      db().prepare('select * from runs where task_id = ? order by started_at desc').all(taskId)
    )
  )
}

/**
 * The most recent run this conversation served, open or closed.
 *
 * ⛔ Deliberately not `runForSession`, which returns **open** runs only and is the right question
 * when asking whether somebody is talking in a session right now. This asks the other question —
 * *whose work is this conversation about* — and the answer has to survive the run ending, because
 * the interesting things that happen to a conversation between runs (it is compacted, it is revived,
 * it lapses) all happen when there is no open run at all.
 */
export function lastRunForSession(sessionId: string): Run | null {
  const r = row<RunRow>(
    db()
      .prepare('select * from runs where session_id = ? order by started_at desc limit 1')
      .get(sessionId)
  )
  return r ? toRun(r) : null
}

export function runForSession(sessionId: string): Run | null {
  const r = row<RunRow>(
    db()
      .prepare('select * from runs where session_id = ? and ended_at is null order by started_at desc')
      .get(sessionId)
  )
  return r ? toRun(r) : null
}

/** The task whose conversation this is: the open run's, else the last one's. */
export function taskOfSession(sessionId: string): Task | null {
  const run = runForSession(sessionId) ?? lastRunForSession(sessionId)
  return run?.taskId ? getTask(run.taskId) : null
}

/**
 * Record what this run's work would have cost at the vendor's list price.
 *
 * ⛔ **Not money out of pocket, and the comment is the point.** Claude Code's `result` record carries
 * `total_cost_usd`, and on a subscription that number is the **API-equivalent list price** — what
 * these tokens would have been billed at market rate by an account paying per token. Nobody on this
 * fleet pays it. It goes in `list_usd`, it is never summed into a headline cost (`RunPrice.usd` is
 * subscription + overage and says so), and it is genuinely useful for the one question it answers:
 * what is the subscription worth against pay-as-you-go.
 *
 * ⛔ **Replaces, never adds.** `total_cost_usd` is cumulative for the invocation, exactly as the
 * `usage` record's counters are cumulative for a turn (see `StreamEvent.usage` in stream.ts). A
 * session that emits two `result` records has not spent the sum of them; it has spent the second.
 * Adding would double-count every multi-result session, quietly and in the expensive direction.
 *
 * ⚠️ A session with no open run swallows it. The record can arrive after the run has been closed —
 * a finish, a cancel, a wrap-up — and there is nothing to attribute it to then. Silence is right:
 * inventing a run to hold a number is worse than losing the number.
 */
export function creditRunListUsd(sessionId: string, usd: number | null): void {
  // ⚠️ `null` is *the vendor said nothing*, which must not be written as 0 — that would claim a turn
  // was free rather than unmeasured, and `RunPrice` keeps those apart everywhere else.
  if (usd === null || !Number.isFinite(usd)) return
  const run = runForSession(sessionId)
  if (!run) return
  db().prepare('update runs set list_usd = ? where id = ?').run(usd, run.id)
  bumpPricingEpoch()
}

/**
 * Mark the run that was open when the vendor said something about overage.
 *
 * ⛔ **Nullable, and null is not `false`.** The columns start null and stay null unless the vendor
 * speaks: `on_overage = 0` means *it told us this run was not on overage*, and `null` means *it
 * never said*. Collapsing the two would turn every un-instrumented run into positive evidence that
 * no extra-usage money was spent on it, which is exactly the belief that cannot be manufactured.
 *
 * ⚠️ Each field is written only when it was said. A `rate_limit_event` carrying a status and no
 * boolean must not blank a boolean an earlier event on the same run established.
 *
 * ⚠️ No event emitted. This fires on every rate-limit record of every turn, and the price a reader
 * sees is derived on read anyway — the epoch bump is what makes the next read correct.
 */
export function markRunOverage(
  sessionId: string,
  info: { isUsingOverage?: boolean; overageStatus?: string }
): void {
  const run = runForSession(sessionId)
  if (!run) return
  const sets: string[] = []
  const args: Array<number | string> = []
  if (typeof info.isUsingOverage === 'boolean') {
    sets.push('on_overage = ?')
    args.push(info.isUsingOverage ? 1 : 0)
  }
  if (typeof info.overageStatus === 'string') {
    sets.push('overage_status = ?')
    args.push(info.overageStatus)
  }
  if (sets.length === 0) return
  db().prepare(`update runs set ${sets.join(', ')} where id = ?`).run(...args, run.id)
  bumpPricingEpoch()
}

/**
 * Fold a metered turn into its run and its task's budget. This is the only place spend is recorded,
 * so a run's totals always match the transcript rather than an estimate.
 */
export function creditTurn(
  sessionId: string,
  tokens: { input: number; output: number; cacheRead: number; cacheWrite: number }
): void {
  const run = runForSession(sessionId)
  if (!run) return
  db()
    .prepare(
      `update runs set input_tokens = input_tokens + ?, output_tokens = output_tokens + ?,
                       cache_read_tokens = cache_read_tokens + ?, cache_write_tokens = cache_write_tokens + ?
        where id = ?`
    )
    .run(tokens.input, tokens.output, tokens.cacheRead, tokens.cacheWrite, run.id)

  // ⛔ The run is charged, the **task's budget is not** — for a review only. That budget gates this
  // task's own admission and overrun, and a grade of the work must never be able to push the work
  // over its budget. The two writes are split on `kind` for exactly that reason.
  if (run.taskId && run.kind === 'work') {
    const task = getTask(run.taskId)
    if (task) {
      const spent =
        task.budget.spentTokens + tokens.input + tokens.output + tokens.cacheRead + tokens.cacheWrite
      db()
        .prepare('update tasks set budget_json = ? where id = ?')
        // ⛔ The two token fields by name, not a spread. `task.budget` now also carries the derived
        // `spentUsd*` fields, and spreading them back into the column would persist an estimate
        // that is meant to be recomputed whenever a parallel run changes it.
        .run(JSON.stringify({ grantedTokens: task.budget.grantedTokens, spentTokens: spent }), task.id)
    }
  }
}

// ---------------------------------------------------------------------------- ordering

/** Highest priority first, then the nearest deadline, then FIFO by creation time. Deterministic and cheap. */
export function schedulingOrder(a: Task, b: Task): number {
  const byPriority = PRIORITY_ORDER[a.priority] - PRIORITY_ORDER[b.priority]
  if (byPriority !== 0) return byPriority
  const aDue = a.deadline ?? Number.POSITIVE_INFINITY
  const bDue = b.deadline ?? Number.POSITIVE_INFINITY
  if (aDue !== bDue) return aDue - bDue
  if (a.createdAt !== b.createdAt) return a.createdAt - b.createdAt
  return a.seq - b.seq
}

/**
 * Record that the finish instruction has been sent, so it is never sent twice.
 *
 * ⛔ Written *before* the prompt goes out, not after. A send that throws still counts as an ask: the
 * failure path hands the task to a person, and a retry loop that re-asked on every error would be
 * the same runaway the preemption guard exists to prevent.
 */
export function markFinishAsked(taskId: string): void {
  db().prepare('update tasks set finish_asked_at = ?, updated_at = ? where id = ?').run(
    Date.now(),
    Date.now(),
    taskId
  )
}

/**
 * Record that the conflict-resolution instruction has been sent, so it is never sent twice.
 *
 * ⛔ Separate from `markFinishAsked` on purpose — see the migration. Written *before* the prompt
 * goes out, for the same reason: a send that throws still counts as an ask, and the failure path
 * hands the task to a person rather than trying again.
 */
export function markConflictAsked(taskId: string): void {
  db().prepare('update tasks set conflict_asked_at = ?, updated_at = ? where id = ?').run(
    Date.now(),
    Date.now(),
    taskId
  )
}

/** Record the one automatic recovery attempt. A second failure belongs to a person, not a loop. */
export function markResolveRetryAsked(taskId: string): void {
  db().prepare('update tasks set resolve_retry_asked_at = ?, updated_at = ? where id = ?').run(
    Date.now(),
    Date.now(),
    taskId
  )
}
