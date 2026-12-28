import { ModelEffortMenu } from '../ModelEffortPicker'
import { describe, expect, it, vi } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import type { ModelOptions } from '@shared/protocol'
import { ROOT_MANDATE, type Task } from '@shared/tasks'
import type { FleetEntry } from '../../lib/daemon'
import { PillOptions } from '../Pill'
import {
  AssignPills,
  availableAutoTags,
  initialSelectedModel,
  nextTagsForAutoTier,
  orderedAutoTierTags,
  pillLabels,
  reassignApplyPayload,
  unavailableAutoTags,
  useReassignChoice,
  type ReassignChoice
} from './Reassign'

vi.mock('../../lib/daemon', async (original) => ({
  ...(await original<typeof import('../../lib/daemon')>()),
  rpc: vi.fn()
}))

const base = {
  workerId: '',
  model: '',
  effort: '',
  changed: false,
  worker: null,
  inheritedLabel: 'CLI default model',
  current: null,
  currentWorkerLabel: null
}

describe('pillLabels (t674)', () => {
  it('says Auto before anything has run', () => {
    expect(pillLabels(base)).toMatchObject({
      workerLabel: 'Auto worker',
      modelLabel: 'Auto model',
      effortLabel: 'Auto effort',
      currentEffort: false,
      selectedWorkerId: ''
    })
  })

  it('names what the scheduler chose once a run has happened', () => {
    const labels = pillLabels({
      ...base,
      current: { workerId: 'w1', model: 'claude-opus-5-5', effort: 'high' },
      currentWorkerLabel: 'ClaudeFirst'
    })
    expect(labels.workerLabel).toBe('ClaudeFirst')
    expect(labels.selectedWorkerId).toBe('w1')
    expect(labels.modelLabel).not.toMatch(/auto/i)
    expect(labels.modelLabel).toMatch(/opus/i)
    expect(labels.effortLabel).toBe('High')
    expect(labels.currentEffort).toBe(true)
  })

  it('names the running model after a reassignment that left the model to the scheduler', () => {
    const labels = pillLabels({
      ...base,
      workerId: 'w2',
      model: '__auto__',
      worker: { label: 'CodexFirst', defaultEffort: 'medium' },
      current: { workerId: 'w2', model: 'gpt-6-sol', effort: 'xhigh' },
      currentWorkerLabel: 'CodexFirst'
    })
    expect(labels.workerLabel).toBe('CodexFirst')
    expect(labels.selectedWorkerId).toBe('w2')
    expect(labels.modelLabel).not.toMatch(/auto/i)
    expect(labels.effortLabel).not.toMatch(/auto/i)
  })

  it('keeps an explicit pin over what last ran', () => {
    const labels = pillLabels({
      ...base,
      workerId: 'w1',
      model: 'claude-sonnet-5',
      effort: 'low',
      worker: { label: 'ClaudeFirst' },
      current: { workerId: 'w1', model: 'claude-opus-5-5', effort: 'high' },
      currentWorkerLabel: 'ClaudeFirst'
    })
    expect(labels.workerLabel).toBe('ClaudeFirst')
    expect(labels.selectedWorkerId).toBe('w1')
    expect(labels.modelLabel).toMatch(/sonnet/i)
    expect(labels.effortLabel).toBe('Low')
  })

  it('does not borrow the previous account’s model for a reassignment that has not run yet', () => {
    const labels = pillLabels({
      ...base,
      workerId: 'w2',
      model: '__auto__',
      worker: { label: 'CodexFirst' },
      current: { workerId: 'w1', model: 'claude-opus-5-5', effort: 'high' },
      currentWorkerLabel: 'ClaudeFirst'
    })
    expect(labels.workerLabel).toBe('CodexFirst')
    expect(labels.selectedWorkerId).toBe('w2')
    expect(labels.modelLabel).toBe('Auto Model')
    expect(labels.currentEffort).toBe(false)
  })

  it('shows the operator’s pending pick, not the current run, once the selection changes', () => {
    const labels = pillLabels({
      ...base,
      changed: true,
      current: { workerId: 'w1', model: 'claude-opus-5-5', effort: 'high' },
      currentWorkerLabel: 'ClaudeFirst'
    })
    expect(labels.workerLabel).toBe('Auto worker')
    expect(labels.selectedWorkerId).toBe('')
    expect(labels.modelLabel).toBe('Auto model')
  })

  it('shows Auto worker when operator explicitly picks Auto worker on a task that ran on a worker', () => {
    const labels = pillLabels({
      ...base,
      workerId: '',
      changed: true,
      current: { workerId: 'w1', model: 'claude-opus-5-5', effort: 'high' },
      currentWorkerLabel: 'ClaudeThird'
    })
    expect(labels.workerLabel).toBe('Auto worker')
    expect(labels.selectedWorkerId).toBe('')
  })

  it('says Invalid model: <model> when invalidConcreteModel is true (t868)', () => {
    const labels = pillLabels({
      ...base,
      model: 'sol-6',
      invalidConcreteModel: true
    })
    expect(labels.modelLabel).toBe('Invalid model: Sol 6')
  })
})

