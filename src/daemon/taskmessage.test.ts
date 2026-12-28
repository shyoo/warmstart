import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from 'vitest'
import type { DaemonEvent, Session } from '@shared/protocol.js'

/**
 * A note to a task has to reach every view of that task, not only the one that sent it.
 *
 * ⛔ `addMessage` emits nothing, and `continueTask` emits only when it moves the status. A task that
 * was `ready` therefore took the note into the store and told nobody: the UI suite's thread waited
 * 30s for it on the Windows CI runner (run 34872370257), while on a machine with a CLI the same task
 * was `running` and its run's own events refreshed the pane and hid the gap.
 */

let dir: string
let db: typeof import('./db.js')
let api: typeof import('./api.js')
let tasks: typeof import('./tasks.js')
let events: typeof import('./events.js')
let workers: typeof import('./workers.js')
let sessions: typeof import('./sessions.js')
let scheduler: typeof import('./scheduler.js')
let turnend: typeof import('./turnend.js')
let attachments: typeof import('./attachments.js')
let questions: typeof import('./questions.js')
let promptMod: typeof import('./prompt.js')
let activityMod: typeof import('./activity.js')
let seq = 0

function seedSession(workerId: string, adapterId: string): Session {
  seq += 1
  const id = `7a541000-0000-4000-8000-${String(seq).padStart(12, '0')}`
  const startedAt = Date.now()
  db.db()
    .prepare(
      `insert into sessions (id, worker_id, adapter_id, transport, cwd, state, purpose, started_at,
                             last_request_started_at, tokens_since_compact)
       values (?,?,?,?,?,?,?,?,?,0)`
    )
    .run(id, workerId, adapterId, 'stream', dir, 'live', 'work', startedAt, startedAt)
  return sessions.getSession(id)!
}

beforeAll(async () => {
  dir = mkdtempSync(join(tmpdir(), 'agentyard-taskmessage-'))
  process.env.WARMSTART_DATA_DIR = dir
  db = await import('./db.js')
  api = await import('./api.js')
  tasks = await import('./tasks.js')
  events = await import('./events.js')
  workers = await import('./workers.js')
  sessions = await import('./sessions.js')
  scheduler = await import('./scheduler.js')
  turnend = await import('./turnend.js')
  attachments = await import('./attachments.js')
  questions = await import('./questions.js')
  promptMod = await import('./prompt.js')
  activityMod = await import('./activity.js')
  db.openDb(join(dir, 'taskmessage.db'))
})

afterEach(() => {
  vi.restoreAllMocks()
  events.setEventSink(() => {})
})

afterAll(() => {
  events.setEventSink(() => {})
  db.closeDb()
  try {
    rmSync(dir, { recursive: true, force: true })
  } catch {
    // A held file handle on Windows is not a test failure.
  }
})

