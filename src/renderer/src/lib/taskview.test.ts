import { beforeEach, describe, expect, it } from 'vitest'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import type { Compaction, Project, Run, Task, TaskStatus } from '@shared/tasks'
import { ROOT_MANDATE } from '@shared/tasks'
import type { ModelOptions, Worker } from '@shared/protocol'
import type { QualityReview } from '@shared/review'
import type { FleetEntry } from './daemon'
import {
  FINISH_LABELS,
  SHARING_LABELS,
  formatLandingProgress,
} from '@shared/tasks'
import { resolveFinishPolicy, resolveSessionSharing } from '@shared/policy'
import { routesFromLegacy } from '@shared/modelroutes'
import {
  activeTime,
  activeTimeTitle,
  autoModelLabel,
  canRelandTask,
  chronologicalRuns,
  chronologicalTimeline,
  effortLookupModel,
  filedReassignEffort,
  elapsed,
  hasQuotaGate,
  holdGlance,
  holdLine,
  isChecksFailedTask,
  isConflictedTask,
  isQuotaGated,
  isTrunkBlockedReason,
  isTrunkMovedTask,
  isUncommittedTask,
  isWorking,
  kindLabel,
  latestRunEntry,
  modelFacts,
  modelLine,
  pieceSettings,
  plannedAssignment,
  routeForTask,
  routerChoosesModel,
  workerCellLabel,
  statusToneFor,
  reassignmentModel,
  resolveRetryCauses,
  projectTaskCounts,
  ProjectDot,
  ProjectTaskCount,
  projectWorkState,
  STATUS_TONE,
  statusHintFor,
  statusLabel,
  turnEnded,
  COMPLETABLE,
  STOPPABLE,
  CANCELLABLE,
  taskLabel,
  taskUpdatedAt,
  taskLabelShort,
  WORKING_STATUSES,
  workspacePathFor,
  type Routed
} from './taskview.js'
import {
  DEFAULT_PAGE_SIZE,
  readFleetCollapsed,
  readTaskPageSize,
  writeFleetCollapsed,
  writeTaskPageSize
} from './prefs.js'

/**
 * ⛔ Reported from the app on 2026-08-29, running one worker with `maxConcurrent: 1`. Two tasks were
 * filed; one ran and the other sat at **`ready`** for seven minutes. The scheduler knew exactly why
 * and had written it on the row — *"ClaudeFirst disabled; ClaudeSecond disabled; Antigravity at
 * capacity; ClaudeThird disabled"* — but the word beside it still said `ready`, which is the
 * scheduler's term for *eligible* and reads to a person as *waiting for you to press something*.
 *
 * ⚠️ The status itself is not the thing to change, and `setHoldReason` in tasks.ts already argues
 * why: the task really is `ready`, and a domain status for "ready but nothing free" would put a lie
 * in the DAG to fix a gap in the UI. So this is a rename at the last possible moment.
 */

const task = (
  over: Partial<Pick<Task, 'status' | 'holdReason'>> = {}
): Pick<Task, 'status' | 'holdReason'> => ({ status: 'ready', holdReason: null, ...over })

describe('the word a person reads beside a task', () => {
  it('calls a held task queued', () => {
    expect(statusLabel(task({ holdReason: 'Antigravity at capacity' }))).toBe('queued')
  })

  it('leaves a task the scheduler has not passed over as ready', () => {
    // ⚠️ The distinction being drawn. A freshly filed task is `ready` with no reason for up to one
    // tick, and it genuinely is about to start — calling *that* queued would be the same error in
    // the other direction.
    expect(statusLabel(task({ holdReason: null }))).toBe('ready')
  })

  it('renames nothing else, whatever reason is attached', () => {
    // ⛔ A hold reason is written on other statuses too — `awaiting_human` carries one, and so does
    // a cancelled task. Only `ready` is ambiguous, so only `ready` is renamed.
    const others: TaskStatus[] = ['awaiting_human', 'blocked', 'paused_quota', 'failed', 'completed']
    for (const status of others) {
      expect(statusLabel(task({ status, holdReason: 'some reason' })), status).toBe(status)
    }
  })

  it('still calls a dispatching task dispatching', () => {
    // The rename that was already here, which this must not have displaced.
    expect(statusLabel(task({ status: 'assigned' }))).toBe('dispatching')
  })

  // ⛔ t353: Flow said landing while the table and the thread said `running` — or `completed`,
  // before the merge had happened. The landing wins over whatever the row says underneath it.
  it('calls a landing task landing, whatever its status, in the running colour', () => {
    for (const status of ['running', 'completed', 'awaiting_human'] as TaskStatus[]) {
      const landing = { ...task({ status }), gradingWorkerId: null, landing: true }
      expect(statusLabel(landing), status).toBe('landing')
      expect(statusToneFor(landing), status).toBe('state-running')
    }
    const done = { ...task({ status: 'completed' }), gradingWorkerId: null, landing: false }
    expect(statusLabel(done)).toBe('completed')
    expect(statusToneFor(done)).toBe('state-ok')
  })
})

/**
 * ⛔ Reported 2026-09-01, on t71: held with *"ClaudeThird at 92% of its Claude 5h window"* and no
 * way to tell whether that meant five minutes or the 2h29m it actually meant. Those are different
 * situations with different answers — one is worth waiting out, the other is worth overriding or
 * going to bed over — and the sentence read identically for both.
 */
/** Keep the composer Stop action scoped to work the operator can interrupt. */
describe('where the composer offers to stop the work', () => {
  it('only offers Stop for cancellable rows', () => {
    for (const status of STOPPABLE) {
      expect(CANCELLABLE.has(status), status).toBe(true)
    }
  })

  it('offers it on every status where something is being done to the task', () => {
    // The list the button was asked for: running, dispatching, queued, ready, blocked,
    // landing_queued (t1809) — and since t669 a task waiting on you, where Stop sits beside Send
    // instead of on a card above it.
    for (const status of ['running', 'assigned', 'ready', 'blocked', 'scheduled', 'awaiting_human', 'landing_queued']) {
      expect(STOPPABLE.has(status), status).toBe(true)
    }
  })

  it('withholds it where nothing is happening to stop', () => {
    // ⛔ `paused_quota`, `paused_user`, and `idle` are already stopped (`paused_user` and `idle`
    // offer Complete there instead). `cancelling` is stopping. The rest are over.
    const at_rest = [
      'paused_quota',
      'paused_user',
      'idle',
      'cancelling',
      'cancelled',
      'completed',
      'failed'
    ]
    for (const status of at_rest) {
      expect(STOPPABLE.has(status), status).toBe(false)
    }
  })
})

describe('where the composer offers to complete the work', () => {
  it('offers Complete on paused_user and idle tasks without overlapping Stop', () => {
    expect([...COMPLETABLE].sort()).toEqual(['idle', 'paused_user'])
    for (const status of COMPLETABLE) {
      expect(STOPPABLE.has(status), status).toBe(false)
    }
  })

  it('withholds composer Complete on active, awaiting, and settled statuses', () => {
    for (const status of [
      'ready',
      'blocked',
      'scheduled',
      'assigned',
      'running',
      'awaiting_human',
      'waiting_workers',
      'paused_quota',
      'landing_queued',
      'cancelling',
      'cancelled',
      'completed',
      'failed'
    ]) {
      expect(COMPLETABLE.has(status), status).toBe(false)
    }
  })
})

describe('the clock beside the hold', () => {
  const NOW = 1_700_000_000_000
  const held = (
    over: Partial<Pick<Task, 'status' | 'holdReason' | 'holdUntil'>> = {}
  ): Pick<Task, 'status' | 'holdReason' | 'holdUntil'> => ({
    status: 'ready',
    holdReason: 'ClaudeThird at 92% of its Claude 5h window',
    holdUntil: null,
    ...over
  })

  it('says how long the window has left to run', () => {
    const line = holdLine(held({ holdUntil: NOW + 149 * 60 * 1000 }), NOW)
    expect(line).toBe('ClaudeThird at 92% of its Claude 5h window — earliest retry in 2h 29m')
  })

  it('adds nothing where the hold has no clock behind it', () => {
    // ⚠️ "At capacity" ends when a run ends, which is not a time anybody can name. A countdown
    // invented for it would be worse than the silence.
    expect(holdLine(held({ holdReason: 'Antigravity at capacity' }), NOW)).toBe(
      'Antigravity at capacity'
    )
  })

  it('drops a deadline that has already passed rather than counting down from zero', () => {
    expect(holdLine(held({ holdUntil: NOW - 1000 }), NOW)).toBe(
      'ClaudeThird at 92% of its Claude 5h window'
    )
  })

  it('has nothing to say about a task nobody is holding', () => {
    expect(holdLine({ status: 'ready', holdReason: null, holdUntil: NOW + 60_000 }, NOW)).toBeNull()
  })

  it('does not present a completed task as still waiting on its last landing failure', () => {
    expect(
      holdLine(
        held({
          status: 'completed',
          holdReason:
            'Retry landing failed: 1 commit(s) on `warmstart/t191-cost-model`'
        }),
        NOW
      )
    ).toBeNull()
  })

  it('keeps the reason that explains how an unsuccessful task ended', () => {
    for (const status of ['failed', 'cancelled'] as const) {
      expect(holdLine(held({ status, holdReason: 'agent stopped before completion' }), NOW)).toBe(
        'agent stopped before completion'
      )
    }
  })

  it('cuts an agent-length reason to a glance and keeps the whole of it for the tooltip (t958)', () => {
    // ⛔ t946's *wants* row held the agent's entire last message (~3,000 characters).
    const wall = `The agent finished its turn. ${'It wrote up the debate and posted a card. '.repeat(80)}`
    const glance = holdGlance(held({ status: 'awaiting_human', holdReason: wall }), NOW)
    expect(glance?.full).toBe(wall)
    expect(glance?.text.length).toBeLessThanOrEqual(280)
    expect(glance?.text.endsWith('…')).toBe(true)
    expect(wall.startsWith(glance?.text.slice(0, -1) ?? '!')).toBe(true)
  })

  it('leaves a short hold exactly as holdLine says it, and says nothing for no hold', () => {
    expect(holdGlance(held({ holdUntil: NOW + 149 * 60 * 1000 }), NOW)?.text).toBe(
      'ClaudeThird at 92% of its Claude 5h window — earliest retry in 2h 29m'
    )
    expect(holdGlance({ status: 'ready', holdReason: null, holdUntil: null }, NOW)).toBeNull()
  })
})

