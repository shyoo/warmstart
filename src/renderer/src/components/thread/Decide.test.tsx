import { describe, expect, it } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import type { Task } from '@shared/tasks'
import type { FleetEntry } from '../../lib/daemon'
import { Decide, QuotaDecide, runSettleAction, type PendingWorkState } from './Decide'
import type { ReassignChoice } from './Reassign'

const fleet = [
  { worker: { id: 'second', label: 'ClaudeSecond', adapterId: 'claude-code', enabled: true, role: 'worker' } },
  { worker: { id: 'first', label: 'ClaudeFirst', adapterId: 'claude-code', enabled: true, role: 'worker' } }
] as FleetEntry[]

function task(reassignWorkerId?: string | null): Task {
  return {
    id: 'task', status: 'running', assignee: 'second', constraints: { workerId: 'second' },
    quotaOverrideUntil: null, holdReason: null,
    quotaPreemptWarning: {
      trigger: 'window', reason: '92% of 5h window used', preemptAt: Date.now() + 60_000,
      resumeAt: Date.now() + 3_600_000, action: 'handoff', canCompact: true,
      reassignWorkerId
    }
  } as Task
}

const choice = (changed = false): ReassignChoice => ({ changed } as ReassignChoice)

function handoffButton(markup: string): string {
  return markup.match(/<button[^>]*>Hand off &amp; reassign<\/button>/)?.[0] ?? ''
}

describe('quota handoff destination', () => {
  const render = (destination?: string | null) => renderToStaticMarkup(
    <QuotaDecide task={task(destination)} fleet={fleet} modelOptions={[]} now={Date.now()}
      choice={choice()} onRefresh={async () => {}} />
  )

  const pauseButton = (markup: string): string =>
    markup.match(/<button[^>]*>Hand off &amp; pause<\/button>/)?.[0] ?? ''

  it('asks for a destination without drawing Hand off & reassign as a dead button', () => {
    const markup = render()
    expect(markup).toContain('Choose destination…')
    expect(handoffButton(markup)).not.toContain('disabled')
    expect(handoffButton(markup)).toContain('aria-pressed="false"')
  })

  it('marks the saved choice as pressed instead of disabling it', () => {
    // No redirect saved: pause is the standing choice, reassign is not.
    const paused = render()
    expect(pauseButton(paused)).toContain('aria-pressed="true"')
    expect(pauseButton(paused)).not.toContain('disabled')
  })

  it('distinguishes a saved Auto redirect from an unset destination', () => {
    const markup = render(null)
    expect(markup).toContain('Auto worker · Automatic routing')
    expect(markup).not.toContain('Choose destination…')
    expect(handoffButton(markup)).toContain('aria-pressed="true"')
    expect(handoffButton(markup)).not.toContain('disabled')
    expect(pauseButton(markup)).toContain('aria-pressed="false"')
    expect(pauseButton(markup)).not.toContain('disabled')
  })

  it('shows the named worker when a redirect was saved', () => {
    const markup = render('first')
    expect(markup).toContain('ClaudeFirst · Account default')
    expect(handoffButton(markup)).toContain('aria-pressed="true"')
    expect(handoffButton(markup)).not.toContain('disabled')
  })

  it('shows Auto Model · High inside the single model picker with no separate tags pill', () => {
    const t = task('first')
    t.quotaPreemptWarning = {
      ...t.quotaPreemptWarning!,
      reassignModelPolicy: 'auto',
      reassignModelTags: ['High']
    }
    const modelOptions = [
      {
        adapterId: 'claude-code',
        costModelId: 'anthropic.claude.2026-08',
        selectableEffort: true,
        models: [
          { id: 'claude-opus-5-5', label: 'Opus 5.5', contextWindow: null, effortLevels: ['medium', 'high'] }
        ]
      }
    ]
    const markup = renderToStaticMarkup(
      <QuotaDecide task={t} fleet={fleet} modelOptions={modelOptions} now={Date.now()}
        choice={choice()} onRefresh={async () => {}} />
    )
    expect(markup.match(/aria-haspopup="dialog"/g)).toHaveLength(1)
    expect(markup).toContain('aria-label="Handoff destination: ClaudeFirst · Auto Model · High"')
    expect(markup).toContain('Auto Model · High')
    expect(markup).not.toContain('Any tags')
    expect(markup).not.toContain('Handoff destination tags')
  })
})

