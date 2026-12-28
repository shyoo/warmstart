import type { DaemonEvent } from '@shared/protocol'
import type { Task } from '@shared/tasks'
import { currentTargetId } from './target'

/** One active read and one follow-up, using the latest callback. Every caller can await settlement. */
export function refreshGate() {
  let running: Promise<void> | null = null
  let next: (() => Promise<void>) | null = null
  return {
    run(work: () => Promise<void>): Promise<void> {
      if (running) { next = work; return running }
      running = (async () => {
        let job: (() => Promise<void>) | null = work
        while (job) {
          await job()
          job = next
          next = null
        }
      })().finally(() => { running = null; next = null })
      return running
    }
  }
}

export function patchTask(tasks: Task[], task: Task): Task[] {
  if (task.deletedAt !== null) return tasks.filter((t) => t.id !== task.id)
  const index = tasks.findIndex((t) => t.id === task.id)
  if (index < 0) return [...tasks, task]
  const patched = [...tasks]
  patched[index] = task
  return patched
}

// Routing metadata only, scoped to the displayed computer. No task bodies are retained here.
let target = ''
const projects = new Map<string, string | null>()
const movedFrom = new Map<string, string | null>()
let taskEventSeq = 0
const lastEventSeqByTask = new Map<string, number>()

export type ObservedTasksListener = (
  observed: readonly Task[],
  startedAtSeq: number,
  targetId: string
) => void

const taskObservers = new Set<ObservedTasksListener>()

function syncTarget(requestedTarget: string, replace = false): boolean {
  if (requestedTarget !== currentTargetId()) return false
  if (target !== requestedTarget || replace) {
    projects.clear()
    movedFrom.clear()
    taskEventSeq = 0
    lastEventSeqByTask.clear()
    target = requestedTarget
  }
  return true
}

export function rememberTaskProjects(
  tasks: readonly Pick<Task, 'id' | 'projectId'>[],
  replace = false,
  requestedTarget = currentTargetId()
): void {
  if (!syncTarget(requestedTarget, replace)) return
  for (const t of tasks) {
    const previous = projects.get(t.id)
    if (previous !== undefined && previous !== t.projectId) movedFrom.set(t.id, previous)
    projects.set(t.id, t.projectId)
  }
}

export function currentTaskEventSeq(requestedTarget = currentTargetId()): number {
  if (!syncTarget(requestedTarget)) return 0
  return taskEventSeq
}

export function noteTaskChangedEvent(taskId: string, requestedTarget = currentTargetId()): number {
  if (!syncTarget(requestedTarget)) return 0
  taskEventSeq += 1
  lastEventSeqByTask.set(taskId, taskEventSeq)
  return taskEventSeq
}

export function isObservedTaskStale(
  taskId: string,
  startedAtSeq: number,
  requestedTarget = currentTargetId()
): boolean {
  if (requestedTarget !== currentTargetId()) return true
  if (target !== requestedTarget) return false
  return (lastEventSeqByTask.get(taskId) ?? 0) > startedAtSeq
}

function taskSnapshotDiffers(a: Task, b: Task): boolean {
  return (
    a.status !== b.status ||
    a.landing !== b.landing ||
    a.gradingWorkerId !== b.gradingWorkerId ||
    a.idleSince !== b.idleSince ||
    a.holdReason !== b.holdReason ||
    a.holdUntil !== b.holdUntil ||
    a.updatedAt !== b.updatedAt ||
    a.deletedAt !== b.deletedAt ||
    a.projectId !== b.projectId ||
    a.title !== b.title ||
    a.titleSummary !== b.titleSummary ||
    a.assignee !== b.assignee ||
    a.priority !== b.priority ||
    a.ranOn !== b.ranOn ||
    a.ranModel !== b.ranModel ||
    a.ranEffort !== b.ranEffort
  )
}

export function reconcileObservedTasks(
  prev: Task[],
  observed: readonly Task[],
  startedAtSeq: number,
  lastEventSeq: ReadonlyMap<string, number>
): { tasks: Task[]; changed: Task[] } {
  if (observed.length === 0) return { tasks: prev, changed: [] }
  const indexById = new Map<string, number>()
  for (let i = 0; i < prev.length; i += 1) {
    const item = prev[i]
    if (item) indexById.set(item.id, i)
  }

  let next: Task[] | null = null
  const changed: Task[] = []
  let removedIds: Set<string> | null = null

  for (const obs of observed) {
    if ((lastEventSeq.get(obs.id) ?? 0) > startedAtSeq) continue
    const idx = indexById.get(obs.id)
    if (idx !== undefined) {
      const cur = (next ?? prev)[idx]
      if (!cur || obs.updatedAt < cur.updatedAt) continue
      if (obs.deletedAt !== null) {
        next = next ?? [...prev]
        removedIds = removedIds ?? new Set<string>()
        removedIds.add(obs.id)
        changed.push(obs)
      } else if (taskSnapshotDiffers(cur, obs)) {
        next = next ?? [...prev]
        next[idx] = obs
        changed.push(obs)
      }
    } else if (obs.deletedAt === null) {
      next = next ?? [...prev]
      indexById.set(obs.id, next.length)
      next.push(obs)
      changed.push(obs)
    }
  }

  if (!next) return { tasks: prev, changed }
  return {
    tasks: removedIds ? next.filter((t) => !removedIds.has(t.id)) : next,
    changed
  }
}

export function reconcileObservedTasksForTarget(
  prev: Task[],
  observed: readonly Task[],
  startedAtSeq: number,
  requestedTarget = currentTargetId()
): { tasks: Task[]; changed: Task[] } {
  if (requestedTarget !== currentTargetId()) return { tasks: prev, changed: [] }
  return reconcileObservedTasks(prev, observed, startedAtSeq, lastEventSeqByTask)
}

export function observeTasks(
  observed: readonly Task[],
  startedAtSeq: number,
  requestedTarget = currentTargetId()
): void {
  if (requestedTarget !== currentTargetId() || observed.length === 0) return
  rememberTaskProjects(observed, false, requestedTarget)
  for (const listener of [...taskObservers]) {
    listener(observed, startedAtSeq, requestedTarget)
  }
}

export function subscribeObservedTasks(listener: ObservedTasksListener): () => void {
  taskObservers.add(listener)
  return () => {
    taskObservers.delete(listener)
  }
}

export function runTimingTaskId(event: DaemonEvent): string | null {
  switch (event.type) {
    case 'run.changed':
      return event.run.taskId
    case 'approval.opened':
    case 'approval.answered':
      return event.approval.runId ? event.approval.taskId : null
    case 'question.opened':
    case 'question.answered':
    case 'question.parked':
      return event.question.runId ? event.question.taskId : null
    default:
      return null
  }
}

export function taskPageChanged(event: DaemonEvent, projectId: string | undefined, visible: readonly Pick<Task, 'id'>[]): boolean {
  if (event.type === 'task.changed') {
    rememberTaskProjects([event.task])
    const previous = movedFrom.get(event.task.id)
    movedFrom.delete(event.task.id)
    return !projectId || event.task.projectId === projectId || previous === projectId || visible.some((t) => t.id === event.task.id)
  }
  const taskId = runTimingTaskId(event)
  if (!taskId) return false
  const known = target === currentTargetId() ? projects.get(taskId) : undefined
  return !projectId || known === undefined || known === projectId
}