describe('task status tone mapping', () => {
  it('maps ready and queued to blue (state-running)', () => {
    expect(STATUS_TONE.ready).toBe('state-running')
    expect(STATUS_TONE.queued).toBe('state-running')
  })

  /** t668: the colour answers "who is this waiting on?" — only a person is yellow. */
  it('maps only awaiting_human to yellow (state-warn)', () => {
    const warn = Object.entries(STATUS_TONE)
      .filter(([, tone]) => tone === 'state-warn')
      .map(([status]) => status)
    expect(warn).toEqual(['awaiting_human'])
  })

  it('maps parked statuses that need no human action to grey (state-idle)', () => {
    for (const status of ['paused_user', 'paused_quota', 'blocked', 'scheduled', 'landing_queued']) {
      expect(STATUS_TONE[status]).toBe('state-idle')
    }
  })

  it('maps running, dispatching, grading, landing and cancelling to blue', () => {
    for (const status of ['running', 'assigned', 'grading', 'landing', 'cancelling']) {
      expect(STATUS_TONE[status]).toBe('state-running')
    }
    expect(STATUS_TONE.failed).toBe('state-danger')
  })

  it('says outright on hover which statuses need no human action', () => {
    expect(statusHintFor({ status: 'paused_quota' })).toMatch(/no action needed/)
    expect(statusHintFor({ status: 'paused_user' })).toMatch(/no action needed/)
    expect(statusHintFor({ status: 'awaiting_human' })).toMatch(/human action needed/)
    expect(statusHintFor({ status: 'completed', landing: true })).toMatch(/Agent working/)
  })

  it('maps only completed to green (state-ok)', () => {
    expect(STATUS_TONE.completed).toBe('state-ok')
    const okStatuses = Object.entries(STATUS_TONE)
      .filter(([, tone]) => tone === 'state-ok')
      .map(([status]) => status)
    expect(okStatuses).toEqual(['completed'])
  })
})

describe('isWorking', () => {
  it('returns true only for running tasks', () => {
    expect(isWorking({ status: 'running' })).toBe(true)
    expect(WORKING_STATUSES.has('running')).toBe(true)
  })

  it('returns false for queued, ready, scheduled, and resting tasks', () => {
    const nonWorking: TaskStatus[] = [
      'ready',
      'scheduled',
      'assigned',
      'cancelling',
      'blocked',
      'awaiting_human',
      'paused_user',
      'paused_quota',
      'completed',
      'failed',
      'cancelled'
    ]
    for (const status of nonWorking) {
      expect(isWorking({ status }), status).toBe(false)
      expect(WORKING_STATUSES.has(status), status).toBe(false)
    }
  })
})

describe('the workspace directory a person reads in the task ledger', () => {
  it('returns null before anything has run', () => {
    expect(workspacePathFor([], [])).toBeNull()
  })

  it('reads cwd from the latest run’s session', () => {
    const runs = [{ sessionId: 's-2' }, { sessionId: 's-1' }]
    const sessions = [
      { id: 's-1', cwd: 'C:\\projects\\my-repo_workspaces\\ws1' },
      { id: 's-2', cwd: 'C:\\projects\\my-repo_workspaces\\ws2' }
    ]
    expect(workspacePathFor(runs, sessions)).toBe('C:\\projects\\my-repo_workspaces\\ws2')
  })

  it('falls back to the first available session when latest run has no session', () => {
    const runs = [{ sessionId: null }, { sessionId: 's-1' }]
    const sessions = [{ id: 's-1', cwd: 'C:\\projects\\my-repo_workspaces\\ws1' }]
    expect(workspacePathFor(runs, sessions)).toBe('C:\\projects\\my-repo_workspaces\\ws1')
  })
})

describe('inherited policy labels and resolution', () => {
  it('resolves finish policy from project when specified', () => {
    const proj = { config: { landing: { finish: 'await-human' } } } as unknown as Project
    const res = resolveFinishPolicy(null, proj)
    expect(res.policy).toBe('await-human')
    expect(FINISH_LABELS[res.policy]).toBe('await human')
  })

  it('falls back to fleet finish policy when project does not specify', () => {
    const proj = { config: {} } as unknown as Project
    const res = resolveFinishPolicy(null, proj, 'pull-request')
    expect(res.policy).toBe('pull-request')
    expect(FINISH_LABELS[res.policy]).toBe('open a pull request')
  })

  it('resolves session sharing from project when specified', () => {
    const proj = { config: { session: { share: 'on' } } } as unknown as Project
    const res = resolveSessionSharing(null, proj)
    expect(res.sharing).toBe('on')
    expect(SHARING_LABELS[res.sharing]).toBe('reuse one if possible')
  })

  it('falls back to fleet session sharing when project does not specify', () => {
    const proj = { config: {} } as unknown as Project
    const res = resolveSessionSharing(null, proj, 'off')
    expect(res.sharing).toBe('off')
    expect(SHARING_LABELS[res.sharing]).toBe('always start a new one')
  })

  it('resolves inherited model and effort from worker defaults', () => {
    const worker = { defaultModel: 'gemini-3.7-flash-high', defaultEffort: null }
    expect(worker.defaultModel ?? 'CLI default').toBe('gemini-3.7-flash-high')
    expect(worker.defaultEffort ?? 'CLI default').toBe('CLI default')

    const claudeWorker = { defaultModel: 'claude-sonnet-5', defaultEffort: 'high' }
    expect(claudeWorker.defaultModel ?? 'CLI default').toBe('claude-sonnet-5')
    expect(claudeWorker.defaultEffort ?? 'CLI default').toBe('high')
  })
})

describe('preferences persistence in localStorage', () => {
  const store = new Map<string, string>()
  const mockStorage = {
    getItem: (key: string) => store.get(key) ?? null,
    setItem: (key: string, val: string) => store.set(key, String(val)),
    removeItem: (key: string) => store.delete(key),
    clear: () => store.clear()
  }

  beforeEach(() => {
    store.clear()
    Object.defineProperty(globalThis, 'window', {
      value: { localStorage: mockStorage },
      configurable: true,
      writable: true
    })
  })


  it('defaults to false for fleet collapsed when unset', () => {
    expect(readFleetCollapsed()).toBe(false)
  })

  it('persists and restores fleet collapsed state', () => {
    writeFleetCollapsed(true)
    expect(readFleetCollapsed()).toBe(true)

    writeFleetCollapsed(false)
    expect(readFleetCollapsed()).toBe(false)
  })

  it('defaults to 25 for task page size when unset', () => {
    expect(readTaskPageSize()).toBe(DEFAULT_PAGE_SIZE)
    expect(readTaskPageSize()).toBe(25)
  })

  it('persists and restores task page size', () => {
    writeTaskPageSize(50)
    expect(readTaskPageSize()).toBe(50)

    writeTaskPageSize(100)
    expect(readTaskPageSize()).toBe(100)
  })

  it('falls back to default for invalid or unknown stored page size', () => {
    store.set('warmstart.taskPageSize', 'not-a-number')
    expect(readTaskPageSize()).toBe(DEFAULT_PAGE_SIZE)

    store.set('warmstart.taskPageSize', '999')
    expect(readTaskPageSize()).toBe(DEFAULT_PAGE_SIZE)
  })
})

describe('project work state for left pane indicators', () => {
  it('returns idle when there are no tasks', () => {
    expect(projectWorkState([])).toBe('idle')
  })

  it('returns idle when all tasks are completed, failed or cancelled', () => {
    const tasks: Array<{ status: TaskStatus }> = [{ status: 'completed' }, { status: 'failed' }, { status: 'cancelled' }]
    expect(projectWorkState(tasks)).toBe('idle')
  })

  it('returns paused (grey) for parked work that needs nobody: blocked, scheduled, paused_user', () => {
    for (const status of ['blocked', 'scheduled', 'paused_user', 'landing_queued'] as TaskStatus[]) {
      expect(projectWorkState([{ status }])).toBe('paused')
    }
  })

  it('returns working when a task is running', () => {
    const tasks: Array<{ status: TaskStatus }> = [{ status: 'completed' }, { status: 'running' }]
    expect(projectWorkState(tasks)).toBe('working')
  })

  it('returns working when a task is in flight (ready, assigned, cancelling)', () => {
    expect(projectWorkState([{ status: 'ready' }])).toBe('working')
    expect(projectWorkState([{ status: 'assigned' }])).toBe('working')
    expect(projectWorkState([{ status: 'cancelling' }])).toBe('working')
  })

  it('returns needs_attention when a task is awaiting_human', () => {
    const tasks: Array<{ status: TaskStatus }> = [{ status: 'awaiting_human' }]
    expect(projectWorkState(tasks)).toBe('needs_attention')
  })

  /**
   * ⛔ Reported from the app on 2026-08-31. A project whose only task was `paused_quota` drew the
   * same hollow ring as a project with nothing in it — so the sidebar's one-glance answer for a
   * stopped account was "nothing going on here".
   */
  it('returns paused when a task is held on quota', () => {
    expect(projectWorkState([{ status: 'paused_quota' }])).toBe('paused')
  })

  it('still returns paused when everything else has come to rest', () => {
    const tasks: Array<{ status: TaskStatus }> = [
      { status: 'completed' },
      { status: 'cancelled' },
      { status: 'paused_quota' }
    ]
    expect(projectWorkState(tasks)).toBe('paused')
  })

  it('prefers working over paused — something is actually moving', () => {
    // ⚠️ The dot has one thing to say, and a run in flight is the more useful of the two.
    const tasks: Array<{ status: TaskStatus }> = [{ status: 'running' }, { status: 'paused_quota' }]
    expect(projectWorkState(tasks)).toBe('working')
  })

  it('prefers needs_attention over paused — a person is being waited on', () => {
    const tasks: Array<{ status: TaskStatus }> = [
      { status: 'paused_quota' },
      { status: 'awaiting_human' }
    ]
    expect(projectWorkState(tasks)).toBe('needs_attention')
  })

  it('prioritizes working over needs_attention and paused when tasks in multiple states exist', () => {
    // running > await_human
    expect(
      projectWorkState([
        { status: 'running' },
        { status: 'awaiting_human' }
      ])
    ).toBe('working')

    // running > paused_quota
    expect(
      projectWorkState([
        { status: 'running' },
        { status: 'paused_quota' }
      ])
    ).toBe('working')

    // running > await_human > paused_quota
    expect(
      projectWorkState([
        { status: 'running' },
        { status: 'awaiting_human' },
        { status: 'paused_quota' }
      ])
    ).toBe('working')
  })

  it('returns pending_pr when a project has a pending pull request and no running tasks', () => {
    expect(projectWorkState([], true)).toBe('pending_pr')
    expect(projectWorkState([{ status: 'completed' }], true)).toBe('pending_pr')
    expect(projectWorkState([{ status: 'paused_quota' }], true)).toBe('pending_pr')
  })

  it('prioritizes working over pending_pr when a task is running', () => {
    expect(projectWorkState([{ status: 'running' }], true)).toBe('working')
  })

  it('prioritizes needs_attention over pending_pr when a person is being waited on', () => {
    const tasks: Array<{ status: TaskStatus }> = [{ status: 'awaiting_human' }]
    expect(projectWorkState(tasks, true)).toBe('needs_attention')
  })
})

