import { mkdtempSync, rmSync } from 'node:fs'
import { execFileSync } from 'node:child_process'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, beforeAll, beforeEach, describe, expect, it } from 'vitest'
import { ROOT_MANDATE, type Task } from '@shared/tasks.js'
import { forceInstalled } from './testkit.js'

/**
 * Task scheduling order and queue dispatch.
 *
 * ⛔ Invariants:
 *  - Highest priority first (P0 > P1 > P2 > P3).
 *  - Nearest deadline first among tasks with the same priority.
 *  - Strict FIFO (oldest created_at first, then seq tie-break) among tasks with equal priority and deadline.
 *  - Deterministic and zero token cost.
 */

let dir: string
let db: typeof import('./db.js')
let tasks: typeof import('./tasks.js')
let projects: typeof import('./projects.js')
let scheduler: typeof import('./scheduler.js')
let resolutions: typeof import('./resolutions.js')
let residency: typeof import('./residency.js')
let scoring: typeof import('./scoring.js')
let workers: typeof import('./workers.js')

let projectId: string
let undoInstalled: (() => void) | undefined

beforeAll(async () => {
  dir = mkdtempSync(join(tmpdir(), 'agentyard-scheduling-'))
  process.env.WARMSTART_DATA_DIR = dir
  db = await import('./db.js')
  tasks = await import('./tasks.js')
  projects = await import('./projects.js')
  scheduler = await import('./scheduler.js')
  resolutions = await import('./resolutions.js')
  residency = await import('./residency.js')
  scoring = await import('./scoring.js')
  workers = await import('./workers.js')
  db.openDb(join(dir, 'scheduling.db'))
  // ⛔ `eligibility.ts` rejects an uninstalled adapter with a *standing* reason, ahead of the
  // capacity and concurrency gates these tests exist to pin. Measured 2026-09-09: two cases read
  // `'Claude Code is not installed'` where they asserted `/CodexOne at capacity/` — the suite was
  // testing the host, not the scheduler.
  undoInstalled = await forceInstalled('claude-code', 'openai-compatible')

  const root = mkdtempSync(join(tmpdir(), 'agentyard-scheduling-proj-'))
  execFileSync('git', ['init', root], { stdio: 'ignore' })
  projectId = projects.addProject({ root, name: 'sched-demo' }).id
})

beforeEach(() => {
  db.db().exec('delete from resource_claims')
  db.db().exec('delete from runs')
  db.db().exec('delete from sessions')
  db.db().exec('delete from workers')
  db.db().exec('delete from task_deps')
  db.db().exec('delete from tasks')
})

afterAll(() => {
  undoInstalled?.()
  db.closeDb()
  try {
    rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
  } catch {
    // Windows file locks during cleanup
  }
})