describe('quota hold: reassigning is the composer job', () => {
  const held = (status: Task['status'], holdReason: string | null): Task => ({
    id: 'task', status, assignee: 'second', constraints: { workerId: 'second' },
    quotaOverrideUntil: null, holdReason, quotaPreemptWarning: null
  } as Task)
  const gate = 'ClaudeSecond at 93% of its Claude 5h window (read 16m ago)'
  const render = (t: Task, changed = false) => renderToStaticMarkup(
    <QuotaDecide task={t} fleet={fleet} modelOptions={[]} now={Date.now()}
      choice={choice(changed)} onRefresh={async () => {}} />
  )

  it.each([['held', held('ready', gate)], ['preempted', held('paused_quota', null)]])(
    'a %s task draws no second message box or reassign pickers', (_name, t) => {
      const markup = render(t)
      expect(markup).not.toContain('<textarea')
      expect(markup).not.toContain('aria-label="Reassign worker"')
      expect(markup).toContain('assignment below the reply box')
      expect(markup).not.toContain('data-armed')
    }
  )

  it('keeps the gate override beside the pointer', () => {
    expect(render(held('ready', gate))).toContain('Run now anyway')
  })

  it('says Reassign is ready once the composer pills differ from the pin', () => {
    const markup = render(held('ready', gate), true)
    expect(markup).toContain('data-armed="true"')
    expect(markup).toContain('Reassign is ready')
  })
})

describe('settle strip disables actions while task.landing is true (t1453)', () => {
  const workState = (land: boolean, commit = false): PendingWorkState => ({
    pending: {
      supported: true,
      reason: '',
      branch: 'warmstart/t1438.3-status',
      unclaimed: false,
      dirtyFiles: commit ? 1 : 0,
      untrackedFiles: 0,
      unlandedCommits: land ? 1 : 0,
      hasDiff: commit
    },
    reread: async () => {},
    controls: { commit, land, cannotLook: false, uncommitted: commit },
    confirmFinish: false,
    setConfirmFinish: () => {}
  })

  const settleTask = (over: Partial<Task> = {}): Task =>
    ({
      id: 't1438',
      seq: 1438,
      kind: 'conversation',
      status: 'awaiting_human',
      branch: 'warmstart/t1438.3-status',
      finishPolicy: 'inherit',
      workspaceMode: 'inherit',
      holdReason: null,
      landing: false,
      ...over
    }) as Task

  const buttonTag = (markup: string, ariaOrText: string): string => {
    const buttons = markup.match(/<button\b[^>]*>.*?<\/button>/g) ?? []
    return buttons.find((b) => b.includes(ariaOrText)) ?? ''
  }

  it('disables both halves of Land and prefixes its tooltip when task.landing is true', () => {
    const markup = renderToStaticMarkup(
      <Decide
        task={settleTask({ landing: true })}
        blocking={0}
        work={workState(true, true)}
        choice={choice()}
        onRefresh={async () => {}}
      />
    )
    const landMain = buttonTag(markup, 'aria-label="Land this conversation"')
    const landMenu = buttonTag(markup, 'aria-label="Landing strategy for this branch"')
    const commitMain = buttonTag(markup, 'aria-label="Commit this conversation"')
    const commitMenu = buttonTag(markup, 'aria-label="Landing strategy for this commit"')
    expect(landMain).toContain('disabled=""')
    expect(landMenu).toContain('disabled=""')
    expect(commitMain).toContain('disabled=""')
    expect(commitMenu).toContain('disabled=""')
    expect(landMain).toContain('Landing is already in progress.')
  })

  it('keeps Land and Commit enabled when task.landing is false', () => {
    const markup = renderToStaticMarkup(
      <Decide
        task={settleTask({ landing: false })}
        blocking={0}
        work={workState(true, true)}
        choice={choice()}
        onRefresh={async () => {}}
      />
    )
    expect(buttonTag(markup, 'aria-label="Land this conversation"')).not.toContain('disabled')
    expect(buttonTag(markup, 'aria-label="Landing strategy for this branch"')).not.toContain('disabled')
    expect(buttonTag(markup, 'aria-label="Commit this conversation"')).not.toContain('disabled')
  })

  it('disables Retry landing and Resolve & retry during task.landing', () => {
    const relandMarkup = renderToStaticMarkup(
      <Decide
        task={settleTask({
          kind: 'work',
          landing: true,
          holdReason: 'landing failed: trunk was busy'
        })}
        blocking={0}
        work={workState(false, false)}
        choice={choice()}
        onRefresh={async () => {}}
      />
    )
    expect(buttonTag(relandMarkup, 'Retry landing')).toContain('disabled=""')

    const resolveMarkup = renderToStaticMarkup(
      <Decide
        task={settleTask({
          kind: 'work',
          landing: true,
          holdReason: 'Landing failed: Project checks failed'
        })}
        blocking={0}
        work={workState(false, false)}
        choice={choice()}
        onRefresh={async () => {}}
      />
    )
    expect(buttonTag(resolveMarkup, 'Resolve &amp; retry')).toContain('disabled=""')
  })

  it('includes live landingProgress detail in the disabled Land tooltip', () => {
    const markup = renderToStaticMarkup(
      <Decide
        task={settleTask({
          landing: true,
          landingProgress: {
            phase: 'queued_checks',
            startedAt: Date.now() - 120_000,
            queuedBehind: 2,
            activeProject: 'koland',
            activeTaskSeq: 1597,
            activeCommand: 'cargo test --locked --workspace'
          }
        })}
        blocking={0}
        work={workState(true, true)}
        choice={choice()}
        onRefresh={async () => {}}
      />
    )
    const landMain = buttonTag(markup, 'aria-label="Land this conversation"')
    expect(landMain).toContain('Landing is already in progress.')
    expect(landMain).toContain('Queued for checks behind 2 other landings (koland t1597: cargo test --locked --workspace)')
  })
})