describe('projectTaskCounts for sidebar project numbers', () => {
  it('returns zeros when there are no tasks', () => {
    expect(projectTaskCounts([])).toEqual({ running: 0, awaiting: 0, failed: 0, waiting: 0, workers: 0, idle: 0 })
  })

  it('ignores completed, cancelled, and deleted tasks, and counts failed tasks', () => {
    const tasks: Array<Pick<Task, 'status' | 'deletedAt'>> = [
      { status: 'completed', deletedAt: null },
      { status: 'failed', deletedAt: null },
      { status: 'cancelled', deletedAt: null },
      { status: 'running', deletedAt: Date.now() },
      { status: 'awaiting_human', deletedAt: Date.now() }
    ]
    expect(projectTaskCounts(tasks)).toEqual({ running: 0, awaiting: 0, failed: 1, waiting: 0, workers: 0, idle: 0 })
  })

  it('splits tasks into agent / human / failed / parked buckets by status colour', () => {
    const tasks: Array<Pick<Task, 'status' | 'deletedAt'>> = [
      { status: 'running', deletedAt: null },
      { status: 'assigned', deletedAt: null },
      { status: 'awaiting_human', deletedAt: null },
      { status: 'failed', deletedAt: null },
      { status: 'paused_quota', deletedAt: null },
      { status: 'paused_user', deletedAt: null },
      { status: 'blocked', deletedAt: null },
      { status: 'idle', deletedAt: null },
      { status: 'waiting_workers', deletedAt: null },
      { status: 'completed', deletedAt: null }
    ]
    expect(projectTaskCounts(tasks)).toEqual({ running: 2, awaiting: 1, failed: 1, waiting: 4, workers: 1, idle: 4 })
  })

  it('counts grading and landing tasks as running', () => {
    const tasks: Array<Pick<Task, 'status' | 'gradingWorkerId' | 'landing' | 'deletedAt'>> = [
      { status: 'ready', landing: true, deletedAt: null },
      { status: 'ready', gradingWorkerId: 'worker-1', deletedAt: null },
      { status: 'awaiting_human', deletedAt: null }
    ]
    expect(projectTaskCounts(tasks)).toEqual({ running: 2, awaiting: 1, failed: 0, waiting: 0, workers: 0, idle: 0 })
  })
})

/**
 * Where "open this task" goes from outside its project.
 *
 * ⛔ Reported 2026-09-25: the Attention bar's Answer… button opened a project
 * task under `← Unassigned`, and Back from there led to a project-less list the
 * task was not on — with no way back to its project view. A task with a home
 * opens on its project thread; Unassigned is only for the genuinely
 * project-less remainder.
 */
describe('routeForTask', () => {
  it('opens a task with a project on that project thread', () => {
    expect(routeForTask({ id: 'task-1', projectId: 'project-1' })).toEqual({
      kind: 'project',
      id: 'project-1',
      tab: 'thread',
      taskId: 'task-1'
    })
  })

  it('opens a project-less task under Unassigned', () => {
    expect(routeForTask({ id: 'task-2', projectId: null })).toEqual({
      kind: 'unassigned',
      taskId: 'task-2'
    })
  })
})

describe('ProjectTaskCount', () => {
  const render = (running: number, awaiting: number, failed: number, waiting: number) =>
    renderToStaticMarkup(createElement(ProjectTaskCount, { counts: { running, awaiting, failed, waiting, workers: 0, idle: waiting } }))

  it('shows no count when every bucket is empty', () => {
    expect(render(0, 0, 0, 0)).toBe('')
  })

  it.each([
    [1, 0, 0, 0, '<span class="nav-count-running">1</span>'],
    [0, 2, 0, 0, '<span class="nav-count-awaiting">2</span>'],
    [0, 0, 1, 0, '<span class="nav-count-failed">1</span>'],
    [0, 0, 0, 1, '<span class="nav-count-waiting">1</span>'],
    [1, 2, 0, 0, '<span class="nav-count-running">1</span>/<span class="nav-count-awaiting">2</span>'],
    [1, 0, 1, 0, '<span class="nav-count-running">1</span>/<span class="nav-count-failed">1</span>'],
    [0, 1, 1, 0, '<span class="nav-count-awaiting">1</span>/<span class="nav-count-failed">1</span>'],
    [1, 2, 1, 3, '<span class="nav-count-running">1</span>/<span class="nav-count-awaiting">2</span>/<span class="nav-count-failed">1</span>/<span class="nav-count-waiting">3</span>']
  ])('renders only positive buckets for %i/%i/%i/%i', (running, awaiting, failed, waiting, expected) => {
    const markup = render(running, awaiting, failed, waiting)
    expect(markup).toContain(expected)
    expect(markup).not.toContain('>0</span>')
  })
})

describe('ProjectDot', () => {
  it('renders a plain dot indicator when folded is omitted (non-collapsible row)', () => {
    const markup = renderToStaticMarkup(createElement(ProjectDot, { state: 'idle' }))
    expect(markup).toContain('class="project-dot project-dot--idle"')
    expect(markup).not.toContain('<svg')
  })

  it('renders an unfolded downward triangle when folded is false', () => {
    const markup = renderToStaticMarkup(createElement(ProjectDot, { state: 'working', folded: false, collapsible: true }))
    expect(markup).toContain('class="project-dot project-triangle project-dot--working project-triangle--unfolded"')
    expect(markup).toContain('role="button"')
    expect(markup).toContain('tabindex="0"')
    expect(markup).toContain('aria-expanded="true"')
    expect(markup).toContain('<svg')
    expect(markup).toContain('d="M 1 2 L 7 2 L 4 6.5 Z"')
    expect(markup).toContain('fill="currentColor"')
  })

  it('renders a folded rightward triangle when folded is true', () => {
    const markup = renderToStaticMarkup(createElement(ProjectDot, { state: 'completed', folded: true, collapsible: true }))
    expect(markup).toContain('class="project-dot project-triangle project-dot--completed project-triangle--folded"')
    expect(markup).toContain('role="button"')
    expect(markup).toContain('tabindex="0"')
    expect(markup).toContain('aria-expanded="false"')
    expect(markup).toContain('<svg')
    expect(markup).toContain('d="M 2 1 L 6.5 4 L 2 7 Z"')
    expect(markup).toContain('fill="currentColor"')
  })

  it('renders a hollow stroke triangle when state is idle', () => {
    const unfolded = renderToStaticMarkup(createElement(ProjectDot, { state: 'idle', folded: false }))
    expect(unfolded).toContain('fill="none"')
    expect(unfolded).toContain('stroke="currentColor"')

    const folded = renderToStaticMarkup(createElement(ProjectDot, { state: 'idle', folded: true }))
    expect(folded).toContain('fill="none"')
    expect(folded).toContain('stroke="currentColor"')
  })

  it.each([
    ['working', 'Tasks in progress'],
    ['needs_attention', 'Human action needed'],
    ['paused', 'Parked — paused, blocked or quota-held; no action needed'],
    ['pending_pr', 'Pending pull request — click to view'],
    ['completed', 'Task completed — click the project to dismiss'],
    ['idle', 'Idle']
  ] as const)('preserves state class and accessible title for %s', (state, titlePrefix) => {
    const markup = renderToStaticMarkup(createElement(ProjectDot, { state, folded: false, collapsible: true }))
    expect(markup).toContain(`project-dot--${state}`)
    expect(markup).toContain(`title="${titlePrefix} · Hide open tasks"`)
  })
})

/**
 * What a task is called on screen.
 *
 * ⛔ **The fallback is the feature, not a safety net.** `title` is the prompt — the scheduler sends it
 * to the agent verbatim — so most tasks have no label and never will, and drawing the prompt for them
 * is the correct answer rather than a degraded one. These check that the summary wins where there is
 * one, that the prompt wins where there is not, and that neither is ever rewritten on the way.
 */
describe('what a task is called on screen', () => {
  it('prefers the label, and falls back to the prompt', () => {
    expect(taskLabel({ title: 'a long prompt', titleSummary: 'a short label' })).toBe('a short label')
    expect(taskLabel({ title: 'a long prompt', titleSummary: null })).toBe('a long prompt')
  })

  it('leaves a short prompt exactly as typed', () => {
    // ⚠️ An unlabelled task under the truncation limit must come through untouched — no ellipsis, no
    // trimming. This is the common case on every board that has never asked the controller anything.
    expect(taskLabelShort({ title: 'Fix the router', titleSummary: null })).toBe('Fix the router')
  })

  it('cuts an unlabelled prompt to fit the row, and marks that it did', () => {
    const long = 'x'.repeat(200)
    const short = taskLabelShort({ title: long, titleSummary: null })
    expect(short).toHaveLength(71)
    expect(short.endsWith('…')).toBe(true)
  })

  it('does not truncate a label, because a label already fits', () => {
    // ⚠️ `MAX_TITLE_SUMMARY` is 80 and the default allows 70, so this is the one case where
    // truncation could still bite. It bites the *label*, not the prompt, which is the right thing
    // to shorten.
    const label = 'y'.repeat(40)
    expect(taskLabelShort({ title: 'x'.repeat(500), titleSummary: label })).toBe(label)
  })

  it('cuts at the width the caller asked for, which the task table sets past its own column', () => {
    // ⛔ The bug the explicit width fixes: the cell ellipsises at the column's real edge, so a cut
    //    made *here* first shows an `…` with empty space after it. The table now passes a bound on
    //    the payload rather than a guess at the column, and this is what makes that a caller's
    //    decision rather than a constant nobody can see from the component.
    const long = 'x'.repeat(400)
    expect(taskLabelShort({ title: long, titleSummary: null }, 240)).toHaveLength(241)
    expect(taskLabelShort({ title: 'x'.repeat(120), titleSummary: null }, 240)).toHaveLength(120)
  })
})

/**
 * ⛔ **"Took" is agent time now, and the two readings are not close.** The column used to be
 * `lastRunEnded - firstRun`, which counts every minute a task spent queued, parked on a quota
 * window, or waiting for a person to answer — so the number an operator used to compare agents and
 * models was mostly a measure of when they went to bed. These pin the arithmetic at the last step,
 * where the live stretch is added; the daemon's half is pinned in daemon/activetime.test.ts.
 */
const T = 1_700_000_000_000
const MIN = 60_000

type Timed = Pick<Task, 'firstRunAt' | 'lastRunEndedAt' | 'activeMs' | 'activeSince'>

const timed = (over: Partial<Timed> = {}): Timed => ({
  firstRunAt: T,
  lastRunEndedAt: null,
  activeMs: 0,
  activeSince: null,
  ...over
})