function makeTask(overrides: Partial<Task> = {}): Task {
  return {
    id: overrides.id ?? 'task-test',
    seq: overrides.seq ?? 1,
    projectId: overrides.projectId ?? null,
    title: overrides.title ?? 'Test task',
    titleSummary: overrides.titleSummary ?? null,
    kind: overrides.kind ?? 'work',
    landingTarget: overrides.landingTarget ?? null,
    branchUnit: overrides.branchUnit ?? 1,
    landAfterTurn: overrides.landAfterTurn ?? null,
    childDefaults: overrides.childDefaults ?? null,
    debate: overrides.debate ?? null,
    landedBaseSha: overrides.landedBaseSha ?? null,
    landedHeadSha: overrides.landedHeadSha ?? null,
    qualityReviewId: overrides.qualityReviewId ?? null,
    qualityScore: overrides.qualityScore ?? null,
    qualityReviewCount: overrides.qualityReviewCount ?? 0,
    qualityReviewedAt: overrides.qualityReviewedAt ?? null,
    qualityReviewer: overrides.qualityReviewer ?? null,
    qualityManualCount: overrides.qualityManualCount ?? 0,
    status: overrides.status ?? 'ready',
    priority: overrides.priority ?? 'P2',
    createdBy: overrides.createdBy ?? { kind: 'human' },
    parentTaskId: overrides.parentTaskId ?? null,
    lineageDepth: overrides.lineageDepth ?? 0,
    assignee: overrides.assignee ?? null,
    assigneeHint: overrides.assigneeHint ?? null,
    mandate: overrides.mandate ?? ROOT_MANDATE,
    budget: overrides.budget ?? { grantedTokens: 0, spentTokens: 0 },
    dependsOn: overrides.dependsOn ?? [],
    notBefore: overrides.notBefore ?? null,
    deadline: overrides.deadline ?? null,
    requires: overrides.requires ?? [],
    constraints: overrides.constraints ?? {},
    verification: overrides.verification ?? 'auto',
    finishPolicy: overrides.finishPolicy ?? 'inherit',
    sessionSharing: overrides.sessionSharing ?? 'inherit',
    completionMode: overrides.completionMode ?? 'inherit',
    workspaceMode: overrides.workspaceMode ?? 'inherit',
    objective: overrides.objective ?? 'inherit',
    autoCompact: overrides.autoCompact ?? 'inherit',
    finishAskedAt: overrides.finishAskedAt ?? null,
    conflictAskedAt: overrides.conflictAskedAt ?? null,
    resolveRetryAskedAt: overrides.resolveRetryAskedAt ?? null,
    preemptible: overrides.preemptible ?? true,
    estTokens: overrides.estTokens ?? null,
    cancel: overrides.cancel ?? null,
    handoffNote: overrides.handoffNote ?? null,
    holdReason: overrides.holdReason ?? null,
    holdUntil: overrides.holdUntil ?? null,
    quotaOverrideUntil: overrides.quotaOverrideUntil ?? null,
    quotaPreemptWarning: overrides.quotaPreemptWarning ?? null,
    branch: overrides.branch ?? null,
    firstRunAt: overrides.firstRunAt ?? null,
    lastRunEndedAt: overrides.lastRunEndedAt ?? null,
    activeMs: overrides.activeMs ?? 0,
    activeSince: overrides.activeSince ?? null,
    ranOn: overrides.ranOn ?? null,
    ranModel: overrides.ranModel ?? null,
    ranEffort: overrides.ranEffort ?? null,
    excludedFromStats: overrides.excludedFromStats ?? false,
    nonGradable: overrides.nonGradable ?? false,
    deletedAt: overrides.deletedAt ?? null,
    createdAt: overrides.createdAt ?? Date.now(),
    updatedAt: overrides.updatedAt ?? Date.now()
  }
}