describe('task.message', () => {
  it('announces the task when the note leaves its status where it was', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const task = tasks.createTask({ title: 'a queued task someone writes to' })
    expect(task.status).toBe('ready')

    const heard: DaemonEvent[] = []
    events.setEventSink((e) => heard.push(e))
    const result = await handlers['task.message']({ id: task.id, text: 'Landed as `98f200ab`' })

    expect(result.outcome).toBe('queued')
    expect(heard.some((e) => e.type === 'task.changed' && e.task.id === task.id)).toBe(true)
  })

  it('and does not announce twice when the requeue already did', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const task = tasks.createTask({ title: 'a stopped task someone writes to' })
    tasks.setStatus(task.id, 'completed')

    const heard: DaemonEvent[] = []
    events.setEventSink((e) => heard.push(e))
    const result = await handlers['task.message']({ id: task.id, text: 'one more thing' })

    expect(result.outcome).toBe('requeued')
    expect(heard.filter((e) => e.type === 'task.changed' && e.task.id === task.id)).toHaveLength(1)
  })

  it('requeues a failed task back to ready with assignee null', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const task = tasks.createTask({ title: 'a failed task someone writes to' })
    tasks.setStatus(task.id, 'failed', { assignee: 'w-failed' })

    const result = await handlers['task.message']({ id: task.id, text: 'retry this please' })

    expect(result.outcome).toBe('requeued')
    const updated = tasks.requireTask(task.id)
    expect(updated.status).toBe('ready')
    expect(updated.assignee).toBeNull()
  })

  it('queues messages without interrupting an active turn when delivery is queue', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const worker = workers.createWorker({ adapterId: 'antigravity-cli', label: `w-agy-${++seq}`, enabled: false })
    const task = tasks.createTask({ title: 'Initial work' })
    const session = seedSession(worker.id, 'antigravity-cli')
    const run = tasks.startRun({
      taskId: task.id,
      workerId: worker.id,
      sessionId: session.id,
      projectId: null,
      quotaUnverified: true,
      costModelId: null
    })
    tasks.setStatus(task.id, 'running', { assignee: worker.id })
    tasks.markDelivered([tasks.messagesFor(task.id)[0]!.id])

    const sendSpy = vi.spyOn(sessions, 'sendPrompt').mockImplementation(() => {})
    const closeSpy = vi.spyOn(sessions, 'closeAndWait').mockResolvedValue(true)
    const heard: DaemonEvent[] = []
    events.setEventSink((e) => heard.push(e))

    const res = await handlers['task.message']({
      id: task.id,
      text: 'Do this next',
      delivery: 'queue'
    })

    expect(res.outcome).toBe('queued')
    expect(sendSpy).not.toHaveBeenCalled()
    expect(closeSpy).not.toHaveBeenCalled()
    expect(tasks.requireTask(task.id).status).toBe('running')
    expect(tasks.requireRun(run.id).endedAt).toBeNull()
    expect(tasks.queuedHumanFollowups(task.id).map((m) => m.text)).toEqual(['Do this next'])
    expect(heard.some((e) => e.type === 'task.changed' && e.task.id === task.id)).toBe(true)

    db.db().prepare('delete from sessions where id = ?').run(session.id)
    db.db().prepare('delete from workers where id = ?').run(worker.id)
  })

  it('requeues a resting task when delivery is queue', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const task = tasks.createTask({ title: 'Resting task' })
    tasks.setStatus(task.id, 'awaiting_human', { assignee: 'human', holdReason: 'your turn' })

    const res = await handlers['task.message']({
      id: task.id,
      text: 'Follow up',
      delivery: 'queue'
    })

    expect(res.outcome).toBe('requeued')
    expect(tasks.requireTask(task.id).status).toBe('ready')
  })

  it('holds task completion and requeues cleanly when follow-up messages are queued', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const worker = workers.createWorker({ adapterId: 'claude-code', label: `w-cc-${++seq}`, enabled: false })
    const task = tasks.createTask({ title: 'Step 1' })
    const session = seedSession(worker.id, 'claude-code')
    const run = tasks.startRun({
      taskId: task.id,
      workerId: worker.id,
      sessionId: session.id,
      projectId: null,
      quotaUnverified: true,
      costModelId: null
    })
    tasks.setStatus(task.id, 'running', { assignee: worker.id })
    tasks.markDelivered([tasks.messagesFor(task.id)[0]!.id])

    await handlers['task.message']({ id: task.id, text: 'Step 2', delivery: 'queue' })
    await handlers['task.message']({ id: task.id, text: 'Step 3', delivery: 'queue' })

    const closeSpy = vi.spyOn(sessions, 'closeAndWait').mockResolvedValue(true)
    await scheduler.completeTask(session.id, 'Finished step 1')

    expect(closeSpy).not.toHaveBeenCalled()
    expect(tasks.requireRun(run.id).endedAt).not.toBeNull()
    expect(tasks.requireTask(task.id).status).toBe('ready')
    const msgs = tasks.messagesFor(task.id)
    expect(msgs.map((m) => m.text)).toEqual(['Step 1', 'Finished step 1', 'Step 2', 'Step 3'])
    expect(tasks.queuedHumanFollowups(task.id).map((m) => m.text)).toEqual(['Step 2', 'Step 3'])

    const nextPrompt = promptMod.promptFor(tasks.requireTask(task.id), 'claude-code', true, { markDelivered: true })
    expect(nextPrompt.text).toContain('Step 2')
    expect(nextPrompt.text).toContain('Step 3')
    expect(tasks.queuedHumanFollowups(task.id)).toEqual([])
    expect(tasks.messagesFor(task.id).map((m) => [m.text, Boolean(m.queued)])).toEqual([
      ['Step 1', false],
      ['Finished step 1', false],
      ['Step 2', false],
      ['Step 3', false]
    ])
  })

  it('wakes a conversation turn automatically when a follow-up message was queued mid-turn', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const worker = workers.createWorker({ adapterId: 'claude-code', label: `w-conv-${++seq}`, enabled: false })
    const task = tasks.createTask({ title: 'Chat turn 1', kind: 'conversation' })
    const session = seedSession(worker.id, 'claude-code')
    const run = tasks.startRun({
      taskId: task.id,
      workerId: worker.id,
      sessionId: session.id,
      projectId: null,
      quotaUnverified: true,
      costModelId: null
    })
    tasks.setStatus(task.id, 'running', { assignee: worker.id })
    tasks.markDelivered([tasks.messagesFor(task.id)[0]!.id])

    await handlers['task.message']({ id: task.id, text: 'Queued question 2', delivery: 'queue' })
    await scheduler.endConversationTurn(session, run, tasks.requireTask(task.id), 'Answer 1')

    expect(tasks.requireRun(run.id).endedAt).not.toBeNull()
    expect(tasks.requireTask(task.id).status).toBe('ready')
    expect(tasks.queuedHumanFollowups(task.id).map((m) => m.text)).toEqual(['Queued question 2'])

    // Open ask_human questions are not bypassed by a pre-queued message
    const tAsked = tasks.createTask({ title: 'Chat with question', kind: 'conversation' })
    const sAsked = seedSession(worker.id, 'claude-code')
    const rAsked = tasks.startRun({
      taskId: tAsked.id,
      workerId: worker.id,
      sessionId: sAsked.id,
      projectId: null,
      quotaUnverified: true,
      costModelId: null
    })
    tasks.setStatus(tAsked.id, 'running', { assignee: worker.id })
    tasks.markDelivered([tasks.messagesFor(tAsked.id)[0]!.id])
    await handlers['task.message']({ id: tAsked.id, text: 'Pre-queued note', delivery: 'queue' })
    questions.fileParkedQuestion({ sessionId: sAsked.id, origin: 'ask_human', kind: 'text', question: 'Confirm path?' })
    await scheduler.endConversationTurn(sAsked, rAsked, tasks.requireTask(tAsked.id), 'Asked first')
    expect(tasks.requireTask(tAsked.id).status).toBe('awaiting_human')
  })

  it('delivers queued follow-ups inline on an open MCP turn end without waiting for the idle watchdog, or restarts cleanly for folder grants', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const worker = workers.createWorker({ adapterId: 'claude-code', label: `w-idle-${++seq}`, enabled: false })
    const task = tasks.createTask({ title: 'Work run' })
    const session = seedSession(worker.id, 'claude-code')
    const run = tasks.startRun({
      taskId: task.id,
      workerId: worker.id,
      sessionId: session.id,
      projectId: null,
      quotaUnverified: true,
      costModelId: null
    })
    tasks.setStatus(task.id, 'running', { assignee: worker.id })
    tasks.markDelivered([tasks.messagesFor(task.id)[0]!.id])

    const sendSpy = vi.spyOn(sessions, 'sendPrompt').mockImplementation(() => {})
    await handlers['task.message']({ id: task.id, text: 'Queued turn 2', delivery: 'queue' })
    await turnend.onStreamResult(session, { isError: false, text: 'Finished step 1', terminalReason: null })

    expect(sendSpy).toHaveBeenCalledTimes(1)
    expect(sendSpy.mock.calls[0]?.[1]).toBe('Queued turn 2')
    expect(tasks.queuedHumanFollowups(task.id)).toEqual([])
    expect(turnend.idleTurnFor(session.id)).toBeNull()
    expect(tasks.requireRun(run.id).endedAt).toBeNull()

    // Folder attachment requires a fresh spawn (--add-dir), so it closes and requeues instead
    const folder = attachments.createFolderAttachment(dir)
    const closeSpy = vi.spyOn(sessions, 'closeAndWait').mockResolvedValue(true)
    await handlers['task.message']({
      id: task.id,
      text: 'Check attached folder',
      attachmentIds: [folder.id],
      delivery: 'queue'
    })
    await turnend.onStreamResult(session, { isError: false, text: 'Finished turn 2', terminalReason: null })

    expect(closeSpy).toHaveBeenCalledWith(session.id)
    expect(tasks.requireRun(run.id).endedAt).not.toBeNull()
    expect(tasks.requireTask(task.id).status).toBe('ready')
    expect(tasks.queuedHumanFollowups(task.id).map((m) => m.text)).toEqual(['Check attached folder'])
  })

  it('orders queued follow-ups after the completed turn response, clears queued on delivery, and preserves causal order forever', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const worker = workers.createWorker({ adapterId: 'claude-code', label: `w-order-${++seq}`, enabled: false })
    const task = tasks.createTask({ title: 'Turn 1 prompt', kind: 'conversation' })
    const session = seedSession(worker.id, 'claude-code')
    const run1 = tasks.startRun({
      taskId: task.id,
      workerId: worker.id,
      sessionId: session.id,
      projectId: null,
      quotaUnverified: true,
      costModelId: null
    })
    tasks.setStatus(task.id, 'running', { assignee: worker.id })
    tasks.markDelivered([tasks.messagesFor(task.id)[0]!.id])

    activityMod.noteActivity(task.id, 'Turn 1 step before queue', run1.id, 'message')
    await handlers['task.message']({ id: task.id, text: 'Queued prompt A', delivery: 'queue' })
    await handlers['task.message']({ id: task.id, text: 'Queued prompt B', delivery: 'queue' })
    activityMod.noteActivity(task.id, 'Turn 1 step after queue', run1.id, 'message')

    // Activity emitted after clicking Queue still belongs to Turn 1, not after the queued messages.
    const openingId = tasks.messagesFor(task.id)[0]!.id
    expect(activityMod.activityFor(task.id).map((l) => l.afterMessageId)).toEqual([openingId, openingId])

    await scheduler.endConversationTurn(session, run1, tasks.requireTask(task.id), 'Turn 1 answer')

    // After Turn 1 completes (even before Run 2 dispatches), Turn 1 answer precedes the still-queued follow-ups.
    const betweenTurns = tasks.messagesFor(task.id)
    expect(betweenTurns.map((m) => [m.text, Boolean(m.queued), m.deliveredAt !== null])).toEqual([
      ['Turn 1 prompt', false, true],
      ['Turn 1 answer', false, false],
      ['Queued prompt A', true, false],
      ['Queued prompt B', true, false]
    ])

    // Dispatching Turn 2 delivers both follow-ups, clears queued, and permanently locks their order after Turn 1 answer.
    const built = promptMod.promptFor(tasks.requireTask(task.id), 'claude-code', true, { markDelivered: true })
    expect(built.text).toContain('Queued prompt A')
    expect(built.text).toContain('Queued prompt B')
    expect(tasks.queuedHumanFollowups(task.id)).toEqual([])

    const run2 = tasks.startRun({
      taskId: task.id,
      workerId: worker.id,
      sessionId: session.id,
      projectId: null,
      quotaUnverified: true,
      costModelId: null
    })
    tasks.addMessage(task.id, 'agent', 'Turn 2 answer', run2.id)

    const afterTurn2 = tasks.messagesFor(task.id)
    expect(afterTurn2.map((m) => [m.text, Boolean(m.queued), m.deliveredAt !== null])).toEqual([
      ['Turn 1 prompt', false, true],
      ['Turn 1 answer', false, false],
      ['Queued prompt A', false, true],
      ['Queued prompt B', false, true],
      ['Turn 2 answer', false, false]
    ])

    // Cold recap also sees the true chronological Q&A sequence.
    const recap = promptMod.recapTurns(task.id, new Set())
    expect(recap.turns.map((t) => t.message.text)).toEqual([
      'Turn 1 prompt',
      'Turn 1 answer',
      'Queued prompt A',
      'Queued prompt B',
      'Turn 2 answer'
    ])
  })

  it('orders inline-delivered queued follow-ups after earlier notices and advances activity anchors on flush', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const worker = workers.createWorker({ adapterId: 'claude-code', label: `w-flush-${++seq}`, enabled: false })
    const task = tasks.createTask({ title: 'Work prompt' })
    const session = seedSession(worker.id, 'claude-code')
    const run = tasks.startRun({
      taskId: task.id,
      workerId: worker.id,
      sessionId: session.id,
      projectId: null,
      quotaUnverified: true,
      costModelId: null
    })
    tasks.setStatus(task.id, 'running', { assignee: worker.id })
    const openingId = tasks.messagesFor(task.id)[0]!.id
    tasks.markDelivered([openingId])

    vi.spyOn(sessions, 'sendPrompt').mockImplementation(() => {})
    await handlers['task.message']({ id: task.id, text: 'Queued work follow-up', delivery: 'queue' })
    const queuedId = tasks.queuedHumanFollowups(task.id)[0]!.id
    tasks.addMessage(task.id, 'system', 'Turn 1 interim note', run.id)

    await turnend.onStreamResult(session, { isError: false, text: 'Turn 1 work idle', terminalReason: null })

    const msgs = tasks.messagesFor(task.id)
    expect(msgs.map((m) => [m.text, Boolean(m.queued), m.deliveredAt !== null])).toEqual([
      ['Work prompt', false, true],
      ['Turn 1 interim note', false, false],
      ['Queued work follow-up', false, true]
    ])

    // Subsequent activity emitted in the live session stays after the turn's messages.
    activityMod.noteActivity(task.id, 'Turn 2 after flush', run.id, 'message')
    const tail = activityMod.activityFor(task.id)
    expect(tail.at(-1)?.afterMessageId).toBeGreaterThanOrEqual(queuedId)
  })

  it('replays migration 98 (queued) and migration 100 (sort_order) safely and persists across reads', () => {
    const conn = db.db()
    const before98 = db.versionBefore("alter table task_messages add column queued integer not null default 0")
    conn.exec(`pragma user_version = ${before98}`)
    db.openDb(join(dir, 'taskmessage.db'))

    const before100 = db.versionBefore("alter table task_messages add column sort_order integer")
    conn.exec(`pragma user_version = ${before100}`)
    db.openDb(join(dir, 'taskmessage.db'))

    const cols = db.db().prepare("pragma table_info('task_messages')").all() as { name: string }[]
    expect(cols.some((c) => c.name === 'queued')).toBe(true)
    expect(cols.some((c) => c.name === 'sort_order')).toBe(true)
  })

  it('nudges the scheduler immediately on task.resume when running and no-ops when stopped', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const paused = tasks.createTask({ title: 'Paused task to resume' })
    tasks.setStatus(paused.id, 'paused_user')
    const due = tasks.createTask({ title: 'Past-due scheduled task' })
    db.db()
      .prepare('update tasks set status = ?, not_before = ? where id = ?')
      .run('scheduled', Date.now() - 1_000, due.id)

    // When stopped, nudgeScheduler is a no-op so tick() does not run.
    scheduler.stopScheduler()
    scheduler.nudgeScheduler()
    await Promise.resolve()
    await Promise.resolve()
    expect(tasks.requireTask(due.id).status).toBe('scheduled')

    // When started, task.resume wakes the scheduler loop via microtask instead of waiting 10s.
    scheduler.startScheduler()
    try {
      const resumed = await handlers['task.resume']({ id: paused.id })
      expect(resumed.status).toBe('ready')
      await new Promise((resolve) => setTimeout(resolve, 25))
      expect(tasks.requireTask(due.id).status).toBe('ready')
    } finally {
      scheduler.stopScheduler()
    }
  })

  it('marks the live question answer delivered rather than the last queued follow-up', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const worker = workers.createWorker({ adapterId: 'claude-code', label: `w-liveq-${++seq}`, enabled: false })
    const task = tasks.createTask({ title: 'Live question task' })
    const session = seedSession(worker.id, 'claude-code')
    tasks.startRun({
      taskId: task.id,
      workerId: worker.id,
      sessionId: session.id,
      projectId: null,
      quotaUnverified: true,
      costModelId: null
    })
    tasks.setStatus(task.id, 'running', { assignee: worker.id })
    tasks.markDelivered([tasks.messagesFor(task.id)[0]!.id])

    // Queue a follow-up while the task is running before the agent opens a live question.
    await handlers['task.message']({ id: task.id, text: 'Queued before question', delivery: 'queue' })

    const askPromise = questions.askQuestion({
      sessionId: session.id,
      origin: 'ask_human',
      kind: 'text',
      question: 'Which approach should I take?'
    })
    const open = questions.openQuestions().find((q) => q.taskId === task.id)
    expect(open).toBeDefined()

    questions.answerQuestion(open!.id, { optionIds: [], text: 'Option A' })
    const resolution = await askPromise
    expect(resolution.status).toBe('answered')

    const msgs = tasks.messagesFor(task.id)
    const answerMsg = msgs.find((m) => m.text.includes('Option A'))
    expect(answerMsg).toBeDefined()
    expect(answerMsg!.deliveredAt).not.toBeNull()
    expect(tasks.queuedHumanFollowups(task.id).map((m) => m.text)).toEqual(['Queued before question'])
  })

  it('requeues follow-ups queued while landCompletion is awaiting closeAndWait', async () => {
    const worker = workers.createWorker({ adapterId: 'claude-code', label: `w-midland-${++seq}`, enabled: false })
    const task = tasks.createTask({ title: 'Mid-landing queue task' })
    const session = seedSession(worker.id, 'claude-code')
    const run = tasks.startRun({
      taskId: task.id,
      workerId: worker.id,
      sessionId: session.id,
      projectId: null,
      quotaUnverified: true,
      costModelId: null
    })
    tasks.setStatus(task.id, 'running', { assignee: worker.id })
    tasks.markDelivered([tasks.messagesFor(task.id)[0]!.id])

    // Simulate a follow-up queued mid-landing while task.status was still 'running' before settlement completed.
    vi.spyOn(sessions, 'closeAndWait').mockImplementationOnce(async () => {
      tasks.addMessage(task.id, 'human', 'Late queued follow-up', null, [], { queued: true })
      return true
    })

    await scheduler.completeTask(session.id, 'Finished initial work')

    expect(tasks.requireRun(run.id).endedAt).not.toBeNull()
    expect(tasks.requireTask(task.id).status).toBe('ready')
    expect(tasks.queuedHumanFollowups(task.id).map((m) => m.text)).toEqual(['Late queued follow-up'])
  })

  it('drains stacked queued follow-ups together on Send, preserves folder-bearing queued items, and keeps FIFO order on promptFor', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const worker = workers.createWorker({ adapterId: 'claude-code', label: `w-drain-${++seq}`, enabled: false })
    const task = tasks.createTask({ title: 'Initial drain prompt' })
    const session = seedSession(worker.id, 'claude-code')
    tasks.startRun({
      taskId: task.id,
      workerId: worker.id,
      sessionId: session.id,
      projectId: null,
      quotaUnverified: true,
      costModelId: null
    })
    tasks.setStatus(task.id, 'running', { assignee: worker.id })
    tasks.markDelivered([tasks.messagesFor(task.id)[0]!.id])

    const sendSpy = vi.spyOn(sessions, 'sendPrompt').mockImplementation(() => {})
    await handlers['task.message']({ id: task.id, text: 'Q1', delivery: 'queue' })
    await handlers['task.message']({ id: task.id, text: 'Q2', delivery: 'queue' })
    await handlers['task.message']({ id: task.id, text: 'M3' })

    expect(sendSpy).toHaveBeenCalledTimes(1)
    expect(sendSpy.mock.calls[0]?.[1]).toBe('Q1\n\nQ2\n\nM3')
    expect(tasks.queuedHumanFollowups(task.id)).toEqual([])

    // Folder-bearing queued follow-ups stay queued for a fresh spawn with --add-dir.
    const folder = attachments.createFolderAttachment(dir)
    await handlers['task.message']({
      id: task.id,
      text: 'Folder queued',
      attachmentIds: [folder.id],
      delivery: 'queue'
    })
    await handlers['task.message']({ id: task.id, text: 'M4' })

    expect(sendSpy).toHaveBeenCalledTimes(2)
    expect(sendSpy.mock.calls[1]?.[1]).toBe('M4')
    expect(tasks.queuedHumanFollowups(task.id).map((m) => m.text)).toEqual(['Folder queued'])

    // FIFO ordering on promptFor when queued follow-ups (queued=1) and Send (queued=0) are all undelivered.
    const agyWorker = workers.createWorker({ adapterId: 'antigravity-cli', label: `w-fifo-${++seq}`, enabled: false })
    const fifoTask = tasks.createTask({ title: 'FIFO opening' })
    const fifoSession = seedSession(agyWorker.id, 'antigravity-cli')
    tasks.startRun({
      taskId: fifoTask.id,
      workerId: agyWorker.id,
      sessionId: fifoSession.id,
      projectId: null,
      quotaUnverified: true,
      costModelId: null
    })
    tasks.setStatus(fifoTask.id, 'running', { assignee: agyWorker.id })
    tasks.markDelivered([tasks.messagesFor(fifoTask.id)[0]!.id])
    tasks.addMessage(fifoTask.id, 'human', 'FIFO Q1', null, [], { queued: true })
    tasks.addMessage(fifoTask.id, 'human', 'FIFO Q2', null, [], { queued: true })
    tasks.addMessage(fifoTask.id, 'human', 'FIFO M3', null, [])

    const built = promptMod.promptFor(tasks.requireTask(fifoTask.id), 'antigravity-cli', true, { markDelivered: true })
    const i1 = built.text.indexOf('FIFO Q1')
    const i2 = built.text.indexOf('FIFO Q2')
    const i3 = built.text.indexOf('FIFO M3')
    expect(i1).toBeGreaterThan(-1)
    expect(i2).toBeGreaterThan(i1)
    expect(i3).toBeGreaterThan(i2)
    expect(tasks.queuedHumanFollowups(fifoTask.id)).toEqual([])
  })

  it('queues immediate Send cleanly on a running streamPrompts:once task instead of falsely returning delivered (t1712)', async () => {
    const handlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const worker = workers.createWorker({ adapterId: 'openai-compatible', label: `w-codex-once-${++seq}`, enabled: false })
    const task = tasks.createTask({ title: 'Initial codex work' })
    const session = seedSession(worker.id, 'openai-compatible')
    const run = tasks.startRun({
      taskId: task.id,
      workerId: worker.id,
      sessionId: session.id,
      projectId: null,
      quotaUnverified: true,
      costModelId: null
    })
    tasks.setStatus(task.id, 'running', { assignee: worker.id })
    tasks.markDelivered([tasks.messagesFor(task.id)[0]!.id])

    const sendSpy = vi.spyOn(sessions, 'sendPrompt').mockImplementation(() => {
      throw new Error('one-shot session stdin closed')
    })
    const closeSpy = vi.spyOn(sessions, 'closeAndWait').mockResolvedValue(true)

    const res = await handlers['task.message']({ id: task.id, text: 'Follow-up note' })

    expect(res.outcome).toBe('queued')
    expect(sendSpy).not.toHaveBeenCalled()
    expect(closeSpy).not.toHaveBeenCalled()
    expect(tasks.requireTask(task.id).status).toBe('running')
    expect(tasks.requireRun(run.id).endedAt).toBeNull()
    expect(tasks.queuedHumanFollowups(task.id).map((m) => m.text)).toEqual(['Follow-up note'])

    db.db().prepare('delete from sessions where id = ?').run(session.id)
    db.db().prepare('delete from workers where id = ?').run(worker.id)
  })
})
