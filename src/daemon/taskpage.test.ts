import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import {
  statusesForViews,
  TASK_VIEWS,
  TASK_VIEW_ORDER,
  viewForStatus,
  type TaskStatus,
  type TaskView
} from '@shared/tasks.js'

/**
 * Filtering and paging the task table.
 *
 * ⛔ This moved into the daemon rather than staying in React, and the reason is the event stream: the
 * list re-fetches on every `task.changed` the fleet emits — several a second on a working fleet — so
 * shipping every task in a project across the boundary each time to throw most of them away is a
 * cost that grows with exactly the thing paging exists to survive.
 *
 * The three ways this goes silently wrong, each pinned below:
 *   1. **A bucket that misses a status.** It vanishes from every view except All, and nobody notices
 *      until a task somebody is waiting on is in it.
 *   2. **Counts that follow the filter.** `Needs you 0` while three tasks wait on you, because you
 *      happened to be looking at Done.
 *   3. **An unstable sort.** A pager over an order that is not total drops and repeats rows between
 *      pages, and both look like data loss.
 */

let dir: string
let db: typeof import('./db.js')
let tasks: typeof import('./tasks.js')
let activity: typeof import('./activity.js')

const OTHER_PROJECT = 'other-project'

const ALL_STATUSES: TaskStatus[] = [
  'ready',
  'blocked',
  'scheduled',
  'assigned',
  'running',
  'awaiting_human',
  'paused_quota',
  'paused_user',
  'landing_queued',
  'cancelling',
  'cancelled',
  'completed',
  'failed'
]

beforeAll(async () => {
  dir = mkdtempSync(join(tmpdir(), 'agentyard-taskpage-'))
  process.env.WARMSTART_DATA_DIR = dir
  db = await import('./db.js')
  tasks = await import('./tasks.js')
  activity = await import('./activity.js')
  db.openDb(join(dir, 'taskpage.db'))
  // A real row, because `tasks.project_id` is a foreign key. Filtering by a project that does not
  // exist is not the case under test here.
  db.db()
    .prepare(
      `insert into projects (id, name, root, vcs, config_json, created_at)
       values (?,?,?,?,'{}',?)`
    )
    .run(OTHER_PROJECT, 'other', join(dir, 'other'), 'none', Date.now())
})

beforeEach(() => {
  db.db().exec('delete from task_deps')
  db.db().exec('delete from tasks')
})

afterAll(() => {
  db.closeDb()
  try {
    rmSync(dir, { recursive: true, force: true })
  } catch {
    // A held file handle on Windows is not a test failure.
  }
})

const at = (title: string, status: TaskStatus, projectId?: string): string => {
  const t = tasks.createTask(projectId ? { title, projectId } : { title })
  tasks.setStatus(t.id, status)
  return t.id
}

// ---------------------------------------------------------------------------- the buckets

describe('the buckets a status can be in', () => {
  it('puts every status in a bucket', () => {
    // ⛔ The failure this exists for, and it is a *future* one: somebody adds a status to TaskStatus
    // and not to TASK_VIEWS, and every task in it becomes unreachable from any chip. Nothing else in
    // the app would complain — the table still renders, the counts still add up, and the rows are
    // simply gone.
    const missing = ALL_STATUSES.filter((s) => viewForStatus(s) === null)
    expect(missing).toEqual([])
  })

  it('puts every status in exactly one bucket', () => {
    // ⭐ Disjointness is what makes a multi-select a plain union. A status in two buckets would be
    // returned once by the query and counted twice by the chips, so the numbers above the table
    // would disagree with the table — and only when two particular chips were selected together.
    for (const status of ALL_STATUSES) {
      const holding = Object.entries(TASK_VIEWS).filter(([, list]) =>
        (list as readonly string[]).includes(status)
      )
      expect(holding.map(([view]) => view)).toHaveLength(1)
    }
  })

  it('names no status that is not a status', () => {
    // The other direction: a bucket referring to a status that was renamed away silently narrows
    // itself, and a chip that quietly matches less than it says is worse than one that errors.
    for (const list of Object.values(TASK_VIEWS)) {
      for (const status of list) expect(ALL_STATUSES).toContain(status)
    }
  })

  it('draws every bucket exactly once, so a chip cannot go missing from the row', () => {
    expect(TASK_VIEW_ORDER.map((v) => v.id).sort()).toEqual(Object.keys(TASK_VIEWS).sort())
  })

  it('reads an empty selection as no filter rather than as nothing', () => {
    // ⛔ All is the *empty* selection. Reading it as "match none" would render an empty table for the
    // default view, which is the first thing anybody sees.
    expect(statusesForViews([])).toEqual([])
  })

  it('unions the statuses of several buckets', () => {
    const picked = statusesForViews(['needs_you', 'done'])
    expect(picked).toContain('awaiting_human')
    expect(picked).toContain('paused_user')
    expect(picked).toContain('completed')
    expect(picked).not.toContain('running')
  })
})