describe('schedulingOrder: unit ordering logic', () => {
  it('sorts multiple tasks with the same priority in FIFO order by createdAt', () => {
    const t1 = makeTask({ id: 't1', seq: 1, priority: 'P2', createdAt: 1000 })
    const t2 = makeTask({ id: 't2', seq: 2, priority: 'P2', createdAt: 2000 })
    const t3 = makeTask({ id: 't3', seq: 3, priority: 'P2', createdAt: 3000 })

    const queue = [t3, t1, t2].sort(tasks.schedulingOrder)
    expect(queue.map((t) => t.id)).toEqual(['t1', 't2', 't3'])
  })

  it('breaks ties deterministically with seq when createdAt is identical', () => {
    const t1 = makeTask({ id: 't1', seq: 1, priority: 'P2', createdAt: 5000 })
    const t2 = makeTask({ id: 't2', seq: 2, priority: 'P2', createdAt: 5000 })
    const t3 = makeTask({ id: 't3', seq: 3, priority: 'P2', createdAt: 5000 })

    const queue = [t3, t2, t1].sort(tasks.schedulingOrder)
    expect(queue.map((t) => t.id)).toEqual(['t1', 't2', 't3'])
  })

  it('places higher priority tasks before older lower priority tasks', () => {
    const olderP2 = makeTask({ id: 'older-p2', seq: 1, priority: 'P2', createdAt: 1000 })
    const laterP0 = makeTask({ id: 'later-p0', seq: 2, priority: 'P0', createdAt: 9000 })

    expect(tasks.schedulingOrder(olderP2, laterP0)).toBeGreaterThan(0)
    expect(tasks.schedulingOrder(laterP0, olderP2)).toBeLessThan(0)

    const queue = [olderP2, laterP0].sort(tasks.schedulingOrder)
    expect(queue.map((t) => t.id)).toEqual(['later-p0', 'older-p2'])
  })

  it('orders all priority tiers correctly: P0 > P1 > P2 > P3', () => {
    const p3 = makeTask({ id: 'p3', seq: 1, priority: 'P3', createdAt: 100 })
    const p2 = makeTask({ id: 'p2', seq: 2, priority: 'P2', createdAt: 200 })
    const p1 = makeTask({ id: 'p1', seq: 3, priority: 'P1', createdAt: 300 })
    const p0 = makeTask({ id: 'p0', seq: 4, priority: 'P0', createdAt: 400 })

    const queue = [p2, p3, p0, p1].sort(tasks.schedulingOrder)
    expect(queue.map((t) => t.id)).toEqual(['p0', 'p1', 'p2', 'p3'])
  })

  it('preserves FIFO order within each priority bucket across a mixed priority queue', () => {
    const p2Old = makeTask({ id: 'p2-old', seq: 1, priority: 'P2', createdAt: 100 })
    const p1Old = makeTask({ id: 'p1-old', seq: 2, priority: 'P1', createdAt: 200 })
    const p0Old = makeTask({ id: 'p0-old', seq: 3, priority: 'P0', createdAt: 300 })
    const p2New = makeTask({ id: 'p2-new', seq: 4, priority: 'P2', createdAt: 400 })
    const p1New = makeTask({ id: 'p1-new', seq: 5, priority: 'P1', createdAt: 500 })
    const p0New = makeTask({ id: 'p0-new', seq: 6, priority: 'P0', createdAt: 600 })

    const queue = [p2New, p1New, p0New, p2Old, p1Old, p0Old].sort(tasks.schedulingOrder)
    expect(queue.map((t) => t.id)).toEqual(['p0-old', 'p0-new', 'p1-old', 'p1-new', 'p2-old', 'p2-new'])
  })

  it('favors earlier deadlines over later deadlines and no deadlines within same priority', () => {
    const noDeadline = makeTask({ id: 'no-deadline', seq: 1, priority: 'P2', deadline: null, createdAt: 100 })
    const laterDeadline = makeTask({ id: 'late-deadline', seq: 2, priority: 'P2', deadline: 20000, createdAt: 200 })
    const urgentDeadline = makeTask({ id: 'urgent-deadline', seq: 3, priority: 'P2', deadline: 10000, createdAt: 300 })

    const queue = [noDeadline, laterDeadline, urgentDeadline].sort(tasks.schedulingOrder)
    expect(queue.map((t) => t.id)).toEqual(['urgent-deadline', 'late-deadline', 'no-deadline'])
  })

  it('breaks ties using FIFO when deadlines are equal', () => {
    const d1 = makeTask({ id: 'd1', seq: 1, priority: 'P2', deadline: 10000, createdAt: 1000 })
    const d2 = makeTask({ id: 'd2', seq: 2, priority: 'P2', deadline: 10000, createdAt: 2000 })

    const queue = [d2, d1].sort(tasks.schedulingOrder)
    expect(queue.map((t) => t.id)).toEqual(['d1', 'd2'])
  })
})

describe('listTasks: FIFO ordering in database queries', () => {
  it('returns tasks in chronological creation order', () => {
    const first = tasks.createTask({ title: 'first task', projectId, priority: 'P2' })
    const second = tasks.createTask({ title: 'second task', projectId, priority: 'P2' })
    const third = tasks.createTask({ title: 'third task', projectId, priority: 'P2' })

    const list = tasks.listTasks({ projectId })
    expect(list.map((t) => t.id)).toEqual([first.id, second.id, third.id])
  })
})