describe('workspace held recovery actions', () => {
  const heldTask = (): Task => ({
    id: 'ws-held',
    status: 'ready',
    assignee: null,
    constraints: {},
    quotaOverrideUntil: null,
    holdReason: 'workspace held: could not ensure workspace pool for awardtracker: ws1 is not a registered pool workspace',
    holdUntil: null,
    quotaPreemptWarning: null
  }) as Task

  it('shows Retry now, Run in trunk, and Stop without agent reassignment prose', () => {
    const markup = renderToStaticMarkup(
      <QuotaDecide
        task={heldTask()}
        fleet={fleet}
        modelOptions={[]}
        now={Date.now()}
        choice={choice()}
        canSwitchToTrunk
        onStop={async () => {}}
        onRefresh={async () => {}}
      />
    )
    expect(markup).toContain('workspace held')
    expect(markup).toContain('Retry now')
    expect(markup).toContain('Run in trunk')
    expect(markup).toContain('>Stop</button>')
    expect(markup).not.toContain('To move it to another agent')
    expect(markup).not.toContain('Run now anyway')
  })

  it('omits Run in trunk when canSwitchToTrunk is false or omitted', () => {
    const markup = renderToStaticMarkup(
      <QuotaDecide
        task={heldTask()}
        fleet={fleet}
        modelOptions={[]}
        now={Date.now()}
        choice={choice()}
        onStop={async () => {}}
        onRefresh={async () => {}}
      />
    )
    expect(markup).toContain('Retry now')
    expect(markup).not.toContain('Run in trunk')
    expect(markup).toContain('>Stop</button>')
    expect(markup).not.toContain('To move it to another agent')
  })
})