describe('the duration beside a task', () => {
  it('reports a finished task from its settled total alone', () => {
    expect(activeTime(timed({ lastRunEndedAt: T + 90 * MIN, activeMs: 7 * MIN }), T + 600 * MIN)).toBe(
      '7m 0s'
    )
  })

  it('adds the live stretch while something is running', () => {
    expect(activeTime(timed({ activeMs: 2 * MIN, activeSince: T + 10 * MIN }), T + 13 * MIN)).toBe(
      '5m 0s'
    )
  })

  it('stops moving while a person is being waited on', () => {
    // ⛔ `activeSince: null` on an *open* run is the daemon saying "blocked right now". The reading
    // must be identical an hour later, which is the whole reason this is not one number.
    const task = timed({ activeMs: 4 * MIN, activeSince: null })
    expect(activeTime(task, T + 5 * MIN)).toBe(activeTime(task, T + 400 * MIN))
  })

  it('says nothing rather than zero for a task that has never run', () => {
    expect(activeTime(timed({ firstRunAt: null }), T)).toBe('—')
    expect(elapsed(timed({ firstRunAt: null }), T)).toBe('—')
  })

  it('keeps the wall-clock span available, and it is the larger of the two', () => {
    const task = timed({ lastRunEndedAt: T + 480 * MIN, activeMs: 6 * MIN })
    expect(elapsed(task, T + 600 * MIN)).toBe('8h 0m')
    expect(activeTime(task, T + 600 * MIN)).toBe('6m 0s')
  })

  it('names the idle time in the tooltip, so a small number does not read as a bug', () => {
    const title = activeTimeTitle(timed({ lastRunEndedAt: T + 480 * MIN, activeMs: 6 * MIN }), T)
    expect(title).toContain('6m 0s')
    expect(title).toContain('8h 0m')
    expect(title).toMatch(/7h 54m.*queued/s)
  })
})

describe('runs ordering for thread display', () => {
  it('orders runs from oldest to newest (old top, new bottom)', () => {
    const run1 = { id: 'run-1', startedAt: 1000, endedAt: 1500 }
    const run2 = { id: 'run-2', startedAt: 2000, endedAt: 2500 }
    const run3 = { id: 'run-3', startedAt: 3000, endedAt: 3500 }
    // Backend returns newest first
    const newestFirst = [run3, run2, run1]
    expect(chronologicalRuns(newestFirst)).toEqual([run1, run2, run3])
  })

  it('handles empty or single-run arrays', () => {
    expect(chronologicalRuns([])).toEqual([])
    const single = [{ id: 'r1', startedAt: 1000, endedAt: null }]
    expect(chronologicalRuns(single)).toEqual(single)
  })
})

/**
 * ⛔ The Worker column carries two facts in one cell, and the second one is only ever *this*
 * account's model. The pairing is the point: a model id belongs to one CLI, so an operator reads
 * the two together or reads neither usefully.
 */
describe('the model under the account, in the Worker column', () => {
  const worker = (over: Partial<Worker> = {}): Worker =>
    ({
      id: 'w1',
      label: 'ClaudeSecond',
      adapterId: 'claude-code',
      defaultModel: 'claude-sonnet-5',
      defaultEffort: 'medium',
      defaultModels: null,
      enabled: true,
      ...over
    }) as Worker

  const fleet = (w: Worker = worker()): FleetEntry[] => [{ worker: w, quota: null, sessions: [] }]

  const options: ModelOptions[] = [
    {
      adapterId: 'claude-code',
      costModelId: 'anthropic.subscription.2026-08',
      selectableEffort: true,
      models: []
    },
    {
      adapterId: 'antigravity-cli',
      costModelId: 'google.antigravity.2026-08',
      selectableEffort: false,
      models: []
    }
  ]

  const routed = (over: Partial<Routed> = {}): Routed => ({
    ranOn: null,
    ranModel: null,
    ranEffort: null,
    assignee: 'w1',
    constraints: {},
    ...over
  })

  it('names the model the account would be asked for, before anything has run', () => {
    expect(modelLine(routed(), fleet(), options)).toMatchObject({
      label: 'Sonnet 5 Med',
      id: 'claude-sonnet-5',
      ran: false
    })
  })

  it('⛔ reports what actually ran once something has, not what would run now', () => {
    // The account default has since been changed. A finished task must keep saying what spent its
    // tokens — re-resolving here would relabel last week's work with this week's default.
    const line = modelLine(
      routed({ ranOn: 'w1', ranModel: 'claude-opus-5' }),
      fleet(worker({ defaultModel: 'claude-haiku-4-5' })),
      options
    )
    expect(line).toMatchObject({ label: 'Opus 5 Med', id: 'claude-opus-5', ran: true })
  })

  it('reports the measured effort that actually ran, not the account default effort', () => {
    const line = modelLine(
      routed({ ranOn: 'w1', ranModel: 'claude-opus-5', ranEffort: 'high' }),
      fleet(worker({ defaultModel: 'claude-opus-5', defaultEffort: 'medium' })),
      options
    )
    expect(line).toMatchObject({ label: 'Opus 5 High', id: 'claude-opus-5', ran: true })
  })

  it('prefers a pin on the task over the account default', () => {
    expect(modelLine(routed({ constraints: { model: 'claude-opus-5' } }), fleet(), options)?.label).toBe(
      'Opus 5 Med'
    )
  })

  it('shows no effort where the CLI has no flag to be told one', () => {
    // ⛔ Antigravity refuses the flag, so the scheduler drops it. A level rendered here would
    // describe something that is never sent.
    const agy = worker({ adapterId: 'antigravity-cli', defaultModel: 'gemini-3.7-flash-medium' })
    expect(modelLine(routed(), fleet(agy), options)?.label).toBe('Gemini 3.7 Flash Med')
  })

  it('⛔ shows no effort beside a model the cost model gives no levels', () => {
    // `claude-haiku-4-5` declares `effort_levels: []` — claude-code takes the flag, and this model
    // takes no level at all. The account's default effort is still `medium` and still inherited for
    // every other model, so the cell used to read *Haiku 4.5 Med* for a flag nothing sends.
    const priced: ModelOptions[] = [
      {
        adapterId: 'claude-code',
        costModelId: 'anthropic.subscription.2026-08',
        selectableEffort: true,
        models: [
          { id: 'claude-haiku-4-5', contextWindow: 200000, effortLevels: [] },
          { id: 'claude-sonnet-5', contextWindow: 1000000, effortLevels: ['low', 'medium', 'high'] }
        ]
      }
    ]
    expect(modelLine(routed(), fleet(worker({ defaultModel: 'claude-haiku-4-5' })), priced)?.label).toBe(
      'Haiku 4.5'
    )
    // ⚠️ The other half of the claim: a model that *does* have levels still shows the inherited one.
    expect(modelLine(routed(), fleet(), priced)?.label).toBe('Sonnet 5 Med')
  })

  it('shows no effort beside orchestrator models even when worker default or ranEffort is set (t1684)', () => {
    const agy = worker({ adapterId: 'antigravity-cli', defaultModel: 'claude-opus-5-5', defaultEffort: 'medium' })
    const agyOptions: ModelOptions[] = [
      {
        adapterId: 'antigravity-cli',
        costModelId: 'google.antigravity.2026-08',
        selectableEffort: true,
        models: [
          { id: 'claude-opus-5-5', contextWindow: null, effortLevels: ['low', 'medium', 'high'] },
          { id: 'gemini-pro-orchestrator', contextWindow: null, effortLevels: [] }
        ]
      }
    ]
    expect(
      modelLine(
        routed({ ranOn: agy.id, ranModel: 'orchestrator:neon-high-orchestrator', ranEffort: 'medium' }),
        fleet(agy),
        agyOptions
      )?.label
    ).toBe('Orchestrator: Neon High Orchestrator')
    expect(
      modelLine(
        routed({ ranOn: agy.id, ranModel: 'gemini-pro-orchestrator', ranEffort: 'medium' }),
        fleet(agy),
        agyOptions
      )?.label
    ).toBe('Gemini Pro Orchestrator')
  })

  it('says nothing where no model has been chosen and none has run', () => {
    // ⚠️ Not a placeholder. "The CLI picks" is the true answer, and the cell shows the account alone.
    expect(modelLine(routed(), fleet(worker({ defaultModel: null })), options)).toBeNull()
  })

  it('⛔ names the model choice an Auto-worker task was filed with, before any account is chosen (t760)', () => {
    // No account, no pin: the cell used to be empty, so an operator could not see what they filed.
    expect(modelLine(routed({ assignee: null }), fleet(), options)).toMatchObject({
      label: 'Auto Model',
      id: null,
      ran: false,
      undecided: true,
      unrouted: true
    })
    for (const tag of ['High', 'Med', 'Low']) {
      expect(
        modelLine(routed({ assignee: null, constraints: { modelPolicy: 'auto', modelTags: [tag] } }), fleet(), options)
          ?.label
      ).toBe(`Auto Model (${tag})`)
    }
    // Several tags read as one requirement.
    expect(
      modelLine(routed({ assignee: null, constraints: { modelPolicy: 'auto', modelTags: ['ZDR', 'Audio'] } }), fleet(), options)
        ?.label
    ).toBe('Auto Model (ZDR + Audio)')
    expect(
      modelLine(routed({ assignee: null, constraints: { modelPolicy: 'inherit' } }), fleet(), options)?.label
    ).toBe('account default')
    // A pin is still named, account or no account.
    expect(
      modelLine(routed({ assignee: null, constraints: { model: 'claude-opus-5' } }), fleet(), options)?.label
    ).toBe('Opus 5')
    // And what ran still beats what was filed.
    expect(
      modelLine(
        routed({ assignee: null, ranModel: 'claude-opus-5', constraints: { modelTags: ['High'] } }),
        fleet(),
        options
      )?.unrouted
    ).toBeUndefined()
  })

  it('says Auto Worker, or the pinned account, where nothing has been dispatched (t760)', () => {
    const t = (over: Partial<Task>): Task =>
      ({ ranOn: null, assignee: null, constraints: {}, ...over }) as Task
    expect(workerCellLabel(t({}), fleet())).toBe('Auto Worker')
    expect(workerCellLabel(t({ constraints: { workerId: 'w1' } }), fleet())).toBe(worker().label)
    expect(workerCellLabel(t({ assignee: 'w1' }), fleet())).toBe(worker().label)
  })

  it('an undecided model filed with tags says so in the thread headline (t760)', () => {
    const { headline } = modelFacts({
      observed: null,
      ran: null,
      requested: {
        model: null,
        effort: null,
        source: 'as filed',
        undecided: true,
        label: autoModelLabel({ modelPolicy: 'auto', modelTags: ['High'] })
      }
    })
    expect(headline.text).toBe('Auto Model (High)')
  })

  it('a tag requirement filed without a policy is still the router’s choice, not the account default', () => {
    // What the composer files for Auto Model (high): `filedModelChoice` never stores `'auto'`.
    expect(routerChoosesModel({ modelTags: ['High'] })).toBe(true)
    expect(routerChoosesModel({ modelPolicy: 'auto' })).toBe(true)
    expect(routerChoosesModel({ modelPolicy: 'auto', modelTags: ['Med'] })).toBe(true)
    // A pin, an explicit inherit and an unconstrained task are not.
    expect(routerChoosesModel({ model: 'claude-opus-5-5', modelTags: ['High'] })).toBe(false)
    expect(routerChoosesModel({ modelPolicy: 'inherit', modelTags: ['High'] })).toBe(false)
    expect(routerChoosesModel({})).toBe(false)
  })

  it('still names a model when the adapter options have not arrived yet', () => {
    // A fleet whose cost models failed to load still runs work, and the column still says what on.
    expect(modelLine(routed(), fleet(), [])?.label).toBe('Sonnet 5')
  })

  /**
   * ⛔ The reported symptom was a model that *changed by itself*: a task sitting in `assigned` read
   * `GPT 5.6 Sol` — the account default — and the moment its first run was recorded the same cell
   * read `GPT 5.6 Terra`. Nothing switched. The account default was never the answer, because
   * `chooseTarget` scores every routable model as its own candidate and does not decide until the
   * tick that dispatches; the cell was reporting a prediction it had no right to make.
   */
  describe('⛔ an account whose models the router chooses between', () => {
    const routable = worker({
      id: 'w1',
      label: 'CodexFirst',
      defaultModel: 'gpt-5.6-sol',
      modelRoutes: routesFromLegacy(['gpt-5.6-sol', 'gpt-5.6-terra'])
    })

    it('does not name the account default while the choice is still pending', () => {
      const line = modelLine(routed(), fleet(routable), options)
      expect(line).toMatchObject({ label: 'router picks', id: null, ran: false, undecided: true })
      expect(line?.routable).toBe(2)
    })

    it('names the requested tags when the choice is pending', () => {
      const line = modelLine(routed({ constraints: { modelTags: ['High'] } }), fleet(routable), options)
      expect(line).toMatchObject({ label: 'router picks (High)', id: null, ran: false, undecided: true })
    })

    it('names what ran the instant a run records one', () => {
      // ⚠️ Half the claim: the cell must not simply go quiet forever on a routable account.
      const line = modelLine(routed({ ranOn: 'w1', ranModel: 'gpt-5.6-terra' }), fleet(routable), options)
      expect(line).toMatchObject({ id: 'gpt-5.6-terra', ran: true, undecided: false })
    })

    it('names a task-level pin, which the router does not touch', () => {
      const line = modelLine(routed({ constraints: { model: 'gpt-5.6-sol' } }), fleet(routable), options)
      expect(line).toMatchObject({ id: 'gpt-5.6-sol', undecided: false })
    })

    it('names the account default under `modelPolicy: inherit`, which scores nothing', () => {
      const line = modelLine(routed({ constraints: { modelPolicy: 'inherit' } }), fleet(routable), options)
      expect(line).toMatchObject({ id: 'gpt-5.6-sol', undecided: false })
    })

    it('leaves an account with no allowlist naming its default as before', () => {
      expect(modelLine(routed(), fleet(worker({ modelRoutes: routesFromLegacy([]) })), options)).toMatchObject({
        id: 'claude-sonnet-5',
        undecided: false
      })
    })
  })
})