describe('worker dropdown menu selection (t763)', () => {
  const options = [
    { value: '', label: 'Auto (scheduler decides)' },
    { value: 'w1', label: 'ClaudeFirst (claude-code)' },
    { value: 'w2', label: 'ClaudeSecond (claude-code)' },
    { value: 'w3', label: 'ClaudeThird (claude-code)' }
  ]

  it('shows the running worker as selected and Auto unselected when task ran under Auto worker', () => {
    // When a task ran under Auto worker on ClaudeThird (w3), pillLabels yields selectedWorkerId === 'w3'.
    const labels = pillLabels({
      ...base,
      workerId: '',
      changed: false,
      current: { workerId: 'w3', model: 'claude-opus-5-5', effort: 'high' },
      currentWorkerLabel: 'ClaudeThird'
    })
    expect(labels.workerLabel).toBe('ClaudeThird')
    expect(labels.selectedWorkerId).toBe('w3')

    const html = renderToStaticMarkup(
      <PillOptions
        options={options}
        value={labels.selectedWorkerId}
        ariaLabel="Reassign worker"
        onPick={() => {}}
      />
    )

    // ClaudeThird must be marked selected with the checkmark
    expect(html).toContain('data-value="w3"')
    expect(html).toMatch(/data-value="w3"[^>]*aria-selected="true"/)
    expect(html).toMatch(/data-value="w3"[^>]*pill-option--on/)

    // Auto (scheduler decides) must NOT be marked selected or checked
    expect(html).toMatch(/data-value=""[^>]*aria-selected="false"/)
    expect(html).not.toMatch(/data-value=""[^>]*pill-option--on/)
  })

  it('shows Auto as selected and running worker unselected once operator picks Auto worker', () => {
    // Once operator picks Auto, changed is true, and selectedWorkerId reverts to ''
    const labels = pillLabels({
      ...base,
      workerId: '',
      changed: true,
      current: { workerId: 'w3', model: 'claude-opus-5-5', effort: 'high' },
      currentWorkerLabel: 'ClaudeThird'
    })
    expect(labels.workerLabel).toBe('Auto worker')
    expect(labels.selectedWorkerId).toBe('')

    const html = renderToStaticMarkup(
      <PillOptions
        options={options}
        value={labels.selectedWorkerId}
        ariaLabel="Reassign worker"
        onPick={() => {}}
      />
    )

    // Auto (scheduler decides) must be marked selected with the checkmark
    expect(html).toMatch(/data-value=""[^>]*aria-selected="true"/)
    expect(html).toMatch(/data-value=""[^>]*pill-option--on/)

    // ClaudeThird must NOT be marked selected
    expect(html).toMatch(/data-value="w3"[^>]*aria-selected="false"/)
    expect(html).not.toMatch(/data-value="w3"[^>]*pill-option--on/)
  })
})

describe('initialSelectedModel', () => {
  it('reads tags filed without a policy as Auto, not the account default (t896)', () => {
    expect(initialSelectedModel(undefined, undefined, ['High'])).toBe('__auto__')
    expect(initialSelectedModel(undefined, 'auto', ['Med', 'ZDR'])).toBe('__auto__')
    expect(initialSelectedModel(undefined, 'auto')).toBe('__auto__')
    expect(initialSelectedModel(undefined, 'inherit', ['High'])).toBe('')
    expect(initialSelectedModel(undefined, undefined, [])).toBe('')
    expect(initialSelectedModel('claude-opus-5-5', undefined, ['High'])).toBe('claude-opus-5-5')
    expect(initialSelectedModel()).toBe('')
  })
})

describe('availableAutoTags (t764, tags t1042)', () => {
  it('offers only tags an account’s auto routes carry, never an unticked row’s', () => {
    expect(
      availableAutoTags(
        {
          modelRoutes: [
            { model: 'gemini-3.8-flash', effort: 'high', tags: ['Med', 'Audio'], auto: true },
            { model: 'gemini-3.1-pro', effort: 'high', tags: ['High', 'ZDR'], auto: false }
          ]
        },
        'gemini-3.8-flash'
      )
    ).toEqual(['Med', 'Audio'])
  })

  it('uses the default pair’s tags when this account has no Auto table', () => {
    expect(availableAutoTags({ modelRoutes: [] }, 'gemini-3.8-flash')).toEqual(['Med'])
  })
})

