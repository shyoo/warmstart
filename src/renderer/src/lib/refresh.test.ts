import { expect, it } from 'vitest'
import type { Task } from '@shared/tasks'
import type { DaemonEvent } from '@shared/protocol'
import {
  currentTaskEventSeq,
  isObservedTaskStale,
  noteTaskChangedEvent,
  observeTasks,
  patchTask,
  reconcileObservedTasks,
  reconcileObservedTasksForTarget,
  refreshGate,
  rememberTaskProjects,
  runTimingTaskId,
  subscribeObservedTasks,
  taskPageChanged
} from './refresh'
import { statusAttention, isWorking } from './taskview'
import { setCurrentTargetId } from './target'

it('collapses a burst into one active read and one follow-up', async () => {
  const gate = refreshGate()
  let release!: () => void
  const wait = new Promise<void>((resolve) => { release = resolve })
  let count = 0
  const first = gate.run(async () => { count++; await wait })
  const queued = Array.from({ length: 100 }, () => gate.run(async () => { count++ }))
  expect(count).toBe(1)
  release(); await Promise.all([first, ...queued])
  expect(count).toBe(2)
})

it('does not refetch another project, and remembers a move/deletion even off the visible page', () => {
  setCurrentTargetId('refresh-test')
  const task = { id: 't', projectId: 'old', deletedAt: null } as Task
  rememberTaskProjects([task], true)
  const run = { type: 'run.changed', run: { taskId: 't' } } as DaemonEvent
  expect(taskPageChanged(run, 'other', [])).toBe(false)
  rememberTaskProjects([{ ...task, projectId: 'new' }]) // App handles this before its child page.
  expect(taskPageChanged({ type: 'task.changed', task: { ...task, projectId: 'new' } }, 'old', [])).toBe(true)
  expect(taskPageChanged(run, 'old', [])).toBe(false)
  expect(patchTask([task], { ...task, deletedAt: 123 })).toEqual([])
  setCurrentTargetId('another-computer')
  rememberTaskProjects([task], true, 'refresh-test') // A late snapshot from the previous computer.
  expect(taskPageChanged(run, 'old', [])).toBe(true) // Missing metadata is unknown, not exclusion.
  setCurrentTargetId('local')
})

it('refreshes the task clock when a linked human wait starts or ends', () => {
  rememberTaskProjects([{ id: 't', projectId: 'home' }], true)
  const events = [
    { type: 'question.opened', question: { runId: 'r', taskId: 't' } },
    { type: 'question.answered', question: { runId: 'r', taskId: 't' } },
    { type: 'question.parked', question: { runId: 'r', taskId: 't' } },
    { type: 'approval.opened', approval: { runId: 'r', taskId: 't' } },
    { type: 'approval.answered', approval: { runId: 'r', taskId: 't' } }
  ] as DaemonEvent[]
  for (const event of events) {
    expect(runTimingTaskId(event)).toBe('t')
    expect(taskPageChanged(event, 'home', [])).toBe(true)
    expect(taskPageChanged(event, 'other', [])).toBe(false)
  }
  const unlinked = { type: 'question.opened', question: { runId: null, taskId: 't' } } as DaemonEvent
  expect(taskPageChanged(unlinked, 'home', [])).toBe(false)
})

function makeTask(over: Partial<Task> = {}): Task {
  return {
    id: 't-1',
    seq: 1,
    projectId: 'p-1',
    title: 'Sample',
    titleSummary: null,
    kind: 'work',
    status: 'awaiting_human',
    priority: 'P1',
    assignee: 'human',
    holdReason: null,
    holdUntil: null,
    landing: false,
    gradingWorkerId: null,
    idleSince: undefined,
    ranOn: null,
    ranModel: null,
    ranEffort: null,
    deletedAt: null,
    createdAt: 1,
    updatedAt: 100,
    ...over
  } as Task
}