/**
 * ⛔ The bug this describes is a *disagreement between two rows of the same pane*: the model row said
 * `Gemini 3.7 Flash Med` while the run beneath it, and every turn in it, was answered by 3.8. Neither
 * number was wrong on its own — one was a measurement and the other a prediction, and the pane led
 * with the prediction under a tooltip claiming it was what launched.
 */
describe('the model row in the thread', () => {
  const requested = (over: Partial<{ model: string | null; effort: string | null; source: string }> = {}) => ({
    model: 'gemini-3.7-flash-medium',
    effort: null,
    source: 'this account’s default (Antigravity)',
    ...over
  })

  it('⛔ leads with what the transcript says answered, not with what would be asked for now', () => {
    const { headline, note } = modelFacts({
      observed: { model: 'gemini-3.8-flash-medium', effort: null },
      ran: null,
      requested: requested()
    })
    expect(headline.text).toBe('Gemini 3.8 Flash Med')
    expect(headline.title).toContain('gemini-3.8-flash-medium')
    // ⚠️ The prediction survives, worded as one. "running X" under a headline of Y read as a
    // contradiction; "next run asks for Y" under a headline of X is two facts.
    expect(note).toMatchObject({ tone: 'warn', text: 'next run asks for Gemini 3.7 Flash Med' })
  })

  it('reports the last run’s model once the session that ran it has closed', () => {
    const { headline } = modelFacts({
      observed: null,
      ran: 'gemini-3.8-flash-medium',
      requested: requested()
    })
    expect(headline.text).toBe('Gemini 3.8 Flash Med')
  })

  it('reports the last run’s model and effort once the session that ran it has closed', () => {
    const { headline } = modelFacts({
      observed: null,
      ran: 'claude-sonnet-5',
      ranEffort: 'high',
      requested: requested()
    })
    expect(headline.text).toBe('Sonnet 5 High')
  })

  it('drops stale observed/ran effort for orchestrator models (t1684)', () => {
    expect(
      modelFacts({
        observed: { model: 'orchestrator:neon-high-orchestrator', effort: 'medium' },
        ran: null,
        requested: requested({ model: 'orchestrator:neon-high-orchestrator', effort: null })
      }).headline.text
    ).toBe('Orchestrator: Neon High Orchestrator')
    expect(
      modelFacts({
        observed: null,
        ran: 'gemini-pro-orchestrator',
        ranEffort: 'medium',
        requested: requested({ model: 'gemini-pro-orchestrator', effort: null })
      }).headline.text
    ).toBe('Gemini Pro Orchestrator')
  })

  it('does not repeat a confirmation when the model agrees', () => {
    const { headline, note } = modelFacts({
      observed: { model: 'claude-sonnet-5', effort: 'medium' },
      ran: null,
      requested: requested({ model: 'claude-sonnet-5', effort: 'medium' })
    })
    expect(headline.text).toBe('Sonnet 5 Med')
    expect(note).toBeNull()
  })

  it('⚠️ shows the resolution alone, and no note, until a turn has been metered', () => {
    const { headline, note } = modelFacts({ observed: null, ran: null, requested: requested() })
    expect(headline.text).toBe('Gemini 3.7 Flash Med')
    expect(headline.title).toContain('what the next run asks for')
    expect(note).toBeNull()
  })

  it('words an unchosen model as the CLI’s own answer', () => {
    const { headline } = modelFacts({
      observed: null,
      ran: null,
      requested: requested({ model: null, source: 'no model chosen — the CLI picks' })
    })
    expect(headline.text).toBe('CLI default')
  })

  it('notices a level that drifted even when the model held', () => {
    const { note } = modelFacts({
      observed: { model: 'claude-sonnet-5', effort: 'high' },
      ran: null,
      requested: requested({ model: 'claude-sonnet-5', effort: 'medium' })
    })
    expect(note).toMatchObject({ tone: 'warn', text: 'next run asks for Sonnet 5 Med' })
  })
})

describe('model reassignment', () => {
  it('clears an incompatible pin so a multi-pool worker resolves its own configured default', () => {
    expect(
      reassignmentModel('claude-sonnet-5', [
        { id: 'gemini-3.8-medium' },
        { id: 'gemini-3.7-flash-medium' }
      ])
    ).toBe('')
  })

  it('keeps a model pin that the target worker offers', () => {
    expect(reassignmentModel('gemini-3.8-medium', [{ id: 'gemini-3.8-medium' }])).toBe(
      'gemini-3.8-medium'
    )
  })
})

describe('effortLookupModel', () => {
  it('reads Auto Model’s effort levels off the inherited model, not the sentinel', () => {
    expect(effortLookupModel('__auto__', 'claude-opus-5')).toBe('claude-opus-5')
  })

  it('reads the account-default (blank) choice’s effort levels off the inherited model too', () => {
    expect(effortLookupModel('', 'claude-opus-5')).toBe('claude-opus-5')
  })

  it('reads the explicit inherit sentinel the same way as blank', () => {
    expect(effortLookupModel('__inherit__', 'claude-opus-5')).toBe('claude-opus-5')
  })

  it('uses the named model once one is actually pinned', () => {
    expect(effortLookupModel('claude-sonnet-5', 'claude-opus-5')).toBe('claude-sonnet-5')
  })

  it('falls back to empty when nothing is inherited either, rather than a sentinel string', () => {
    expect(effortLookupModel('__auto__', null)).toBe('')
  })
})