// ---------------------------------------------------------------------------- filtering

describe('showing only the buckets that were asked for', () => {
  beforeEach(() => {
    at('running one', 'running')
    at('waiting on me', 'awaiting_human')
    at('parked', 'paused_user')
    at('finished', 'completed')
    at('broken', 'failed')
  })

  it('returns everything when nothing is selected', () => {
    expect(tasks.pageTasks({}).tasks).toHaveLength(5)
    expect(tasks.pageTasks({ views: [] }).total).toBe(5)
  })

  it('returns one bucket', () => {
    const page = tasks.pageTasks({ views: ['done'] })
    expect(page.tasks.map((t) => t.title)).toEqual(['finished'])
    expect(page.total).toBe(1)
  })

  it('returns the union of several, with each row once', () => {
    // ⭐ The property the whole multi-select rests on. Two buckets that overlapped would return the
    // same task twice here, and React would draw two rows with the same key.
    const page = tasks.pageTasks({ views: ['needs_you', 'done'] })
    const titles = page.tasks.map((t) => t.title).sort()
    expect(titles).toEqual(['finished', 'parked', 'waiting on me'])
    expect(new Set(page.tasks.map((t) => t.id)).size).toBe(3)
    expect(page.total).toBe(3)
  })

  it('hides deleted tasks, and counts them nowhere', () => {
    const gone = at('deleted', 'completed')
    db.db().prepare('update tasks set deleted_at = ? where id = ?').run(Date.now(), gone)
    const page = tasks.pageTasks({ views: ['done'] })
    expect(page.tasks.map((t) => t.title)).toEqual(['finished'])
    expect(page.total).toBe(1)
    expect(page.counts.done).toBe(1)
  })

  it('keeps to one project', () => {
    at('elsewhere', 'running', OTHER_PROJECT)
    const page = tasks.pageTasks({ projectId: OTHER_PROJECT })
    expect(page.tasks.map((t) => t.title)).toEqual(['elsewhere'])
    expect(page.total).toBe(1)
  })
})

// ---------------------------------------------------------------------------- the counts

describe('the numbers on the chips', () => {
  beforeEach(() => {
    at('a', 'running')
    at('b', 'running')
    at('c', 'awaiting_human')
    at('d', 'completed')
  })

  it('counts each bucket', () => {
    const { counts } = tasks.pageTasks({})
    expect(counts).toEqual({ active: 2, needs_you: 1, blocked: 0, done: 1, failed: 0 })
  })

  it('does not follow the selection', () => {
    // ⭐ The bug worth pinning. A chip whose count reflected the current filter would read
    // `Needs you 0` while somebody was waiting on you, purely because you were looking at Done — so
    // the number would only ever be right for the chip you had already clicked.
    expect(tasks.pageTasks({ views: ['done'] }).counts).toEqual(
      tasks.pageTasks({}).counts
    )
  })

  it('does not follow the page either', () => {
    // ⚠️ Counts are over the whole scope, not the rows returned. A count computed from `tasks.length`
    // would be capped by the page size, so it would be correct on page one of a short list and wrong
    // everywhere else — the hardest version of this to notice.
    expect(tasks.pageTasks({ limit: 1 }).counts.active).toBe(2)
  })

  it('still follows the project', () => {
    // ⛔ Scope is not selection. The chips describe *this project's* work; a fleet-wide count above a
    // project's table would send somebody looking for tasks that are not on the screen.
    at('elsewhere', 'running', OTHER_PROJECT)
    expect(tasks.pageTasks({ projectId: OTHER_PROJECT }).counts.active).toBe(1)
  })

  it('reports zero for a bucket with nothing in it, rather than leaving it out', () => {
    // A missing key renders as `undefined` in a chip. Every bucket answers.
    const { counts } = tasks.pageTasks({})
    for (const view of Object.keys(TASK_VIEWS) as TaskView[]) {
      expect(typeof counts[view]).toBe('number')
    }
  })
})