describe('unavailableAutoTags (t899, tags t1042)', () => {
  const worker = {
    modelRoutes: [
      { model: 'claude-opus-5-5', effort: 'high', tags: ['High'], auto: true },
      { model: 'claude-sonnet-5', effort: 'medium', tags: ['Med', 'Audio'], auto: true }
    ]
  }

  it('does not refuse tags when the scheduler still picks the account', () => {
    // No account selected is not "this account has no route".
    expect(availableAutoTags(null, null)).toEqual([])
    expect(unavailableAutoTags('__auto__', ['Med'], null, null)).toBeNull()
  })

  it('refuses a requirement no single pair holds, even when each tag is on the table', () => {
    expect(unavailableAutoTags('__auto__', ['High'], worker, null)).toBeNull()
    expect(unavailableAutoTags('__auto__', ['Med', 'Audio'], worker, null)).toBeNull()
    expect(unavailableAutoTags('__auto__', ['High', 'Audio'], worker, null)).toEqual(['High', 'Audio'])
    expect(unavailableAutoTags('__auto__', ['ZDR'], worker, null)).toEqual(['ZDR'])
  })

  it('says nothing for a pinned model, the account default, or no tags', () => {
    expect(unavailableAutoTags('claude-opus-5-5', ['ZDR'], worker, null)).toBeNull()
    expect(unavailableAutoTags('', ['ZDR'], worker, null)).toBeNull()
    expect(unavailableAutoTags('__auto__', [], worker, null)).toBeNull()
  })
})

function makeTask(constraints: Task['constraints'] = {}): Task {
  return {
    id: 'task-1',
    seq: 1,
    projectId: null,
    title: 'Fix composer pills',
    titleSummary: null,
    kind: 'work',
    status: 'awaiting_human',
    priority: 'P2',
    createdBy: { kind: 'human' },
    parentTaskId: null,
    lineageDepth: 0,
    assignee: null,
    assigneeHint: null,
    mandate: ROOT_MANDATE,
    budget: { grantedTokens: 100000, spentTokens: 0 },
    dependsOn: [],
    notBefore: null,
    deadline: null,
    requires: [],
    constraints,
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
    branchUnit: 1,
    landAfterTurn: null,
    landingTarget: null,
    childDefaults: null,
    debate: null,
    firstRunAt: null,
    lastRunEndedAt: null,
    activeMs: 0,
    activeSince: null,
    ranOn: null,
    ranModel: null,
    ranEffort: null,
    landedBaseSha: null,
    landedHeadSha: null,
    qualityReviewId: null,
    qualityScore: null,
    qualityReviewCount: 0,
    qualityReviewedAt: null,
    qualityReviewer: null,
    qualityManualCount: 0,
    excludedFromStats: false,
    nonGradable: false,
    deletedAt: null,
    createdAt: 1,
    updatedAt: 1
  }
}

function makeFleet(): FleetEntry[] {
  return [
    {
      worker: {
        id: 'w-agy',
        label: 'Antigravity',
        adapterId: 'antigravity-cli',
        enabled: true,
        role: 'worker',
        health: null,
        maxConcurrent: 1,
        defaultModel: 'gemini-4-neon',
        defaultEffort: 'high',
        modelRoutes: [
          { model: 'gemini-4-neon', effort: 'high', tags: ['High', 'ZDR'], auto: true },
          { model: 'gemini-4-hydrogen', effort: 'medium', tags: ['Med', 'Low'], auto: true },
          { model: 'gemini-3.8-flash', effort: 'low', tags: ['Tier:Ultra'], auto: true }
        ],
        createdAt: 1
      } as FleetEntry['worker'],
      sessions: [],
      quota: null
    },
    {
      worker: {
        id: 'w-codex',
        label: 'Codex',
        adapterId: 'codex-cli',
        enabled: true,
        role: 'worker',
        health: null,
        maxConcurrent: 1,
        defaultModel: 'gpt-6-sol',
        defaultEffort: 'medium',
        modelRoutes: [{ model: 'gpt-6-sol', effort: 'medium', tags: ['Med'], auto: true }],
        createdAt: 2
      } as FleetEntry['worker'],
      sessions: [],
      quota: null
    }
  ]
}

const sampleOptions: ModelOptions[] = [
  {
    adapterId: 'antigravity-cli',
    costModelId: 'google.antigravity.2026-08',
    selectableEffort: true,
    models: [
      { id: 'gemini-4-neon', contextWindow: null, effortLevels: ['low', 'medium', 'high'] },
      { id: 'gemini-4-hydrogen', contextWindow: null, effortLevels: ['low', 'medium', 'high', 'xhigh'] }
    ]
  },
  {
    adapterId: 'codex-cli',
    costModelId: 'openai.codex.2026-08',
    selectableEffort: true,
    models: [{ id: 'gpt-6-sol', contextWindow: 400000, effortLevels: ['low', 'medium', 'high'] }]
  }
]