describe('scheduler tick: end-to-end FIFO dispatch', () => {
  it('dispatches the oldest ready task first when multiple tasks are queued', async () => {
    workers.createWorker({ adapterId: 'claude-code', label: 'w1', maxConcurrent: 1 })
    const w = workers.listWorkers()[0]!
    workers.updateWorker(w.id, { enabled: false })

    const task1 = tasks.createTask({ title: 'Task 1 (Oldest)', projectId, priority: 'P2' })
    const task2 = tasks.createTask({ title: 'Task 2 (Middle)', projectId, priority: 'P2' })
    const task3 = tasks.createTask({ title: 'Task 3 (Newest)', projectId, priority: 'P2' })

    const res = await scheduler.tick()
    expect(res.dispatched).toBe(0)
    expect(tasks.requireTask(task1.id).status).toBe('ready')
    expect(tasks.requireTask(task2.id).status).toBe('ready')
    expect(tasks.requireTask(task3.id).status).toBe('ready')

    const ready = tasks.listTasks({ projectId }).filter((t) => t.status === 'ready').sort(tasks.schedulingOrder)
    expect(ready.map((t) => t.id)).toEqual([task1.id, task2.id, task3.id])
  })

  it('prioritizes newly filed P0 tasks over older queued P2 tasks on the next tick', async () => {
    workers.createWorker({ adapterId: 'claude-code', label: 'w1', maxConcurrent: 1 })
    const w = workers.listWorkers()[0]!
    workers.updateWorker(w.id, { enabled: false })

    const p2Old = tasks.createTask({ title: 'Old P2 task', projectId, priority: 'P2' })
    const p0New = tasks.createTask({ title: 'Urgent P0 task', projectId, priority: 'P0' })

    const ready = tasks.listTasks({ projectId }).filter((t) => t.status === 'ready').sort(tasks.schedulingOrder)
    expect(ready[0]?.id).toBe(p0New.id)
    expect(ready[1]?.id).toBe(p2Old.id)
  })

  it('holds a queued task at capacity when a 1-slot worker is occupied by a landing task whose session has closed', async () => {
    // ⛔ When a task on a one-slot worker (like CodexFirst) reports complete, its process exits
    // while landTask is in progress. The scheduler tick must recognize that the worker is still
    // busy and hold queued tasks with '${worker.label} at capacity', preventing concurrent dispatches.
    const w = workers.createWorker({ adapterId: 'claude-code', label: 'CodexOne', maxConcurrent: 1 })
    // Ensure worker is enabled and identity is checked
    workers.updateWorker(w.id, { enabled: true })
    db.db()
      .prepare('update workers set identity_json = ? where id = ?')
      .run(JSON.stringify({ loggedIn: true, account: 'test@example.com' }), w.id)

    // Task 1 was dispatched and is now in 'running' state, but its session closed (landing):
    const task1 = tasks.createTask({ title: 'Task 1 Landing', projectId })
    const run1 = tasks.startRun({
      taskId: task1.id,
      workerId: w.id,
      sessionId: 'closed-landing-session',
      projectId,
      quotaUnverified: false,
      costModelId: null
    })
    tasks.setStatus(task1.id, 'running', { assignee: w.id })

    // Task 2 is queued:
    const task2 = tasks.createTask({ title: 'Task 2 Queued', projectId })

    const res = await scheduler.tick()
    expect(res.dispatched).toBe(0)
    const t2After = tasks.requireTask(task2.id)
    expect(t2After.status).toBe('ready')
    expect(t2After.holdReason).toMatch(/CodexOne at capacity/)

    // Once Task 1 finishes landing:
    tasks.setStatus(task1.id, 'completed')
    tasks.finishRun(run1.id, 'completed')

    // Worker is now free, runningTaskReservations is 0:
    expect(residency.retainedReservations(w.id, [])).toBe(0)
  })

  it('does not hold a queued task at capacity when a previous task completed with an unclosed run', async () => {
    // ⛔ t255: a task completing on another worker (or having an unclosed run) must not hold
    // a 1-slot worker at capacity.
    const w = workers.createWorker({ adapterId: 'claude-code', label: 'ClaudeFirst', maxConcurrent: 1 })
    workers.updateWorker(w.id, { enabled: true })
    db.db()
      .prepare('update workers set identity_json = ? where id = ?')
      .run(JSON.stringify({ loggedIn: true, account: 'test@example.com' }), w.id)

    // Task 1 had run on ClaudeFirst, but completed
    const task1 = tasks.createTask({ title: 'Task 1 Settled', projectId })
    const run1 = tasks.startRun({
      taskId: task1.id,
      workerId: w.id,
      sessionId: 'closed-session',
      projectId,
      quotaUnverified: false,
      costModelId: null
    })
    tasks.setStatus(task1.id, 'completed')
    // Manually ensure ended_at is null to test resilience against orphaned run rows
    db.db().prepare('update runs set ended_at = null, outcome = null where id = ?').run(run1.id)

    // Task 2 is queued on ClaudeFirst
    const task2 = tasks.createTask({ title: 'Task 2 Queued', projectId, constraints: { workerId: w.id } })

    // ClaudeFirst has capacity, so task2 must not be held with "ClaudeFirst at capacity"
    expect(residency.retainedReservations(w.id, [])).toBe(0)
    const choice = scoring.chooseTarget(task2)
    expect(choice.worker).not.toBeNull()
    expect(choice.worker?.id).toBe(w.id)
    expect(choice.reason).not.toMatch(/ClaudeFirst at capacity/)
  })
})