// ---------------------------------------------------------------------------- paging

describe('handing back one page at a time', () => {
  beforeEach(() => {
    for (let i = 0; i < 5; i++) at(`task ${i}`, 'running')
  })

  it('returns the page asked for, and the total behind it', () => {
    const page = tasks.pageTasks({ limit: 2, offset: 0 })
    expect(page.tasks).toHaveLength(2)
    expect(page.total).toBe(5)
  })

  it('walks the whole list without dropping or repeating a row', () => {
    // ⭐ What an unstable sort breaks, and it breaks it invisibly: every page renders, and one task
    // is simply never seen while another appears twice. These tasks are filed in the same
    // millisecond, which is the case that has no answer without a tie-break.
    const seen: string[] = []
    for (let offset = 0; offset < 5; offset += 2) {
      seen.push(...tasks.pageTasks({ limit: 2, offset }).tasks.map((t) => t.id))
    }
    expect(seen).toHaveLength(5)
    expect(new Set(seen).size).toBe(5)
  })

  it('returns an empty page past the end, and still says how many there are', () => {
    const page = tasks.pageTasks({ limit: 2, offset: 99 })
    expect(page.tasks).toEqual([])
    expect(page.total).toBe(5)
    expect(page.counts.active).toBe(5)
  })

  it('caps what one call can be asked for', () => {
    // ⛔ A bound, not a preference. This is reachable from anything that can call the RPC, and an
    // unbounded page is a request to serialise the table into a websocket frame.
    expect(tasks.taskPageSize(10_000)).toBe(200)
    expect(tasks.taskPageSize(0)).toBe(1)
    expect(tasks.taskPageSize(-1)).toBe(1)
    expect(tasks.taskPageSize()).toBe(50)
  })
})

// ---------------------------------------------------------------------------- ordering