describe('timeline ordering for runs and compactions', () => {
  it('merges and sorts runs and compactions chronologically, by when each one ended', () => {
    const run1 = { id: 'r1', startedAt: 1000, endedAt: 1500, kind: 'work' } as unknown as Run
    const run2 = { id: 'r2', startedAt: 3000, endedAt: 3500, kind: 'work' } as unknown as Run
    const c1 = { id: 'c1', ts: 2000, askedAt: 2000, landedAt: 2500 } as unknown as Compaction
    const c2 = { id: 'c2', ts: 4000, askedAt: 4000, landedAt: 4500 } as unknown as Compaction

    const timeline = chronologicalTimeline([run2, run1], [c2, c1])
    expect(timeline).toEqual([
      { kind: 'run', run: run1, ts: 1000, endTs: 1500 },
      { kind: 'compaction', compaction: c1, ts: 2000, endTs: 2500 },
      { kind: 'run', run: run2, ts: 3000, endTs: 3500 },
      { kind: 'compaction', compaction: c2, ts: 4000, endTs: 4500 }
    ])
  })

  /**
   * ⭐ **The t231 shape, in the real numbers the operator read.** Run 2 ran 16:44:24–16:55:19 and
   * the compaction it triggered ran 16:44:26–16:47:06 — wholly inside it. Sorted on `startedAt` the
   * run won by two seconds, so the thread printed a compaction that had finished at 16:47 *below* a
   * run that was still going at 16:55.
   *
   * ⛔ This is not a tie-break preference. Nesting is the normal case here — a compaction always
   * happens inside the run that asked for it — so start-time ordering is wrong for this pairing
   * every single time it occurs, not occasionally.
   */
  it('⭐ puts a compaction above the longer run it happened inside, which start times invert', () => {
    const at = (h: number, m: number, sec: number): number => Date.UTC(2026, 8, 5, h, m, sec)
    const run = {
      id: 'run-2',
      startedAt: at(16, 44, 24),
      endedAt: at(16, 55, 19),
      kind: 'work'
    } as unknown as Run
    const compaction = {
      id: 58,
      ts: at(16, 44, 26),
      askedAt: at(16, 44, 26),
      landedAt: at(16, 47, 6)
    } as unknown as Compaction

    const timeline = chronologicalTimeline([run], [compaction])
    expect(timeline.map((i) => i.kind)).toEqual(['compaction', 'run'])
    // ⚠️ And the start times really are the other way round, so the check is not vacuous.
    expect(compaction.askedAt as number).toBeGreaterThan(run.startedAt)
  })

  it('⚠️ puts what has not finished last, because it has not finished', () => {
    const done = { id: 'r1', startedAt: 1000, endedAt: 9000, kind: 'work' } as unknown as Run
    const running = { id: 'r2', startedAt: 2000, endedAt: null, kind: 'work' } as unknown as Run
    const asked = { id: 'c1', ts: 500, askedAt: 500, landedAt: null } as unknown as Compaction

    const timeline = chronologicalTimeline([running, done], [asked])
    // The finished run first; then the two open entries, ordered among themselves by when they began.
    expect(timeline.map((i) => i.kind)).toEqual(['run', 'compaction', 'run'])
    expect(timeline[1]).toMatchObject({ kind: 'compaction', endTs: null })
    expect(timeline[2]).toMatchObject({ kind: 'run', endTs: null })
  })

  it('⛔ orders two open entries rather than returning NaN from Infinity minus Infinity', () => {
    // A comparator that returns NaN leaves the array in whatever order it arrived in, which reads
    // as "sometimes right". Both of these are open; the start time has to decide.
    const later = { id: 'r1', startedAt: 5000, endedAt: null, kind: 'work' } as unknown as Run
    const earlier = { id: 'r2', startedAt: 1000, endedAt: null, kind: 'work' } as unknown as Run
    const timeline = chronologicalTimeline([later, earlier])
    expect(timeline.map((i) => (i.kind === 'run' ? i.run.id : ''))).toEqual(['r2', 'r1'])
  })

  it('falls back to the start when two entries ended in the same millisecond', () => {
    const first = { id: 'r1', startedAt: 1000, endedAt: 5000, kind: 'work' } as unknown as Run
    const second = { id: 'r2', startedAt: 2000, endedAt: 5000, kind: 'work' } as unknown as Run
    const timeline = chronologicalTimeline([second, first])
    expect(timeline.map((i) => (i.kind === 'run' ? i.run.id : ''))).toEqual(['r1', 'r2'])
  })

  it('holds the same rule for a review, whose end is when it was graded', () => {
    const run = { id: 'r1', startedAt: 1000, endedAt: 8000, kind: 'work' } as unknown as Run
    const review = { id: 'q1', runId: 'rq', createdAt: 2000, completedAt: 3000 } as unknown as QualityReview
    const timeline = chronologicalTimeline([run], [], [review])
    expect(timeline.map((i) => i.kind)).toEqual(['review', 'run'])
  })

  describe('latestRunEntry — the run the ledger peek names', () => {
    it('names the last run in the timeline with the #N the timeline printed on it', () => {
      const run1 = { id: 'r1', startedAt: 1000, endedAt: 1500, kind: 'work' } as unknown as Run
      const run2 = { id: 'r2', startedAt: 3000, endedAt: 3500, kind: 'work' } as unknown as Run
      const c1 = { id: 'c1', ts: 2000, askedAt: 2000, landedAt: 2500 } as unknown as Compaction
      const review = { id: 'q1', runId: 'rq', createdAt: 4000, completedAt: 4500 } as unknown as QualityReview
      const timeline = chronologicalTimeline([run2, run1], [c1], [review])
      // run1 #1, compaction #2, run2 #3, review #4 — the peek says "#3 Run", as the row does.
      expect(latestRunEntry(timeline)).toEqual({ index: 3, run: run2 })
    })

    it('⛔ follows the timeline order, not runs[0], while an attempt is open', () => {
      // Started later, ended earlier: `runs[0]` by start is r2, the timeline's last run is r1.
      const r1 = { id: 'r1', startedAt: 1000, endedAt: null, kind: 'work' } as unknown as Run
      const r2 = { id: 'r2', startedAt: 2000, endedAt: 2500, kind: 'work' } as unknown as Run
      expect(latestRunEntry(chronologicalTimeline([r2, r1]))?.run.id).toBe('r1')
    })

    it('has nothing to name for a task that has never run', () => {
      expect(latestRunEntry([])).toBeNull()
      const review = { id: 'q1', runId: 'rq', createdAt: 1, completedAt: 2 } as unknown as QualityReview
      expect(latestRunEntry(chronologicalTimeline([], [], [review]))).toBeNull()
    })
  })

  it('handles empty runs and compactions', () => {
    expect(chronologicalTimeline([], [])).toEqual([])
  })

  /**
   * ⛔ A review is a `runs` row *and* a `quality_reviews` row — that is how its tokens get metered
   * and how it earns a number in this list. Drawing both halves would put a `#N Run` on the task
   * carrying the reviewer's model, which is exactly the lie the `kind = 'work'` filters exist to
   * prevent one layer down.
   */
  it('draws a review once, from the review and never from its run', () => {
    const work = { id: 'r1', startedAt: 1000, endedAt: 1500, kind: 'work' } as unknown as Run
    const reviewRun = { id: 'r2', startedAt: 2000, endedAt: 2500, kind: 'quality_review' } as unknown as Run
    const review = { id: 'q1', runId: 'r2', createdAt: 2000, completedAt: 2500 } as unknown as QualityReview

    const timeline = chronologicalTimeline([work, reviewRun], [], [review])
    expect(timeline).toEqual([
      { kind: 'run', run: work, ts: 1000, endTs: 1500 },
      { kind: 'review', review, ts: 2000, endTs: 2500 }
    ])
  })
})

describe('landing recovery actions and canRelandTask', () => {
  it('does not offer canReland when the trunk tripwire fired and the branch is empty', () => {
    // ⛔ Measured on t157 (2026-09-03): the agent committed directly to the trunk, leaving the task
    // branch empty. Offering "Retry landing" ran relandTask, which failed immediately with "carries
    // no commits... No work landed".
    const t = {
      branch: 'warmstart/t157-debug',
      holdReason: 'the trunk moved during this run and this branch is empty — check where the work went'
    }
    expect(canRelandTask(t)).toBe(false)
    expect(isTrunkMovedTask(t)).toBe(true)
  })

  it('does not offer canReland when Retry landing previously failed due to no commits', () => {
    const t = {
      branch: 'warmstart/t157-debug',
      holdReason:
        'Retry landing failed: warmstart/t157-debug carries no commits that origin/main does not already have. No work landed — check if the agent answered as a question instead of making changes.'
    }
    expect(canRelandTask(t)).toBe(false)
  })

  it('does not offer canReland when there is no branch', () => {
    expect(canRelandTask({ branch: null, holdReason: 'landing failed: the trunk was busy' })).toBe(false)
  })

  it('does not offer canReland for an idle turn timeout, which offers Land via unlandedNow instead', () => {
    const t = {
      branch: 'warmstart/t451',
      holdReason:
        'The agent finished its turn without calling `task_complete`, `await_human` or `ask_human`, and has done nothing for 3 minutes since. Nothing has been landed, committed or discarded — the work is exactly as the agent left it.'
    }
    expect(canRelandTask(t)).toBe(false)
  })

  it('returns every matching retry cause so one button can carry them all (t289)', () => {
    // ⛔ Each cause used to draw its own identical "Resolve & retry" button calling the same RPC,
    // so a landing that failed two ways asked the same question twice. The card draws one button
    // and stacks these beneath it.
    expect(resolveRetryCauses({ holdReason: 'landing failed: conflict' })).toEqual(['conflicted'])
    expect(
      resolveRetryCauses({
        holdReason: 'landing failed: rebase conflict, and the project checks failed after rebase'
      })
    ).toEqual(['conflicted', 'checksFailed'])
    expect(resolveRetryCauses({ holdReason: 'all clear' })).toEqual([])
    // ⛔ "after rebase" is not a rebase conflict. The reason a red check writes names the rebase
    // that preceded it, and the daemon's own copy of this rule matched `rebase` — so the agent was
    // sent to resolve a conflict that did not exist (t344/t347). This is the one shared rule now.
    expect(resolveRetryCauses({ holdReason: 'landing failed: the project checks failed after rebase' })).toEqual([
      'checksFailed'
    ])
  })

  it('does not offer canReland for conflicts, failing checks, or workspace uncommitted files', () => {
    expect(canRelandTask({ branch: 'b', holdReason: 'landing failed: conflict' })).toBe(false)
    expect(isConflictedTask({ holdReason: 'landing failed: conflict' })).toBe(true)

    expect(canRelandTask({ branch: 'b', holdReason: 'landing failed: the project checks failed after rebase' })).toBe(false)
    expect(isChecksFailedTask({ holdReason: 'landing failed: the project checks failed after rebase' })).toBe(true)

    expect(canRelandTask({ branch: 'b', holdReason: 'landing failed: the workspace has uncommitted changes' })).toBe(false)
    expect(isUncommittedTask({ holdReason: 'landing failed: the workspace has uncommitted changes' })).toBe(true)
  })

  it('distinguishes trunk uncommitted changes from workspace uncommitted files', () => {
    // A dirty operator trunk is a trunk blockage, so the branch is committed and can be relanded once trunk is clean.
    const trunkBlocked = {
      branch: 'warmstart/t80',
      holdReason:
        'landing failed: committed and verified on `warmstart/t80`, but not merged: the trunk has uncommitted changes. The branch is intact — merge it when the trunk is free.'
    }
    expect(isUncommittedTask(trunkBlocked)).toBe(false)
    expect(canRelandTask(trunkBlocked)).toBe(true)
  })

  it('offers canReland when landing was blocked by a busy trunk or queue timeout', () => {
    expect(canRelandTask({ branch: 'b', holdReason: 'landing failed: the trunk was busy' })).toBe(true)
    expect(canRelandTask({ branch: 'b', holdReason: 'another task is still landing after 60s of waiting for a turn' })).toBe(true)
    expect(canRelandTask({ branch: 'b', holdReason: 'committed and verified, waiting for a clean trunk' })).toBe(true)
    expect(canRelandTask({ branch: 'b', holdReason: 'committed and verified on `b`, but the trunk would not fast-forward: rejected' })).toBe(true)
  })

  /**
   * t614's own hold reason, verbatim from the store (autotrade, 2026-09-22).
   *
   * ⛔ Do not paraphrase this. Every defect below is a phrase mismatch, so a fixture that reads
   * *about* the sentence instead of being it proves nothing. `trunkNotReady` writes the middle of
   * it; `retryQueuedLandings` writes the wrapper and the tail.
   */
  const T614_REASON =
    'the trunk is not ready to receive this: the trunk has 16 uncommitted file(s) in it ' +
    '(6 modified/tracked, 10 untracked): AGENTS.md, DESIGN.md, HANDOFF.md, HISTORY.md, ' +
    'research/trials.jsonl, +11 more. Commit, stash, or clear them in the trunk checkout ' +
    '(C:\\Dev\\autotrade) so the merge can run. It will land by itself once the trunk is free.'

  it('classifies a dirty trunk as trunkBlocked rather than uncommitted (t614)', () => {
    // ⛔ Previously `/the trunk has uncommitted/` stopped matching when `trunkNotReady` began
    // naming files, so `stash` misclassified trunk holds as `uncommitted` (sending agents to commit
    // on an already-clean task branch). Now trunk checkout blockers classify strictly as
    // `trunkBlocked` — never `uncommitted` — so the agent gets trunk-checkout recovery instructions.
    expect(resolveRetryCauses({ holdReason: T614_REASON })).toEqual(['trunkBlocked'])
    expect(isUncommittedTask({ holdReason: T614_REASON })).toBe(false)
    expect(isTrunkBlockedReason(T614_REASON)).toBe(true)
  })

  it('offers Retry landing for the dirty trunk, which is the one press that can land it (t614)', () => {
    // The `uncommitted` misclassification above also *hid* this button, so the card offered the
    // one action guaranteed to be useless and withheld the one that works.
    expect(canRelandTask({ branch: 'warmstart/t614-please', holdReason: T614_REASON })).toBe(true)
  })

  it('classifies every sentence a blocked trunk can write, and none that a workspace can', () => {
    const checkoutBlocked = [
      T614_REASON,
      'committed and verified on `b`, but not merged: the trunk has 2 uncommitted file(s) in it ' +
        '(1 modified/tracked, 1 untracked): a.txt, b.txt. Commit, stash, or clear them in the trunk ' +
        'checkout (/repo) so the merge can run. The branch is intact — merge it when the trunk is free.',
      'the trunk is not ready to receive this: the trunk is on a detached HEAD rather than `main` — ' +
        'switch the trunk checkout back to `main` to let the merge run. It will land by itself once the trunk is free.',
      'the trunk is not ready to receive this: the trunk has `wip` checked out rather than `main` — ' +
        'switch the trunk checkout back to `main` to let the merge run. It will land by itself once the trunk is free.',
      'landing failed: committed and verified on `warmstart/t80`, but not merged: the trunk has ' +
        'uncommitted changes. The branch is intact — merge it when the trunk is free.',
      'the trunk has unresolved stored conflicts on `main` or in its working copy — resolve them in /repo before merging',
      'the trunk is on a detached change rather than `main` — run `jj new main` in the trunk checkout to let the merge run',
      'the trunk could not be read: fatal: not a git repository',
      "trunk checkout is on 'detached HEAD' instead of 'main'",
      "trunk checkout has uncommitted changes; clean 'main' before landing",
      'trunk has 2 uncommitted file(s); clean the trunk before landing'
    ]
    for (const reason of checkoutBlocked) {
      expect(isTrunkBlockedReason(reason), reason).toBe(true)
      expect(resolveRetryCauses({ holdReason: reason }), reason).toEqual(['trunkBlocked'])
    }
    expect(
      resolveRetryCauses({
        holdReason:
          "rebase conflict landing 'warmstart/t1761' onto 'main' (conflicted files: HANDOFF.md) — use Resolve & retry to rebase and resolve conflicts"
      })
    ).toEqual(['conflicted'])

    const leaseBlocked = [
      'the trunk is not ready to receive this: t614 is working in the trunk. It will land by itself once the trunk is free.',
      'the trunk is not ready to receive this: a trunk task is working in the trunk. It will land by itself once the trunk is free.'
    ]
    for (const reason of leaseBlocked) {
      expect(isTrunkBlockedReason(reason), reason).toBe(true)
      expect(resolveRetryCauses({ holdReason: reason }), reason).toEqual([])
    }

    // ⛔ And the agent's own loose ends still are the agent's: these must keep offering the agent.
    const workspace = [
      'landing failed: the workspace has uncommitted changes',
      'the branch `warmstart/t9` has 3 file(s) are uncommitted',
      'this task cannot be asked after its turn ends',
      'the work was left on a rescue commit'
    ]
    for (const reason of workspace) {
      expect(isTrunkBlockedReason(reason), reason).toBe(false)
      expect(resolveRetryCauses({ holdReason: reason }), reason).toContain('uncommitted')
    }
  })

  it('still offers canReland after one retry already failed, unless the cause is unfixable (t509)', () => {
    // ⛔ Regression: a blanket `/Retry landing failed/` exclusion used to hide "Retry landing" for
    // good the instant one retry did not land — including a `pull-request` push rejected because a
    // later run's squash rewrote history already on the open PR. That push is fixable (the daemon
    // now retries it with `--force-with-lease`), but the button that would trigger the retry was
    // gone after the first failure, so pressing "Land" again did nothing visible.
    expect(
      canRelandTask({
        branch: 'warmstart/t509-fix',
        holdReason:
          'Retry landing failed: git push failed (rejected, non-fast-forward) (the branch ' +
          '`warmstart/t509-fix` may already be pushed - check the remote before redoing work)'
      })
    ).toBe(true)
    expect(
      canRelandTask({
        branch: 'warmstart/t509-fix',
        holdReason: 'Retry landing failed: every workspace is busy; try again in a moment'
      })
    ).toBe(true)
    // The one genuinely unfixable retry failure - no commits - still hides the button.
    expect(
      canRelandTask({
        branch: 'warmstart/t157-debug',
        holdReason:
          'Retry landing failed: warmstart/t157-debug carries no commits that origin/main does not already have.'
      })
    ).toBe(false)
  })
})