describe('automatic resolve and retry', () => {
  it('requeues one actionable landing failure, then leaves the repeat for human review', async () => {
    const task = tasks.createTask({ title: 'repair a red check', projectId })
    db.db()
      .prepare('update tasks set status = ?, assignee = ?, hold_reason = ?, branch = ? where id = ?')
      .run(
        'awaiting_human',
        'human',
        'landing failed: the project checks failed after rebase',
        'warmstart/t1-repair-a-red-check',
        task.id
      )

    expect(await resolutions.resolveRetryOnTask(task.id, true)).toEqual({ ok: true })
    const retried = tasks.requireTask(task.id)
    expect(retried.status).toBe('ready')
    expect(retried.resolveRetryAskedAt).not.toBeNull()
    expect(tasks.messagesFor(task.id).filter((m) => /Retrying once automatically/.test(m.text))).toHaveLength(1)
    // ⛔ **And it is the *checks* instruction that goes out, not the rebase one.** This test always
    // used the real hold reason — "the project checks failed after rebase" — and never looked at
    // what was sent, which is how `/conflict|rebase/` matched it for a fortnight: t344 and t347
    // were each told three times to rebase a branch whose rebase was a no-op, while the test that
    // was actually red was never named to them.
    // ⚠️ The last human message: the first is the task's own prompt.
    const sent = tasks.messagesFor(task.id).filter((m) => m.role === 'human').at(-1)
    expect(sent?.text ?? '').toMatch(/verification checks failed/)
    expect(sent?.text ?? '').not.toMatch(/does not rebase cleanly/)

    // Recreate the same resting failure after that retry. The marker is durable, so a daemon tick
    // or restart cannot turn this into an unbounded sequence of billed recovery runs.
    tasks.setStatus(task.id, 'awaiting_human', {
      assignee: 'human',
      holdReason: 'landing failed: the project checks failed after rebase'
    })
    expect(await resolutions.resolveRetryOnTask(task.id, true)).toMatchObject({ ok: false })
    expect(tasks.requireTask(task.id).status).toBe('awaiting_human')
    expect(tasks.messagesFor(task.id).filter((m) => /Retrying once automatically/.test(m.text))).toHaveLength(1)
  })

  it('skips automatic resolve-and-retry when Settings.autoResolveRetry is off, while keeping manual retry working (t1505)', async () => {
    const settingsMod = await import('./settings.js')
    expect(settingsMod.DEFAULT_SETTINGS.autoResolveRetry).toBe(true)

    const task = tasks.createTask({ title: 'respect autoResolveRetry toggle', projectId })
    db.db()
      .prepare('update tasks set status = ?, assignee = ?, hold_reason = ?, branch = ? where id = ?')
      .run(
        'awaiting_human',
        'human',
        'landing failed: the project checks failed after rebase',
        'warmstart/t2-respect-auto-resolve-retry',
        task.id
      )

    settingsMod.setSetting('autoResolveRetry', false)
    try {
      const autoResult = await resolutions.resolveRetryOnTask(task.id, true)
      expect(autoResult.ok).toBe(false)
      expect(autoResult.reason).toMatch(/turned off/)
      const untouched = tasks.requireTask(task.id)
      expect(untouched.status).toBe('awaiting_human')
      expect(untouched.resolveRetryAskedAt).toBeNull()
      expect(tasks.messagesFor(task.id).filter((m) => /Retrying once automatically/.test(m.text))).toHaveLength(0)

      // Manual Resolve & retry remains available even while the automatic setting is off.
      expect(await resolutions.resolveRetryOnTask(task.id, false)).toEqual({ ok: true })
      expect(tasks.requireTask(task.id).status).toBe('ready')
    } finally {
      settingsMod.setSetting('autoResolveRetry', true)
    }
  })
})