it('reconciles a stale awaiting_human task with landing=true back to human attention', () => {
  const stale = makeTask({ status: 'awaiting_human', landing: true, updatedAt: 100 })
  const fresh = makeTask({ status: 'awaiting_human', landing: false, updatedAt: 100 })
  expect(statusAttention(stale)).toBe('agent')
  expect(isWorking(stale)).toBe(true)

  const res = reconcileObservedTasks([stale], [fresh], 5, new Map([['t-1', 5]]))
  expect(res.changed).toEqual([fresh])
  expect(res.tasks).toEqual([fresh])
  expect(statusAttention(res.tasks[0]!)).toBe('human')
  expect(isWorking(res.tasks[0]!)).toBe(false)
})

it('does not overwrite tasks that received a newer task.changed event or have a newer updatedAt', () => {
  const current = makeTask({ status: 'running', landing: false, updatedAt: 200 })
  const olderSameEvent = makeTask({ status: 'awaiting_human', landing: false, updatedAt: 200 })
  const newerEventMap = new Map([['t-1', 6]])
  const arr = [current]
  const skippedBySeq = reconcileObservedTasks(arr, [olderSameEvent], 5, newerEventMap)
  expect(skippedBySeq.tasks).toBe(arr)
  expect(skippedBySeq.changed).toEqual([])

  const olderTs = makeTask({ status: 'awaiting_human', landing: false, updatedAt: 150 })
  const skippedByTs = reconcileObservedTasks(arr, [olderTs], 10, new Map([['t-1', 5]]))
  expect(skippedByTs.tasks).toBe(arr)
  expect(skippedByTs.changed).toEqual([])
})

it('preserves array reference when nothing changed and removes soft-deleted tasks', () => {
  const a = makeTask({ id: 'a', updatedAt: 100 })
  const b = makeTask({ id: 'b', updatedAt: 100 })
  const prev = [a, b]
  const same = reconcileObservedTasks(prev, [makeTask({ id: 'a', updatedAt: 100 })], 0, new Map())
  expect(same.tasks).toBe(prev)
  expect(same.changed).toEqual([])

  const deleted = makeTask({ id: 'a', updatedAt: 101, deletedAt: 101 })
  const afterDelete = reconcileObservedTasks(prev, [deleted], 0, new Map())
  expect(afterDelete.tasks).toEqual([b])
  expect(afterDelete.changed).toEqual([deleted])
})

it('tracks target-scoped event sequences and notifies observers only for the active target', () => {
  setCurrentTargetId('obs-target')
  rememberTaskProjects([], true, 'obs-target')
  const seen: Array<{ ids: string[]; seq: number; targetId: string }> = []
  const unsub = subscribeObservedTasks((observed, startedAtSeq, targetId) => {
    seen.push({ ids: observed.map((t) => t.id), seq: startedAtSeq, targetId })
  })
  try {
    const seqBefore = currentTaskEventSeq('obs-target')
    expect(isObservedTaskStale('t-1', seqBefore, 'obs-target')).toBe(false)

    // Observation from another target is ignored.
    observeTasks([makeTask({ id: 't-1' })], seqBefore, 'other-target')
    expect(seen).toEqual([])

    const stale = [makeTask({ id: 't-1', landing: true, updatedAt: 100 })]
    const fresh = makeTask({ id: 't-1', landing: false, updatedAt: 100 })
    observeTasks([fresh], seqBefore, 'obs-target')
    expect(seen).toEqual([{ ids: ['t-1'], seq: seqBefore, targetId: 'obs-target' }])
    expect(reconcileObservedTasksForTarget(stale, [fresh], seqBefore, 'obs-target').tasks).toEqual([fresh])

    // Once a newer task.changed arrives, the earlier request seq is marked stale.
    const nextSeq = noteTaskChangedEvent('t-1', 'obs-target')
    expect(nextSeq).toBeGreaterThan(seqBefore)
    expect(isObservedTaskStale('t-1', seqBefore, 'obs-target')).toBe(true)
    expect(reconcileObservedTasksForTarget(stale, [fresh], seqBefore, 'obs-target').tasks).toBe(stale)

    // Switching targets causes observations for the old target to be ignored.
    setCurrentTargetId('other-target')
    expect(isObservedTaskStale('t-1', nextSeq, 'obs-target')).toBe(true)
    expect(reconcileObservedTasksForTarget(stale, [fresh], nextSeq, 'obs-target').tasks).toBe(stale)
  } finally {
    unsub()
    setCurrentTargetId('local')
  }
})