/**
 * What a Plan & Split task's page says about itself.
 *
 * ⛔ **Both of these are facts the thread simply did not have.** A plan task rendered exactly like an
 * ordinary one — same header, same ledger — while behaving nothing like it, and the accounts its
 * pieces were meant to run on were set on the composer and then visible nowhere. That is how a split
 * ran on an account nobody chose without anybody being able to see that it had.
 */
describe('a plan task, as its own page describes it', () => {
  const planner = (over: Partial<Task> = {}): Task =>
    ({
      kind: 'plan',
      priority: 'P2',
      mandate: { ...ROOT_MANDATE },
      childDefaults: null,
      constraints: {},
      ...over
    }) as Task

  /** ⚠️ Anything that is not a plan still has to answer, so it gets the ordinary root mandate. */
  const plain = (over: Partial<Task>): Task =>
    ({ kind: 'work', priority: 'P2', mandate: { ...ROOT_MANDATE }, childDefaults: null, constraints: {}, ...over }) as Task

  const fleet: FleetEntry[] = [
    { worker: { id: 'w-agy', label: 'Antigravity', adapterId: 'antigravity-cli' }, quota: null, sessions: [] },
    { worker: { id: 'w-cx', label: 'CodexFirst', adapterId: 'openai-compatible' }, quota: null, sessions: [] }
  ] as unknown as FleetEntry[]

  it('says which kind of task it is, in the composer’s own words', () => {
    expect(kindLabel(planner())).toBe('Plan & Split')
    expect(kindLabel(plain({}))).toBe('Single Task')
    // ⛔ Its own name, not "Task". A conversation's thread behaves differently at the end of every
    // turn — it rests instead of landing, and its finish policy is not the project's — and a header
    // that called it a Task would be telling somebody the opposite of what the buttons do.
    expect(kindLabel(plain({ kind: 'conversation' }))).toBe('Conversation')
    // ⛔ And a debate's, for the same reason and more strongly: this page's task is the *organizer*
    // of several other tasks, and calling it a Task hides every one of them.
    expect(kindLabel(plain({ kind: 'debate' }))).toBe('Debate')
  })

  it('names every account the pieces may run on, with the model each was given', () => {
    const rows = pieceSettings(
      planner({
        childDefaults: {
          workerIds: ['w-agy', 'w-cx'],
          modelsByWorker: { 'w-agy': 'gemini-3-flash', 'w-cx': 'gpt-5.6-terra' },
          priority: 'P3',
          maxChildren: 4
        }
      }),
      fleet
    )
    const workers = rows.find((r) => r.label === 'workers')?.value ?? ''
    expect(workers).toContain('Antigravity')
    expect(workers).toContain('CodexFirst')
    // ⛔ The account and its model together. Read apart, a routing mistake is invisible.
    expect(workers).toMatch(/Antigravity · .+, CodexFirst · .+/)
    expect(rows.find((r) => r.label === 'priority')?.value).toBe('P3')
    expect(rows.find((r) => r.label === 'fan-out')?.value).toBe('up to 4 pieces')
  })

  it('reads the planner’s own pieceConstraints when childDefaults has no accounts', () => {
    const rows = pieceSettings(
      planner({ constraints: { pieceConstraints: { workerIds: ['w-cx'] } } }),
      fleet
    )
    expect(rows.find((r) => r.label === 'workers')?.value).toContain('CodexFirst')
  })

  it('says plainly that nobody was chosen rather than leaving the row empty', () => {
    const rows = pieceSettings(planner(), fleet)
    expect(rows.find((r) => r.label === 'workers')?.value).toBe('any account the scheduler picks')
  })

  it('names the Auto answer the pieces were filed with, beside the open workers row', () => {
    // ⛔ t732: a class the operator chose would otherwise be invisible everywhere but the filed
    // children's constraints — the ledger would read exactly like full-Auto routing.
    const classed = pieceSettings(planner({ childDefaults: { modelTags: ['Low'] } }), fleet)
    expect(classed.find((r) => r.label === 'workers')?.value).toBe('any account the scheduler picks')
    expect(classed.find((r) => r.label === 'model')?.value).toBe('Auto Model (Low)')
    const inherited = pieceSettings(planner({ childDefaults: { modelPolicy: 'inherit' } }), fleet)
    expect(inherited.find((r) => r.label === 'model')?.value).toBe('Inherit — account default')
    // ⛔ And still nothing where nothing was chosen: today's plans gain no new row.
    expect(pieceSettings(planner(), fleet).find((r) => r.label === 'model')).toBeUndefined()
  })

  it('says nothing at all about pieces for an ordinary task', () => {
    expect(
      pieceSettings(plain({}), fleet)
    ).toEqual([])
  })

  // ⛔ t353: a child's worker picker shows what it runs on now, and moving the child rewrites it.
  // What the plan chose has to be readable beside it — the worker and model, and nothing else.
  it('tells a child which worker and model its plan filed it with', () => {
    const one = plannedAssignment(
      planner({ childDefaults: { workerIds: ['w-cx'], model: 'gpt-5.6-terra', priority: 'P3', maxChildren: 4 } }),
      fleet
    )
    expect(one.map((r) => r.label)).toEqual(['workers', 'model'])
    expect(one[0]?.value).toContain('CodexFirst')
    expect(one[1]?.value).toBeTruthy()
    expect(plannedAssignment(planner(), fleet)).toEqual([
      { label: 'workers', value: 'any account the scheduler picks' }
    ])
  })

  it('has nothing to say for a task with no plan above it', () => {
    expect(plannedAssignment(null, fleet)).toEqual([])
    expect(
      plannedAssignment(plain({}), fleet)
    ).toEqual([])
  })
})