describe('runSettleAction surfaces errors and structured refusals (t1764)', () => {
  it('captures rejected RPC errors without rejecting and still refreshes state', async () => {
    const busyStates: boolean[] = []
    const errors: Array<string | null> = []
    let refreshed = 0
    let rereadCount = 0

    await runSettleAction({
      run: async () => {
        throw new Error('Refusing to move bookmark backwards or sideways: main')
      },
      fallbackError: 'the branch could not be landed',
      setBusy: (b) => busyStates.push(b),
      setError: (e) => errors.push(e),
      onRefresh: async () => {
        refreshed += 1
      },
      reread: async () => {
        rereadCount += 1
      }
    })

    expect(busyStates).toEqual([true, false])
    expect(errors).toEqual([null, 'Refusing to move bookmark backwards or sideways: main'])
    expect(refreshed).toBe(1)
    expect(rereadCount).toBe(1)
  })

  it('surfaces structured refusal strings and preserves error when refresh throws', async () => {
    const errors: Array<string | null> = []
    await runSettleAction({
      run: async () => "rebase conflict landing 'feat' onto 'main' (conflicted files: HANDOFF.md)",
      fallbackError: 'fallback',
      setBusy: () => {},
      setError: (e) => errors.push(e),
      onRefresh: async () => {
        throw new Error('refresh failed')
      },
      reread: async () => {
        throw new Error('reread failed')
      }
    })
    expect(errors).toEqual([
      null,
      "rebase conflict landing 'feat' onto 'main' (conflicted files: HANDOFF.md)"
    ])
  })

  it('clears prior errors on success', async () => {
    const errors: Array<string | null> = []
    await runSettleAction({
      run: async () => null,
      fallbackError: 'fallback',
      setBusy: () => {},
      setError: (e) => errors.push(e),
      onRefresh: async () => {},
      reread: async () => {}
    })
    expect(errors).toEqual([null])
  })
})

describe('settle strip action items for conflict and Rust trunk-blocked reasons (t1764)', () => {
  const workState = (land: boolean): PendingWorkState => ({
    pending: {
      supported: true,
      reason: '',
      branch: 'warmstart/t1761-land',
      unclaimed: false,
      dirtyFiles: 0,
      untrackedFiles: 0,
      unlandedCommits: land ? 1 : 0,
      hasDiff: false
    },
    reread: async () => {},
    controls: { commit: false, land, cannotLook: false, uncommitted: false },
    confirmFinish: false,
    setConfirmFinish: () => {}
  })

  it('shows Resolve & retry beside Land when a conversation has a rebase conflict', () => {
    const markup = renderToStaticMarkup(
      <Decide
        task={{
          id: 't1761',
          seq: 1761,
          kind: 'conversation',
          status: 'awaiting_human',
          branch: 'warmstart/t1761-land',
          finishPolicy: 'inherit',
          workspaceMode: 'inherit',
          holdReason:
            "rebase conflict landing 'warmstart/t1761-land' onto 'main' (conflicted files: HANDOFF.md) — use Resolve & retry to rebase and resolve conflicts",
          landing: false
        } as Task}
        blocking={0}
        work={workState(true)}
        choice={choice()}
        onRefresh={async () => {}}
      />
    )
    expect(markup).toContain('aria-label="Land this conversation"')
    expect(markup).toContain('Resolve &amp; retry')
  })

  it('shows Resolve & retry and Retry landing for Rust detached HEAD trunk holds', () => {
    const markup = renderToStaticMarkup(
      <Decide
        task={{
          id: 't1762',
          seq: 1762,
          kind: 'work',
          status: 'awaiting_human',
          branch: 'warmstart/t1762-fix',
          finishPolicy: 'inherit',
          workspaceMode: 'inherit',
          holdReason: "trunk checkout is on 'detached HEAD' instead of 'main'",
          landing: false
        } as Task}
        blocking={0}
        work={workState(false)}
        choice={choice()}
        onRefresh={async () => {}}
      />
    )
    expect(markup).toContain('Resolve &amp; retry')
    expect(markup).toContain('Retry landing')
  })
})