describe('what order they come back in', () => {
  it('puts the most recently touched first by default', () => {
    const older = at('older', 'running')
    const newer = at('newer', 'running')
    db.db().prepare('update tasks set updated_at = ? where id = ?').run(1_000, older)
    db.db().prepare('update tasks set updated_at = ? where id = ?').run(2_000, newer)
    expect(tasks.pageTasks({}).tasks.map((t) => t.title)).toEqual(['newer', 'older'])
  })

  it('orders by when it was filed when asked to', () => {
    const first = at('filed first', 'running')
    const second = at('filed second', 'running')
    db.db().prepare('update tasks set created_at = ? where id = ?').run(1_000, first)
    db.db().prepare('update tasks set created_at = ? where id = ?').run(2_000, second)
    expect(tasks.pageTasks({ sort: 'created', asc: true }).tasks.map((t) => t.title)).toEqual([
      'filed first',
      'filed second'
    ])
  })

  it('orders by task number when asked to', () => {
    at('one', 'running')
    at('two', 'running')
    expect(tasks.pageTasks({ sort: 'seq', asc: true }).tasks.map((t) => t.seq)).toEqual([1, 2])
    expect(tasks.pageTasks({ sort: 'seq' }).tasks.map((t) => t.seq)).toEqual([2, 1])
  })

  it('breaks a tie on the task number, in the direction it was asked for', () => {
    // ⚠️ Two tasks filed in the same millisecond — which the plan decomposer produces routinely —
    // have no order at all without a tie-break, and a pager over a partial order drops and repeats
    // rows between pages. Both look like data loss.
    //
    // ⛔ Asserted as an **order**, not as "asked twice, answered the same". That weaker version
    // passed with the tie-break deleted: SQLite happens to fall back to rowid, which is stable and
    // is also insertion order — so the test agreed with itself while pinning nothing. The direction
    // is what rowid cannot fake, because it never reverses.
    for (let i = 0; i < 4; i++) at(`same instant ${i}`, 'running')
    db.db().exec('update tasks set updated_at = 5000')
    expect(tasks.pageTasks({}).tasks.map((t) => t.seq)).toEqual([4, 3, 2, 1])
    expect(tasks.pageTasks({ asc: true }).tasks.map((t) => t.seq)).toEqual([1, 2, 3, 4])
  })

  it('orders by title without splitting the list at the case boundary', () => {
    // ⚠️ Without `collate nocase` this reads as two lists: every capitalised prompt above every
    // lower-case one, which is not what anybody clicking a Title header is asking for.
    at('beta', 'running')
    at('Alpha', 'running')
    at('gamma', 'running')
    expect(tasks.pageTasks({ sort: 'title', asc: true }).tasks.map((t) => t.title)).toEqual([
      'Alpha',
      'beta',
      'gamma'
    ])
  })

  it('sorts an ungraded task last whichever way the quality column points', () => {
    // ⛔ Ungraded is not zero. 200 tasks nobody has reviewed at the head of the descending sort is
    //    the column's whole purpose buried under its own absence.
    const graded = at('graded', 'completed')
    at('never reviewed', 'completed')
    db.db().prepare('update tasks set quality_review_score = 7.5 where id = ?').run(graded)
    expect(tasks.pageTasks({ sort: 'quality' }).tasks.map((t) => t.title)[0]).toBe('graded')
    expect(tasks.pageTasks({ sort: 'quality', asc: true }).tasks.map((t) => t.title)[0]).toBe(
      'graded'
    )
  })

  it('orders by semantic status rank descending and reverses when ascending', () => {
    const descending: TaskStatus[] = [
      'running',
      'assigned',
      'landing_queued',
      'cancelling',
      'ready',
      'awaiting_human',
      'paused_user',
      'paused_quota',
      'blocked',
      'scheduled',
      'failed',
      'cancelled',
      'completed'
    ]
    // Create in scrambled order, including two `running` tasks to test seq tie-breaking.
    const createOrder: TaskStatus[] = [
      'completed',
      'blocked',
      'running',
      'paused_quota',
      'cancelled',
      'awaiting_human',
      'scheduled',
      'failed',
      'paused_user',
      'ready',
      'cancelling',
      'landing_queued',
      'assigned',
      'running'
    ]
    const runningSeqs: number[] = []
    for (let i = 0; i < createOrder.length; i++) {
      const status = createOrder[i]!
      const id = at(`status-${status}-${i}`, status)
      if (status === 'running') {
        const seq = tasks.getTask(id)!.seq
        runningSeqs.push(seq)
      }
    }
    const [firstRunningSeq, secondRunningSeq] = runningSeqs.sort((a, b) => a - b)

    const descDefault = tasks.pageTasks({ sort: 'status' }).tasks
    const descExplicit = tasks.pageTasks({ sort: 'status', asc: false }).tasks
    expect(descDefault.map((t) => t.id)).toEqual(descExplicit.map((t) => t.id))
    expect(descExplicit.map((t) => t.status)).toEqual(['running', ...descending])
    expect(descExplicit.slice(0, 2).map((t) => t.seq)).toEqual([secondRunningSeq, firstRunningSeq])

    const asc = tasks.pageTasks({ sort: 'status', asc: true }).tasks
    expect(asc.map((t) => t.status)).toEqual([...descending].reverse().concat('running'))
    expect(asc.slice(-2).map((t) => t.seq)).toEqual([firstRunningSeq, secondRunningSeq])

    // Pagination slices the semantic order stably without drops or duplicates.
    const paged: string[] = []
    for (let offset = 0; offset < createOrder.length; offset += 4) {
      paged.push(...tasks.pageTasks({ sort: 'status', asc: false, limit: 4, offset }).tasks.map((t) => t.id))
    }
    expect(paged).toEqual(descExplicit.map((t) => t.id))
  })
})

/**
 * The five columns SQLite cannot order.
 *
 * ⛔ **Active time and a price are computed after the row is read** — the first from the task's runs
 * minus every stretch spent waiting on a person, the second from an account's billing window — so
 * there is no expression an `order by` could name. `pageTasks` loads the whole filtered set and
 * slices it afterwards, and these pin that the slice is still a page: ordered, total, and tie-broken
 * on `seq` exactly as the SQL path is.
 */
