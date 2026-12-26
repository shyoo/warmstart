import type { LandingProgress, Task } from '@shared/tasks.js'

/**
 * Which tasks are inside `landTask` right now: rebasing, running the project's checks, merging.
 *
 * ⛔ **In memory, never a `TaskStatus`.** A landing is a stretch of one process's work, not a place
 * in the DAG: nothing admits, cancels or retries a task *because* it is landing, and a status written
 * to the row would outlive a daemon that died mid-merge and go on saying `landing` about a task
 * nothing is landing. The map dies with the process, which is the truth about what it described.
 *
 * ⚠️ Its own module so `events.ts` can read it without importing the landing machinery. Every
 * `task.changed` goes out with the flag set from here (t353): before that only the two emits inside
 * `landTask` carried it, so the first `setStatus` during a landing broadcast a task without it and
 * the Tasks table and thread dropped back to `running` while Flow still said landing.
 */
const active = new Map<string, LandingProgress>()

export function beginLanding(taskId: string, now = Date.now()): void {
  active.set(taskId, { phase: 'preparing', startedAt: now })
}

export function updateLandingProgress(taskId: string, progress: LandingProgress): void {
  if (active.has(taskId)) {
    active.set(taskId, progress)
  }
}

export function endLanding(taskId: string): void {
  active.delete(taskId)
}

/** Whether a task is currently executing inside `landTask`. */
export function isTaskLanding(taskId: string): boolean {
  return active.has(taskId)
}

/** Live landing progress for a task currently inside `landTask`, if any. */
export function landingProgressOf(taskId: string): LandingProgress | undefined {
  return active.get(taskId)
}

/** The task as a reader should see it: with `landing` and `landingProgress` answered now. */
export function withLanding<T extends Task>(task: T): T {
  const progress = active.get(task.id)
  if (progress) {
    return { ...task, landing: true, landingProgress: progress }
  }
  const { landingProgress: _dropped, ...rest } = task
  return { ...rest, landing: false } as T
}