describe('orchestration mode hides Land and Retry landing (t1767)', () => {
  const workState = (land: boolean, commit = false): PendingWorkState => ({
    pending: {
      supported: true,
      reason: '',
      branch: 'warmstart/t1755-orchestrate',
      unclaimed: false,
      dirtyFiles: commit ? 1 : 0,
      untrackedFiles: 0,
      unlandedCommits: land ? 2 : 0,
      hasDiff: commit
    },
    reread: async () => {},
    controls: { commit, land, cannotLook: false, uncommitted: commit },
    confirmFinish: false,
    setConfirmFinish: () => {}
  })

  const orchTask = (over: Partial<Task> = {}): Task =>
    ({
      id: 't1755',
      seq: 1755,
      kind: 'conversation',
      status: 'awaiting_human',
      branch: 'warmstart/t1755-orchestrate',
      finishPolicy: 'inherit',
      workspaceMode: 'inherit',
      holdReason: null,
      landing: false,
      ...over
    }) as Task

  it('renders nothing when orchestrating with clean unlanded commits', () => {
    const markup = renderToStaticMarkup(
      <Decide
        task={orchTask()}
        blocking={0}
        work={workState(true, false)}
        choice={choice()}
        orchestrating
        onRefresh={async () => {}}
      />
    )
    expect(markup).toBe('')
  })

  it('keeps Commit visible while hiding Land when orchestrating with uncommitted edits', () => {
    const markup = renderToStaticMarkup(
      <Decide
        task={orchTask()}
        blocking={0}
        work={workState(true, true)}
        choice={choice()}
        orchestrating
        onRefresh={async () => {}}
      />
    )
    expect(markup).toContain('aria-label="Commit this conversation"')
    expect(markup).not.toContain('aria-label="Land this conversation"')
    expect(markup).not.toContain('Retry landing')
  })

  it('hides Retry landing while orchestrating even with a relandable hold reason', () => {
    const markup = renderToStaticMarkup(
      <Decide
        task={orchTask({
          kind: 'work',
          holdReason: 'landing failed: trunk was busy'
        })}
        blocking={0}
        work={workState(false, false)}
        choice={choice()}
        orchestrating
        onRefresh={async () => {}}
      />
    )
    expect(markup).not.toContain('Retry landing')
    expect(markup).not.toContain('aria-label="Land this task"')
  })

  it('shows Land normally when not orchestrating', () => {
    const markup = renderToStaticMarkup(
      <Decide
        task={orchTask()}
        blocking={0}
        work={workState(true, false)}
        choice={choice()}
        orchestrating={false}
        onRefresh={async () => {}}
      />
    )
    expect(markup).toContain('aria-label="Land this conversation"')
  })
})

describe('live landing feedback in settle strip (t1770)', () => {
  const workState = (land: boolean): PendingWorkState => ({
    pending: {
      supported: true,
      reason: '',
      branch: 'warmstart/t1770-feedback',
      unclaimed: false,
      dirtyFiles: 0,
      untrackedFiles: 0,
      unlandedCommits: land ? 1 : 0,
      hasDiff: false
    },
    reread: async () => {},
    controls: { commit: false, land, cannotLook: false, uncommitted: false },
    confirmFinish: false,
    setConfirmFinish: () => {}
  })

  const landingTask = (over: Partial<Task> = {}): Task =>
    ({
      id: 't1770',
      seq: 1770,
      kind: 'conversation',
      status: 'awaiting_human',
      branch: 'warmstart/t1770-feedback',
      finishPolicy: 'inherit',
      workspaceMode: 'inherit',
      holdReason: null,
      landing: true,
      ...over
    }) as Task

  it('shows Landing… label and default role="status" progress note while landing', () => {
    const markup = renderToStaticMarkup(
      <Decide
        task={landingTask()}
        blocking={0}
        work={workState(true)}
        choice={choice()}
        onRefresh={async () => {}}
      />
    )
    expect(markup).toContain('aria-label="Land this conversation"')
    expect(markup).toContain('>Landing…</button>')
    expect(markup).toContain('role="status"')
    expect(markup).toContain('Landing — rebasing, verifying and merging…')
  })

  it('formats active landingProgress with phase, command, and elapsed time', () => {
    const now = 1_700_000_012_000
    const markup = renderToStaticMarkup(
      <Decide
        task={landingTask({
          landingProgress: {
            phase: 'running_checks',
            startedAt: now - 5_000,
            command: 'cargo xtask verify-landing',
            step: 1,
            totalSteps: 2
          }
        })}
        blocking={0}
        work={workState(true)}
        choice={choice()}
        now={now}
        onRefresh={async () => {}}
      />
    )
    expect(markup).toContain('role="status"')
    expect(markup).toContain('Running check 1/2: cargo xtask verify-landing · 5s')
  })

  it('stays mounted with role="status" note when unlandedCommits drops to 0 mid-landing', () => {
    const markup = renderToStaticMarkup(
      <Decide
        task={landingTask({
          landingProgress: {
            phase: 'merging',
            startedAt: 1_700_000_000_000
          }
        })}
        blocking={0}
        work={workState(false)}
        choice={choice()}
        now={1_700_000_003_000}
        onRefresh={async () => {}}
      />
    )
    expect(markup).not.toBe('')
    expect(markup).toContain('role="status"')
    expect(markup).toContain('Merging into target… · 3s')
  })
})