describe('ordering by a column the database cannot see', () => {
  it('sorts by the type shown in the table before paging', () => {
    tasks.createTask({ title: 'single', kind: 'work' })
    tasks.createTask({ title: 'conversation', kind: 'conversation' })
    tasks.createTask({ title: 'split', kind: 'plan' })
    tasks.createTask({ title: 'debate', kind: 'debate' })
    const sorted = ['conversation', 'debate', 'split', 'single']
    expect(tasks.pageTasks({ sort: 'kind', asc: true }).tasks.map((t) => t.title)).toEqual(sorted)
    expect(tasks.pageTasks({ sort: 'kind', asc: false }).tasks.map((t) => t.title)).toEqual([...sorted].reverse())
    expect(tasks.pageTasks({ sort: 'kind', asc: true, limit: 2, offset: 2 }).tasks.map((t) => t.title)).toEqual(sorted.slice(2))
  })

  const withDeps = (title: string, deps: number): string => {
    const id = at(title, 'running')
    for (let i = 0; i < deps; i++) {
      const other = at(`${title} dep ${i}`, 'running')
      tasks.addDependency(id, other)
    }
    return id
  }

  it('orders by how many tasks a task waits on, in both directions', () => {
    withDeps('two deps', 2)
    withDeps('one dep', 1)
    const most = tasks.pageTasks({ sort: 'dep' }).tasks[0]
    expect(most?.title).toBe('two deps')
    expect(tasks.pageTasks({ sort: 'dep', asc: true }).tasks[0]?.dependsOn.length).toBe(0)
  })

  it('pages a derived sort without dropping or repeating a row', () => {
    // ⭐ The failure paging exists to avoid, and the one a slice can reintroduce: every page renders
    //    and one task is simply never seen. Five tasks, three pages of two.
    for (let i = 0; i < 5; i++) at(`derived ${i}`, 'running')
    const seen: string[] = []
    for (let offset = 0; offset < 5; offset += 2) {
      seen.push(...tasks.pageTasks({ sort: 'took', limit: 2, offset }).tasks.map((t) => t.id))
    }
    expect(seen).toHaveLength(5)
    expect(new Set(seen).size).toBe(5)
  })

  it('still reports the total over the whole filtered set, not over the slice', () => {
    for (let i = 0; i < 5; i++) at(`derived ${i}`, 'running')
    expect(tasks.pageTasks({ sort: 'price', limit: 2 }).total).toBe(5)
  })

  it('falls back to the default order when asked for a column that does not exist', () => {
    // ⛔ These params arrive over the RPC. An unrecognised value must not fall through to whatever
    //    the derived comparator's last branch happens to be.
    for (let i = 0; i < 3; i++) at(`unknown sort ${i}`, 'running')
    const bogus = { sort: 'whatever' } as unknown as Parameters<typeof tasks.pageTasks>[0]
    expect(tasks.pageTasks(bogus).tasks.map((t) => t.seq)).toEqual(
      tasks.pageTasks({ sort: 'updated' }).tasks.map((t) => t.seq)
    )
  })

  it('sorts a task nobody could price last in both directions', () => {
    // ⛔ Unpriced is not free, so it does not sort as $0.00 — see AGENTS.md on absent numbers.
    for (let i = 0; i < 3; i++) at(`unpriced ${i}`, 'running')
    // ⚠️ Nothing here has a price at all, so the whole page is the null case and `seq` decides it.
    expect(tasks.pageTasks({ sort: 'price' }).tasks.map((t) => t.seq)).toEqual([3, 2, 1])
    expect(tasks.pageTasks({ sort: 'price', asc: true }).tasks.map((t) => t.seq)).toEqual([1, 2, 3])
  })
})

// ---------------------------------------------------------------------------- searching

