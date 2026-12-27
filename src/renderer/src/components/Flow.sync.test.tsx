import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { renderToStaticMarkup } from 'react-dom/server'
import type { DaemonEvent } from '@shared/protocol'
import type { Task } from '@shared/tasks'
import { ROOT_MANDATE } from '@shared/tasks'
import { Flow, mergeFlowTaskPatches, shouldRefreshFlowForEvent } from './Flow'

function mockTask(over: Partial<Task> = {}): Task {
  return {
    id: 't-1',
    seq: 1,
    projectId: 'p-1',
    title: 'test prompt',
    titleSummary: null,
    landingTarget: null,
    branchUnit: 1,
    landAfterTurn: null,
    childDefaults: null,
    debate: null,
    kind: 'work',
    landedBaseSha: null,
    landedHeadSha: null,
    qualityReviewId: null,
    qualityScore: null,
    qualityReviewCount: 0,
    qualityReviewedAt: null,
    qualityReviewer: null,
    qualityManualCount: 0,
    status: 'ready',
    priority: 'P1',
    createdBy: { kind: 'human' },
    parentTaskId: null,
    lineageDepth: 0,
    assignee: null,
    assigneeHint: null,
    mandate: ROOT_MANDATE,
    budget: { grantedTokens: 0, spentTokens: 0 },
    dependsOn: [],
    notBefore: null,
    deadline: null,
    requires: [],
    constraints: {},
    verification: 'auto',
    finishPolicy: 'inherit',
    sessionSharing: 'inherit',
    completionMode: 'inherit',
    workspaceMode: 'inherit',
    objective: 'inherit',
    autoCompact: 'inherit',
    finishAskedAt: null,
    conflictAskedAt: null,
    resolveRetryAskedAt: null,
    preemptible: true,
    estTokens: null,
    cancel: null,
    handoffNote: null,
    holdReason: null,
    holdUntil: null,
    quotaOverrideUntil: null,
    quotaPreemptWarning: null,
    branch: null,
    firstRunAt: null,
    lastRunEndedAt: null,
    activeMs: 0,
    activeSince: null,
    ranOn: null,
    ranModel: null,
    ranEffort: null,
    createdAt: 1000,
    updatedAt: 1000,
    excludedFromStats: false,
    nonGradable: false,
    deletedAt: null,
    ...over
  }
}

describe('Flow synchronization and landing lane (t1698)', () => {
  it('merges in-flight task.changed patches and drops deleted or moved-out tasks', () => {
    const t1 = mockTask({ id: 't-1', seq: 1, projectId: 'p-1', status: 'running' })
    const t2 = mockTask({ id: 't-2', seq: 2, projectId: 'p-1', status: 'ready' })
    const t3 = mockTask({ id: 't-3', seq: 3, projectId: 'p-1', status: 'awaiting_human' })
    const list = [t1, t2, t3]

    const patches = new Map<string, Task>([
      // Updated in place
      ['t-1', mockTask({ id: 't-1', seq: 1, projectId: 'p-1', status: 'completed' })],
      // Soft-deleted while snapshot was in flight
      ['t-2', mockTask({ id: 't-2', seq: 2, projectId: 'p-1', deletedAt: 2000 })],
      // Moved to another project while snapshot was in flight
      ['t-3', mockTask({ id: 't-3', seq: 3, projectId: 'p-2', status: 'ready' })],
      // Newly created in this project while snapshot was in flight
      ['t-4', mockTask({ id: 't-4', seq: 4, projectId: 'p-1', status: 'assigned' })]
    ])

    const merged = mergeFlowTaskPatches(list, patches, 'p-1')
    expect(merged.map((t) => [t.id, t.status])).toEqual([
      ['t-1', 'completed'],
      ['t-4', 'assigned']
    ])
  })

  it('refreshes Flow for relevant daemon events and ignores unrelated projects', () => {
    const known = new Set(['t-1'])
    expect(
      shouldRefreshFlowForEvent(
        { type: 'task.changed', task: mockTask({ id: 't-9', projectId: 'p-1' }) },
        'p-1',
        known
      )
    ).toBe(true)
    // Task moved out of p-1 to p-2 must still trigger a refresh so it drops from Flow.
    expect(
      shouldRefreshFlowForEvent(
        { type: 'task.changed', task: mockTask({ id: 't-1', projectId: 'p-2' }) },
        'p-1',
        known
      )
    ).toBe(true)
    expect(
      shouldRefreshFlowForEvent(
        { type: 'task.changed', task: mockTask({ id: 't-99', projectId: 'p-other' }) },
        'p-1',
        known
      )
    ).toBe(false)

    for (const type of ['run.changed', 'resource.changed', 'session.changed', 'session.exit', 'project.changed'] as const) {
      expect(shouldRefreshFlowForEvent({ type } as DaemonEvent, 'p-1', known)).toBe(true)
    }
  })

  it('renders Flow cleanly and wires serialized refresh, reconnect, and unbound landing rows', () => {
    const html = renderToStaticMarkup(<Flow projectId="p-1" fleet={[]} onOpenTask={() => {}} />)
    expect(html).toContain('aria-label="Task flow"')
    expect(html).toContain('Hover or focus a ticket to inspect details')

    const source = readFileSync(fileURLToPath(new URL('./Flow.tsx', import.meta.url)), 'utf8')
    expect(source).toContain('refreshGate()')
    expect(source).toContain('useDaemonStatus()')
    expect(source).toContain('mergeFlowTaskPatches(')
    expect(source).toContain('shouldRefreshFlowForEvent(')
    expect(source).toContain('landingUnbound.map(')
    expect(source).toContain('grading.length + landingUnbound.length + unbound.length')
  })
})