function Harness({
  task,
  fleet,
  options,
  current,
  onChoice
}: {
  task: Task
  fleet: FleetEntry[]
  options: ModelOptions[]
  current: { workerId: string; model: string | null; effort: string | null } | null
  onChoice: (choice: ReassignChoice) => void
}): React.JSX.Element {
  const choice = useReassignChoice(task, fleet, options, current)
  onChoice(choice)
  return <AssignPills choice={choice} disabled={false} />
}

describe('Thread assignment picker', () => {
  it('renders current model and effort with no separate tier pill when Auto Model + [tier:high] has run', () => {
    let captured!: ReassignChoice
    const html = renderToStaticMarkup(
      <Harness
        task={makeTask({ modelPolicy: 'auto', modelTags: ['High'] })}
        fleet={makeFleet()}
        options={sampleOptions}
        current={{ workerId: 'w-agy', model: 'gemini-4-neon', effort: 'high' }}
        onChoice={(choice) => {
          captured = choice
        }}
      />
    )

    expect(captured.workerLabel).toBe('Antigravity')
    expect(captured.modelLabel).toBe('Gemini 4 Neon')
    expect(captured.effortLabel).toBe('High')

    expect(html).toContain('Gemini 4 Neon · High')
    expect(html.match(/aria-haspopup="dialog"/g)).toHaveLength(1)
    const modelBtn = html.match(/<button[^>]*aria-label="Reassign worker and model:[^"]*"[^>]*>/)?.[0]
    expect(modelBtn).toBeTruthy()
    expect(modelBtn).not.toContain('disabled')
  })

  it('shows Auto Model · High on the model pill when no run is active (!onCurrent)', () => {
    const labelsAutoWorker = pillLabels({
      ...base,
      model: '__auto__',
      tags: ['High']
    })
    expect(labelsAutoWorker.modelLabel).toBe('Auto Model · High')

    const html = renderToStaticMarkup(
      <Harness
        task={makeTask({ modelPolicy: 'auto', modelTags: ['High'] })}
        fleet={makeFleet()}
        options={sampleOptions}
        current={null}
        onChoice={() => undefined}
      />
    )
    expect(html).toContain('Auto Model · High')
    expect(html).not.toContain('>High<')
  })

  it('orders Auto Model tiers High, Med, Low before custom tiers and offers feature tags under Auto worker and groups concrete models by worker', () => {
    expect(orderedAutoTierTags(['Low', 'Tier:Ultra', 'High', 'Med', 'ZDR'])).toEqual([
      'High',
      'Med',
      'Low',
      'Tier:Ultra'
    ])

    let captured!: ReassignChoice
    renderToStaticMarkup(
      <Harness
        task={makeTask({ modelPolicy: 'auto', modelTags: ['High'] })}
        fleet={makeFleet()}
        options={sampleOptions}
        current={null}
        onChoice={(c) => {
          captured = c
        }}
      />
    )

    const menuHtml = renderToStaticMarkup(
      <ModelEffortMenu options={captured.routeOptionsFor(captured.workerId)} value="__auto__" ariaLabel="Models" onPick={() => undefined} />
    )
    expect(menuHtml).toContain('Auto Model')
    expect(menuHtml).toContain('Any tier')
    expect(menuHtml).toContain('High')
    expect(menuHtml).toContain('Med')
    expect(menuHtml).toContain('Low')
    expect(menuHtml).toContain('Ultra')
    expect(menuHtml).toContain('Feature tags')
    expect(menuHtml).toContain('ZDR')
    expect(menuHtml).toContain('Models')
    expect(menuHtml).not.toContain('Gemini 4 Neon')
    expect(menuHtml).not.toContain('GPT 6 Sol')
    expect(captured.routeOptionsFor('w-agy').some((option) => option.label === 'Gemini 4 Neon')).toBe(true)
    expect(captured.routeOptionsFor('w-codex').some((option) => option.label === 'GPT 6 Sol')).toBe(true)
    expect(menuHtml).not.toContain('Account default')
  })

  it('shows Account default and that account’s concrete models when a worker is pinned', () => {
    let captured!: ReassignChoice
    renderToStaticMarkup(
      <Harness
        task={makeTask({ workerId: 'w-codex', modelPolicy: 'auto', modelTags: ['Med'] })}
        fleet={makeFleet()}
        options={sampleOptions}
        current={null}
        onChoice={(c) => {
          captured = c
        }}
      />
    )

    const menuHtml = renderToStaticMarkup(
      <ModelEffortMenu options={captured.routeOptionsFor(captured.workerId)} value="__auto__" ariaLabel="Models" onPick={() => undefined} />
    )
    expect(menuHtml).toContain('Account default (GPT 6 Sol)')
    expect(menuHtml).toContain('data-tier-row="Med"')
    expect(menuHtml).not.toContain('Gemini 4 Neon')
  })

  it('switches Auto Model tier while preserving feature tags and builds exact task.setWorker payloads', async () => {
    const { rpc } = await import('../../lib/daemon')
    vi.mocked(rpc).mockReset().mockResolvedValue(undefined as never)

    // Exclusive tier replacement preserves orthogonal feature tags.
    expect(nextTagsForAutoTier(['High', 'ZDR'], 'Med')).toEqual(['Med', 'ZDR'])
    expect(nextTagsForAutoTier(['Med', 'ZDR'], null)).toEqual(['ZDR'])

    // Changed tier changes the Auto Model label and marks changed.
    expect(
      pillLabels({
        ...base,
        model: '__auto__',
        tags: ['Med', 'ZDR'],
        changed: true,
        current: { workerId: 'w-agy', model: 'gemini-4-neon', effort: 'high' },
        currentWorkerLabel: 'Antigravity'
      }).modelLabel
    ).toBe('Auto Model · Med + ZDR')

    // Auto worker + tier payload
    expect(
      reassignApplyPayload({
        taskId: 'task-1',
        workerId: '',
        model: '__auto__',
        tags: ['Med'],
        filedEffort: null
      })
    ).toEqual({
      id: 'task-1',
      workerId: null,
      modelTags: ['Med']
    })

    // Pinned worker + tier payload
    expect(
      reassignApplyPayload({
        taskId: 'task-1',
        workerId: 'w-agy',
        model: '__auto__',
        tags: ['Med'],
        filedEffort: null
      })
    ).toEqual({
      id: 'task-1',
      workerId: 'w-agy',
      model: null,
      modelPolicy: 'auto',
      modelTags: ['Med'],
      effort: null
    })

    // Auto worker + picking concrete fleet model sets worker + model cleanly
    expect(
      reassignApplyPayload({
        taskId: 'task-1',
        workerId: 'w-codex',
        model: 'gpt-6-sol',
        tags: [],
        filedEffort: null
      })
    ).toEqual({
      id: 'task-1',
      workerId: 'w-codex',
      model: 'gpt-6-sol',
      modelPolicy: null,
      modelTags: [],
      effort: null
    })

    let captured!: ReassignChoice
    renderToStaticMarkup(
      <Harness
        task={makeTask({ modelPolicy: 'auto', modelTags: ['High'] })}
        fleet={makeFleet()}
        options={sampleOptions}
        current={null}
        onChoice={(c) => {
          captured = c
        }}
      />
    )
    await captured.apply()
    expect(rpc).toHaveBeenCalledWith('task.setWorker', {
      id: 'task-1',
      workerId: null,
      modelTags: ['High']
    })


  })

  it('shows the renamed custom orchestrator preset label on the thread pill instead of the old slug (t1492)', () => {
    const renamed = pillLabels({
      workerId: 'w-agy',
      model: 'orchestrator:carbon-high-orchestrator',
      effort: '',
      changed: false,
      worker: { label: 'Antigravity', defaultEffort: null },
      inheritedLabel: 'Hydrogen High',
      current: { workerId: 'w-agy', model: 'orchestrator:carbon-high-orchestrator', effort: null },
      currentWorkerLabel: 'Antigravity',
      modelName: (id) => (id === 'orchestrator:carbon-high-orchestrator' ? 'Neon + Sonnet' : null)
    })
    expect(renamed.modelLabel).toBe('Neon + Sonnet')

    const onCurrent = pillLabels({
      workerId: '',
      model: '',
      effort: '',
      changed: false,
      worker: null,
      inheritedLabel: 'CLI default model',
      current: { workerId: 'w-agy', model: 'orchestrator:carbon-high-orchestrator', effort: null },
      currentWorkerLabel: 'Antigravity',
      modelName: (id) => (id === 'orchestrator:carbon-high-orchestrator' ? 'Neon + Sonnet' : null)
    })
    expect(onCurrent.modelLabel).toBe('Neon + Sonnet')
  })

  it('shows a concrete model and effort pin even when workerId is Auto worker (t1548)', () => {
    const labels = pillLabels({
      ...base,
      workerId: '',
      model: 'claude-opus-5-5',
      effort: 'medium',
      current: null
    })
    expect(labels.workerLabel).toBe('Auto worker')
    expect(labels.modelLabel).toMatch(/opus/i)
    expect(labels.modelLabel).not.toBe('Auto model')
    expect(labels.effortLabel).toBe('Med')

    const splitTask = makeTask({ model: 'claude-opus-5-5', effort: 'medium' })
    const options: ModelOptions[] = [
      {
        adapterId: 'antigravity-cli',
        costModelId: 'google.antigravity.2026-08',
        selectableEffort: true,
        models: [
          { id: 'claude-opus-5-5', label: 'Opus 5.5', contextWindow: null, effortLevels: ['low', 'medium', 'high'] },
          { id: 'gemini-4-hydrogen', label: 'Hydrogen', contextWindow: null, effortLevels: ['high'] }
        ]
      }
    ]
    let captured!: ReassignChoice
    const html = renderToStaticMarkup(
      <Harness
        task={splitTask}
        fleet={makeFleet()}
        options={options}
        current={null}
        onChoice={(choice) => {
          captured = choice
        }}
      />
    )
    expect(captured.workerLabel).toBe('Auto worker')
    expect(captured.modelLabel).toMatch(/opus/i)
    expect(captured.effortLabel).toBe('Med')
    expect(captured.showsTags).toBe(false)
    expect(html).toContain('Auto worker')
    expect(html).toContain('Opus 5.5')
    expect(html).toContain('Med')
    expect(html).not.toContain('Auto model')

    const autoPayload = reassignApplyPayload({
      taskId: splitTask.id,
      workerId: '',
      model: '__auto__',
      tags: [],
      filedEffort: null
    })
    expect(autoPayload).toEqual({ id: splitTask.id, workerId: null, modelTags: [] })
  })

  it('never displays · Med for custom/built-in orchestrators or zero-effort models (t1684)', () => {
    // 1. pillLabels hides stale current.effort on custom orchestrator preset.
    const customLabels = pillLabels({
      workerId: 'w-agy',
      model: 'orchestrator:neon-high-orchestrator',
      effort: '',
      changed: false,
      worker: { label: 'Antigravity', defaultEffort: 'medium' },
      inheritedLabel: 'Opus 5.5',
      current: { workerId: 'w-agy', model: 'orchestrator:neon-high-orchestrator', effort: 'medium' },
      currentWorkerLabel: 'Antigravity',
      modelName: (id) => (id === 'orchestrator:neon-high-orchestrator' ? 'Neon High Orchestrator' : null)
    })
    expect(customLabels.modelLabel).toBe('Neon High Orchestrator')
    expect(customLabels.currentEffort).toBe(false)
    expect(customLabels.noEffort).toBe(true)

    // 2. Switching pin from a prior run on Opus (medium) to an orchestrator must not leak · Med.
    const switchedLabels = pillLabels({
      workerId: 'w-agy',
      model: 'orchestrator:neon-high-orchestrator',
      effort: '',
      changed: true,
      worker: { label: 'Antigravity', defaultEffort: 'medium' },
      inheritedLabel: 'Opus 5.5',
      current: { workerId: 'w-agy', model: 'claude-opus-5-5', effort: 'medium' },
      currentWorkerLabel: 'Antigravity',
      modelName: (id) => (id === 'orchestrator:neon-high-orchestrator' ? 'Neon High Orchestrator' : null)
    })
    expect(switchedLabels.currentEffort).toBe(false)
    expect(switchedLabels.noEffort).toBe(true)

    // 3. Switching pin to a different concrete model without pinning effort must not borrow prior run's effort.
    const switchedConcrete = pillLabels({
      workerId: 'w-agy',
      model: 'claude-sonnet-5-5',
      effort: '',
      changed: true,
      worker: { label: 'Antigravity', defaultEffort: 'medium' },
      inheritedLabel: 'Opus 5.5',
      current: { workerId: 'w-agy', model: 'claude-opus-5-5', effort: 'medium' },
      currentWorkerLabel: 'Antigravity'
    })
    expect(switchedConcrete.currentEffort).toBe(false)

    // 4. useReassignChoice + AssignPills render `Neon High Orchestrator` without `· Med`.
    const agyFleet: FleetEntry[] = [
      {
        worker: {
          ...makeFleet()[0]!.worker,
          id: 'w-agy',
          label: 'Antigravity',
          adapterId: 'antigravity-cli',
          defaultModel: 'claude-opus-5-5',
          defaultEffort: 'medium',
          orchestratorPresets: [
            {
              id: 'orchestrator:neon-high-orchestrator',
              label: 'Neon High Orchestrator',
              plannerModel: 'gemini-4-neon',
              plannerEffort: 'high',
              executorModel: 'gemini-4-hydrogen',
              executorEffort: 'high'
            }
          ]
        },
        quota: null,
        sessions: []
      }
    ]
    const agyOptions: ModelOptions[] = [
      {
        adapterId: 'antigravity-cli',
        workerId: 'w-agy',
        costModelId: 'google.antigravity.2026-08',
        selectableEffort: true,
        customOrchestrator: true,
        models: [
          {
            id: 'orchestrator:neon-high-orchestrator',
            label: 'Neon High Orchestrator',
            contextWindow: null,
            effortLevels: []
          },
          {
            id: 'gemini-pro-orchestrator',
            label: 'Orchestrator (Carbon)',
            contextWindow: null,
            effortLevels: []
          },
          {
            id: 'claude-haiku-4-5',
            label: 'Haiku 4.5',
            contextWindow: 200000,
            effortLevels: []
          }
        ]
      }
    ]

    for (const [model, expectedLabel] of [
      ['orchestrator:neon-high-orchestrator', 'Neon High Orchestrator'],
      ['gemini-pro-orchestrator', 'Orchestrator (Carbon)'],
      ['claude-haiku-4-5', 'Haiku 4.5']
    ] as const) {
      let captured!: ReassignChoice
      const html = renderToStaticMarkup(
        <Harness
          task={makeTask({ workerId: 'w-agy', model })}
          fleet={agyFleet}
          options={agyOptions}
          current={{ workerId: 'w-agy', model, effort: 'medium' }}
          onChoice={(c) => {
            captured = c
          }}
        />
      )
      expect(captured.modelLabel).toBe(expectedLabel)
      expect(captured.noEffort).toBe(true)
      expect(captured.currentEffort).toBe(false)
      expect(html).toContain(expectedLabel)
      expect(html).not.toContain('· Med')
    }
  })

  it('never mixes current.model with inherit pin effort (t1727)', () => {
    const codexFleet: FleetEntry[] = [
      {
        worker: {
          ...makeFleet()[1]!.worker,
          id: 'w-codex',
          label: 'CodexFirst',
          adapterId: 'openai-compatible',
          defaultModel: 'gpt-6.2-sol',
          defaultEffort: 'high',
          modelRoutes: [
            { model: 'gpt-6.2-sol', effort: 'high', tags: ['High'], auto: true },
            { model: 'gpt-6.2-sol', effort: 'medium', tags: ['Med'], auto: true }
          ]
        },
        quota: null,
        sessions: []
      }
    ]
    const codexOptions: ModelOptions[] = [
      {
        adapterId: 'openai-compatible',
        workerId: 'w-codex',
        costModelId: 'openai.codex.2026-08',
        selectableEffort: true,
        models: [
          { id: 'gpt-6.3-astra', label: 'GPT 6.3 Astra', contextWindow: 400000, effortLevels: ['low', 'medium', 'high'] },
          { id: 'gpt-6.2-sol', label: 'GPT 6.2 Sol', contextWindow: 400000, effortLevels: ['low', 'medium', 'high'] }
        ]
      }
    ]

    // 1. Exact t1726 screenshot case: inherit + effort medium while running session is gpt-6.3-astra · high.
    let captured!: ReassignChoice
    const html = renderToStaticMarkup(
      <Harness
        task={makeTask({ workerId: 'w-codex', modelPolicy: 'inherit', effort: 'medium' })}
        fleet={codexFleet}
        options={codexOptions}
        current={{ workerId: 'w-codex', model: 'gpt-6.3-astra', effort: 'high' }}
        onChoice={(c) => {
          captured = c
        }}
      />
    )
    expect(captured.modelLabel).toBe('GPT 6.2 Sol')
    expect(captured.effortLabel).toBe('Med')
    expect(captured.showEffort).toBe(true)
    expect(html).toContain('GPT 6.2 Sol · Med')
    expect(html).not.toContain('GPT 6.3 Astra · Med')

    // 2. Inherit with no explicit effort when running model differs must not borrow running effort.
    const diffHtml = renderToStaticMarkup(
      <Harness
        task={makeTask({ workerId: 'w-codex', modelPolicy: 'inherit' })}
        fleet={codexFleet}
        options={codexOptions}
        current={{ workerId: 'w-codex', model: 'gpt-6.3-astra', effort: 'high' }}
        onChoice={(c) => {
          captured = c
        }}
      />
    )
    expect(captured.modelLabel).toBe('GPT 6.2 Sol')
    expect(captured.currentEffort).toBe(false)
    expect(captured.showEffort).toBe(false)
    expect(diffHtml).toContain('GPT 6.2 Sol')
    expect(diffHtml).not.toContain('· High')

    // 3. Inherit with no explicit effort when running model matches shows running effort.
    const sameHtml = renderToStaticMarkup(
      <Harness
        task={makeTask({ workerId: 'w-codex', modelPolicy: 'inherit' })}
        fleet={codexFleet}
        options={codexOptions}
        current={{ workerId: 'w-codex', model: 'gpt-6.2-sol', effort: 'high' }}
        onChoice={(c) => {
          captured = c
        }}
      />
    )
    expect(captured.modelLabel).toBe('GPT 6.2 Sol')
    expect(captured.currentEffort).toBe(true)
    expect(captured.showEffort).toBe(true)
    expect(sameHtml).toContain('GPT 6.2 Sol · High')

    // 4. Auto Model with stale effort: 'medium' shows the running session's paired (model, effort).
    const autoHtml = renderToStaticMarkup(
      <Harness
        task={makeTask({ workerId: 'w-codex', modelPolicy: 'auto', effort: 'medium' })}
        fleet={codexFleet}
        options={codexOptions}
        current={{ workerId: 'w-codex', model: 'gpt-6.3-astra', effort: 'high' }}
        onChoice={(c) => {
          captured = c
        }}
      />
    )
    expect(captured.modelLabel).toBe('GPT 6.3 Astra')
    expect(captured.effortLabel).toBe('High')
    expect(captured.showEffort).toBe(true)
    expect(autoHtml).toContain('GPT 6.3 Astra · High')
    expect(autoHtml).not.toContain('GPT 6.3 Astra · Med')

    // 5. Auto Model with stale effort: 'medium' on an orchestrator run hides effort suffix.
    const orchLabels = pillLabels({
      ...base,
      workerId: 'w-agy',
      model: '__auto__',
      effort: 'medium',
      worker: { label: 'Antigravity', defaultEffort: 'medium' },
      inheritedLabel: 'Gemini 4 Neon',
      inheritedModel: 'gemini-4-neon',
      current: { workerId: 'w-agy', model: 'orchestrator:neon-high-orchestrator', effort: null },
      currentWorkerLabel: 'Antigravity',
      modelName: (id) => (id === 'orchestrator:neon-high-orchestrator' ? 'Neon High Orchestrator' : null)
    })
    expect(orchLabels.modelLabel).toBe('Neon High Orchestrator')
    expect(orchLabels.noEffort).toBe(true)
    expect(orchLabels.showEffort).toBe(false)
  })

  it('handles Smart Route selection, decided tier label, and re-route payload (t1736)', () => {
    expect(initialSelectedModel(undefined, 'smart', ['High'])).toBe('__smart__')
    expect(
      reassignApplyPayload({
        taskId: 't1736',
        workerId: 'w-old',
        model: '__smart__',
        tags: ['High'],
        filedEffort: 'high'
      })
    ).toEqual({
      id: 't1736',
      workerId: null,
      modelPolicy: 'smart',
      modelTags: []
    })

    expect(
      pillLabels({
        ...base,
        model: '__smart__',
        smartRouteTier: 'Med'
      }).modelLabel
    ).toBe('Smart Route · Med')

    expect(
      pillLabels({
        ...base,
        model: '__smart__',
        smartRouteTier: 'Med',
        changed: true
      }).modelLabel
    ).toBe('Smart Route')

    // Re-route (Smart) on a task with an existing smartRoute decision marks changed even before first run.
    let captured!: ReassignChoice
    const Harness = ({
      task,
      fleet,
      options,
      onChoice
    }: {
      task: Task
      fleet: FleetEntry[]
      options: ModelOptions[]
      onChoice: (c: ReassignChoice) => void
    }): React.JSX.Element => {
      const c = useReassignChoice(task, fleet, options, null, true)
      onChoice(c)
      return <span />
    }
    const smartTask: Task = {
      id: 't-smart',
      seq: 1736,
      projectId: 'p1',
      parentTaskId: null,
      title: 'Smart task',
      titleSummary: null,
      status: 'ready',
      kind: 'work',
      priority: 'P2',
      assignee: null,
      ranOn: null,
      ranModel: null,
      ranEffort: null,
      branch: null,
      landingTarget: null,
      createdAt: 0,
      updatedAt: 0,
      deadline: null,
      notBefore: null,
      holdReason: null,
      holdUntil: null,
      quotaOverrideUntil: null,
      handoffNote: null,
      estTokens: null,
      requires: [],
      dependsOn: [],
      finishPolicy: 'inherit',
      sessionSharing: 'inherit',
      completionMode: 'inherit',
      workspaceMode: 'inherit',
      autoCompact: 'inherit',
      objective: null,
      constraints: {
        modelPolicy: 'smart',
        smartRoute: { status: 'decided', tier: 'Med', why: 'orchestration', basis: 'controller' }
      },
      mandate: ROOT_MANDATE,
      budget: { grantedTokens: 0, spentTokens: 0 },
      lineageDepth: 0,
      excludedFromStats: false
    } as unknown as Task
    renderToStaticMarkup(<Harness task={smartTask} fleet={[]} options={[]} onChoice={(c) => { captured = c }} />)
    expect(captured.changed).toBe(false)
    expect(captured.modelLabel).toBe('Smart Route · Med')
    expect(captured.routeOptionsFor('')[0]?.label).toBe('Re-route (Smart)')
  })
})