describe('searching tasks', () => {
  beforeEach(() => {
    at('Fix the login modal bug', 'running')
    at('Refactor auth service', 'completed')
    at('Update documentation', 'awaiting_human')
  })

  it('filters by title query case-insensitively', () => {
    const page = tasks.pageTasks({ query: 'login' })
    expect(page.tasks).toHaveLength(1)
    expect(page.tasks[0]?.title).toBe('Fix the login modal bug')
    expect(page.total).toBe(1)
  })

  it('matches task sequence number via #seq, t<seq>, or bare number', () => {
    const firstSeq = tasks.pageTasks({ sort: 'seq', asc: true }).tasks[0]?.seq
    expect(firstSeq).toBeDefined()
    const pageWithT = tasks.pageTasks({ query: `t${firstSeq}` })
    expect(pageWithT.tasks.map((t) => t.seq)).toContain(firstSeq)

    const pageWithHash = tasks.pageTasks({ query: `#${firstSeq}` })
    expect(pageWithHash.tasks.map((t) => t.seq)).toContain(firstSeq)

    const pageWithNum = tasks.pageTasks({ query: `${firstSeq}` })
    expect(pageWithNum.tasks.map((t) => t.seq)).toContain(firstSeq)
  })

  it('filters counts to reflect the search query across views', () => {
    const page = tasks.pageTasks({ query: 'auth' })
    expect(page.total).toBe(1)
    expect(page.counts).toEqual({ active: 0, needs_you: 0, blocked: 0, done: 1, failed: 0 })
  })

  it('returns empty results when query matches nothing', () => {
    const page = tasks.pageTasks({ query: 'nonexistent-xyz-term' })
    expect(page.tasks).toHaveLength(0)
    expect(page.total).toBe(0)
    expect(page.counts).toEqual({ active: 0, needs_you: 0, blocked: 0, done: 0, failed: 0 })
  })

  it('filters by branch name when present', () => {
    const tId = at('Task with custom branch', 'running')
    db.db().prepare('update tasks set branch = ? where id = ?').run('feature/payment-v2', tId)
    const page = tasks.pageTasks({ query: 'payment-v2' })
    expect(page.tasks).toHaveLength(1)
    expect(page.tasks[0]?.id).toBe(tId)
  })
})

describe('live activity in Updated column and sort (t1711)', () => {
  const createdIds: string[] = []

  beforeEach(() => {
    vi.useFakeTimers()
    createdIds.length = 0
  })

  it('surfaces lastActivityAt on running/assigned tasks and sorts updated by it without bumping DB updated_at', () => {
    const base = 1_700_000_000_000
    vi.setSystemTime(base)
    const runId = at('running task', 'running')
    const assignedId = at('assigned task', 'assigned')
    const midId = at('mid task', 'ready')
    createdIds.push(runId, assignedId, midId)

    try {
      db.db().prepare('update tasks set updated_at = ? where id = ?').run(base, runId)
      db.db().prepare('update tasks set updated_at = ? where id = ?').run(base + 1_000, assignedId)
      db.db().prepare('update tasks set updated_at = ? where id = ?').run(base + 60_000, midId)

      vi.setSystemTime(base + 120_000)
      activity.noteActivity(runId, '[run: cargo test]', undefined, 'message')
      vi.setSystemTime(base + 90_000)
      activity.noteActivity(assignedId, 'claiming workspace', undefined, 'message')

      const got = tasks.getTask(runId)
      expect(got?.updatedAt).toBe(base)
      expect(got?.lastActivityAt).toBe(base + 120_000)

      const desc = tasks.pageTasks({ sort: 'updated', asc: false })
      expect(desc.tasks.map((t) => t.id)).toEqual([runId, assignedId, midId])
      expect(desc.tasks[0]?.updatedAt).toBe(base)
      expect(desc.tasks[0]?.lastActivityAt).toBe(base + 120_000)
      expect(desc.tasks[1]?.lastActivityAt).toBe(base + 90_000)
      expect(desc.tasks[2]?.lastActivityAt).toBeNull()

      const asc = tasks.pageTasks({ sort: 'updated', asc: true })
      expect(asc.tasks.map((t) => t.id)).toEqual([midId, assignedId, runId])

      // Once settled (peephole tail still retained), lastActivityAt is null and updated_at governs order.
      db.db().prepare("update tasks set status = 'completed', updated_at = ? where id = ?").run(base, runId)
      const after = tasks.pageTasks({ sort: 'updated', asc: false })
      expect(after.tasks.map((t) => t.id)).toEqual([assignedId, midId, runId])
      expect(after.tasks[2]?.lastActivityAt).toBeNull()
    } finally {
      for (const id of createdIds) activity.clearActivity(id)
      vi.useRealTimers()
    }
  })
})