describe('isQuotaGated and hasQuotaGate', () => {
  const now = 1_000_000

  it('detects a task paused on quota as gated and having quota gate', () => {
    const task = {
      status: 'paused_quota' as TaskStatus,
      holdReason: 'ClaudeFirst at 95% of its 5h window',
      quotaPreemptWarning: null,
      quotaOverrideUntil: null,
      deletedAt: null
    }
    expect(isQuotaGated(task, now)).toBe(true)
    expect(hasQuotaGate(task, now)).toBe(true)
  })

  it('detects a ready task held by a quota window', () => {
    const task = {
      status: 'ready' as TaskStatus,
      holdReason: 'ClaudeFirst is at 94% of its 5h window',
      quotaPreemptWarning: null,
      quotaOverrideUntil: null,
      deletedAt: null
    }
    expect(isQuotaGated(task, now)).toBe(true)
    expect(hasQuotaGate(task, now)).toBe(true)
  })

  it('detects a ready task held by a weekly window', () => {
    const task = {
      status: 'ready' as TaskStatus,
      holdReason: 'ClaudeSecond at 97% of its weekly window',
      quotaPreemptWarning: null,
      quotaOverrideUntil: null,
      deletedAt: null
    }
    expect(isQuotaGated(task, now)).toBe(true)
    expect(hasQuotaGate(task, now)).toBe(true)
  })

  it('detects a running task with active quota preemption warning', () => {
    const task = {
      status: 'running' as TaskStatus,
      holdReason: null,
      quotaPreemptWarning: {
        trigger: 'window' as const,
        reason: '92% of Claude 5h window reached',
        preemptAt: now + 50_000,
        resumeAt: now + 300_000
      },
      quotaOverrideUntil: null,
      deletedAt: null
    }
    expect(isQuotaGated(task, now)).toBe(true)
    expect(hasQuotaGate(task, now)).toBe(true)
  })

  it('excludes an active quota override from isQuotaGated while keeping hasQuotaGate true', () => {
    const task = {
      status: 'ready' as TaskStatus,
      holdReason: 'ClaudeFirst is at 94% of its 5h window',
      quotaPreemptWarning: null,
      quotaOverrideUntil: now + 60_000,
      deletedAt: null
    }
    // Gated alert is inactive because operator already overrode the gate
    expect(isQuotaGated(task, now)).toBe(false)
    // Thread prompt area still shows the active override with Withdraw control
    expect(hasQuotaGate(task, now)).toBe(true)
  })

  it('treats an expired override as gated again if still held on quota', () => {
    const task = {
      status: 'ready' as TaskStatus,
      holdReason: 'ClaudeFirst is at 94% of its 5h window',
      quotaPreemptWarning: null,
      quotaOverrideUntil: now - 1000,
      deletedAt: null
    }
    expect(isQuotaGated(task, now)).toBe(true)
    expect(hasQuotaGate(task, now)).toBe(true)
  })

  it('ignores completed, failed, cancelled, and deleted tasks', () => {
    for (const status of ['completed', 'failed', 'cancelled'] as TaskStatus[]) {
      const task = {
        status,
        holdReason: 'ClaudeFirst at 95% of its 5h window',
        quotaPreemptWarning: null,
        quotaOverrideUntil: null,
        deletedAt: null
      }
      expect(isQuotaGated(task, now)).toBe(false)
      expect(hasQuotaGate(task, now)).toBe(false)
    }

    const deletedTask = {
      status: 'paused_quota' as TaskStatus,
      holdReason: 'ClaudeFirst at 95% of its 5h window',
      quotaPreemptWarning: null,
      quotaOverrideUntil: null,
      deletedAt: now
    }
    expect(isQuotaGated(deletedTask, now)).toBe(false)
    expect(hasQuotaGate(deletedTask, now)).toBe(false)
  })

  it('ignores non-quota hold reasons', () => {
    const task = {
      status: 'ready' as TaskStatus,
      holdReason: 'waiting on 2 pieces of its own plan',
      quotaPreemptWarning: null,
      quotaOverrideUntil: null,
      deletedAt: null
    }
    expect(isQuotaGated(task, now)).toBe(false)
    expect(hasQuotaGate(task, now)).toBe(false)
  })
})

describe('filedReassignEffort (t811)', () => {
  it('⛔ an Auto class, which offers no levels, never re-files the effort the task was seeded with', () => {
    // Reassign seeds its effort state from `constraints.effort`; t810 carried `high` beside `med`.
    expect(filedReassignEffort('__auto__:med', 'high', [])).toBeNull()
    expect(filedReassignEffort('__auto__:high', 'medium', [])).toBeNull()
  })

  it('plain Auto keeps a level its pill is offering, and drops one it is not', () => {
    expect(filedReassignEffort('__auto__', 'high', ['low', 'high'])).toBe('high')
    expect(filedReassignEffort('__auto__', 'max', ['low', 'high'])).toBeNull()
  })

  it('a pinned model, the account default or no effort at all are left as they are', () => {
    expect(filedReassignEffort('claude-opus-5-5', 'high', [])).toBe('high')
    expect(filedReassignEffort('__inherit__', 'xhigh', [])).toBe('xhigh')
    expect(filedReassignEffort('', 'low', [])).toBe('low')
    expect(filedReassignEffort('__auto__:med', '', [])).toBeNull()
  })

  it('drops effort for orchestrator models (t1684)', () => {
    expect(filedReassignEffort('orchestrator:neon-high-orchestrator', 'medium', [])).toBeNull()
    expect(filedReassignEffort('gemini-pro-orchestrator', 'high', ['low', 'medium', 'high'])).toBeNull()
  })
})

// ⛔ t950 ← t946: the session's stream said *Turn finished* while the pane animated *working* for the
// whole grace window before the hand-over, because the daemon never said the turn had ended. It now
// does (`Task.idleSince`), and the pane must stop claiming work that is not happening.
describe('a running task whose turn has ended', () => {
  const base = { status: 'running' as TaskStatus, holdReason: null, gradingWorkerId: null, landing: false }
  const idle = { ...base, idleSince: 1_700_000_000_000 }

  it('⭐ is not drawn as working', () => {
    expect(isWorking(base)).toBe(true) // the control: a running task with no idle flag is working
    expect(isWorking(idle)).toBe(false)
  })

  it('says so in words, in the running colour, with a hint that names what happens next', () => {
    expect(statusLabel(idle)).toBe('turn ended')
    expect(statusToneFor(idle)).toBe('state-running')
    expect(statusHintFor(idle)).toMatch(/finished its turn/i)
    expect(statusHintFor(idle)).toMatch(/hands the task to you/i)
    expect(statusHintFor(base)).toBe('Agent working — no action needed')
  })

  it('turnEnded is only for a running task', () => {
    expect(turnEnded(idle)).toBe(true)
    expect(turnEnded(base)).toBe(false)
    for (const status of ['awaiting_human', 'paused_user', 'completed', 'ready'] as TaskStatus[]) {
      expect(turnEnded({ ...idle, status }), status).toBe(false)
    }
  })

  it('landing and grading still win: that is work the daemon is doing now', () => {
    expect(isWorking({ ...idle, landing: true })).toBe(true)
    expect(statusLabel({ ...idle, landing: true })).toBe('landing')
    expect(isWorking({ ...idle, gradingWorkerId: 'w' })).toBe(true)
    expect(statusLabel({ ...idle, gradingWorkerId: 'w' })).toBe('grading')
  })

  it('formats live landingProgress phases and surfaces them in statusHintFor', () => {
    const now = 200_000
    expect(formatLandingProgress(undefined, now)).toBe('Landing — rebasing, verifying and merging…')
    expect(
      formatLandingProgress(
        {
          phase: 'queued_checks',
          startedAt: now - 125_000,
          queuedBehind: 2,
          activeProject: 'koland',
          activeTaskSeq: 1597,
          activeCommand: 'cargo test --locked --workspace'
        },
        now
      )
    ).toBe('Queued for checks behind 2 other landings (koland t1597: cargo test --locked --workspace) · 2m')
    expect(
      formatLandingProgress(
        {
          phase: 'running_checks',
          startedAt: now - 45_000,
          step: 2,
          totalSteps: 4,
          command: 'npm test'
        },
        now
      )
    ).toBe('Running check 2/4: npm test · 45s')
    expect(
      formatLandingProgress({ phase: 'rebasing', startedAt: now - 5_000 }, now)
    ).toBe('Rebasing branch… · 5s')
    expect(
      formatLandingProgress({ phase: 'merging', startedAt: now - 3_000 }, now)
    ).toBe('Merging into target… · 3s')
    expect(
      formatLandingProgress({ phase: 'pushing', startedAt: now - 2_000 }, now)
    ).toBe('Pushing… · 2s')
    expect(
      formatLandingProgress({ phase: 'post_landing', startedAt: now - 12_000, step: 1, totalSteps: 2, command: 'deploy' }, now)
    ).toBe('Running post-landing 1/2: deploy · 12s')
    expect(
      statusHintFor(
        {
          ...idle,
          landing: true,
          landingProgress: { phase: 'queued_checks', startedAt: now - 60_000, queuedBehind: 1, activeProject: 'koland' }
        },
        now
      )
    ).toBe('Queued for checks behind 1 other landing (koland) · 1m')
  })
})

describe('taskUpdatedAt (t1711)', () => {
  it('advances running and assigned tasks from daemon lastActivityAt and newer liveLines', () => {
    const base = 1_000_000
    expect(taskUpdatedAt({ status: 'running', updatedAt: base, lastActivityAt: base + 5_000 })).toBe(
      base + 5_000
    )
    expect(
      taskUpdatedAt(
        { status: 'running', updatedAt: base, lastActivityAt: base + 5_000 },
        [{ ts: base + 12_000 }]
      )
    ).toBe(base + 12_000)
    expect(
      taskUpdatedAt(
        { status: 'assigned', updatedAt: base, lastActivityAt: null },
        [{ ts: base + 8_000 }]
      )
    ).toBe(base + 8_000)
  })

  it('never regresses below task.updatedAt when activity timestamps are older', () => {
    const base = 1_000_000
    expect(
      taskUpdatedAt(
        { status: 'running', updatedAt: base, lastActivityAt: base - 10_000 },
        [{ ts: base - 5_000 }]
      )
    ).toBe(base)
  })

  it('ignores lastActivityAt and leftover liveLines for non-live statuses', () => {
    const base = 1_000_000
    for (const status of [
      'completed',
      'awaiting_human',
      'paused_user',
      'ready',
      'failed',
      'cancelled'
    ] as const) {
      expect(
        taskUpdatedAt(
          { status, updatedAt: base, lastActivityAt: base + 60_000 },
          [{ ts: base + 120_000 }]
        )
      ).toBe(base)
    }
  })
})
