import { describe, expect, it } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import type { Run, TaskMessage } from '@shared/tasks'
import { Thread } from '../TaskThread'

const msg = (over: Partial<TaskMessage> & Pick<TaskMessage, 'id' | 'role' | 'text' | 'ts'>): TaskMessage => ({
  taskId: 't-thread',
  event: null,
  detail: null,
  runId: null,
  deliveredAt: null,
  attachments: [],
  ...over
})

const run = (id: string, startedAt: number, prompt: string, endedAt: number | null = null): Run =>
  ({
    id,
    taskId: 't-thread',
    workerId: 'w1',
    adapterId: 'claude-code',
    startedAt,
    endedAt,
    prompt
  }) as Run

describe('Thread rendering for queued follow-up prompts (t1464)', () => {
  it('renders a queued follow-up below the live active turn bubble with a Queued badge', () => {
    const html = renderToStaticMarkup(
      <Thread
        messages={[
          msg({ id: 1, role: 'human', text: 'First prompt', ts: 100, deliveredAt: 105 }),
          msg({ id: 2, role: 'human', text: 'Queued follow-up', ts: 150, queued: true, deliveredAt: null })
        ]}
        runs={[run('r1', 105, 'First turn prompt')]}
        activity={[
          { text: 'Turn 1 thinking step 1', ts: 120, afterMessageId: 1 },
          { text: 'Turn 1 thinking step 2', ts: 180, afterMessageId: 1 }
        ]}
        live={true}
        landing={false}
        working={true}
      />
    )

    const firstIdx = html.indexOf('First prompt')
    const step1Idx = html.indexOf('Turn 1 thinking step 1')
    const step2Idx = html.indexOf('Turn 1 thinking step 2')
    const queuedIdx = html.indexOf('Queued follow-up')
    const badgeIdx = html.indexOf('class="msg-queued"')

    expect(firstIdx).toBeGreaterThan(-1)
    expect(step1Idx).toBeGreaterThan(firstIdx)
    expect(step2Idx).toBeGreaterThan(step1Idx)
    expect(queuedIdx).toBeGreaterThan(step2Idx)
    expect(badgeIdx).toBeGreaterThan(queuedIdx)
  })

  it('renders a still-queued follow-up below the completed conversation answer, not up front', () => {
    const html = renderToStaticMarkup(
      <Thread
        messages={[
          msg({ id: 1, role: 'human', text: 'First prompt', ts: 100, deliveredAt: 105 }),
          msg({ id: 2, role: 'human', text: 'Queued follow-up', ts: 150, queued: true, deliveredAt: null }),
          msg({ id: 3, role: 'agent', text: 'First answer', runId: 'r1', ts: 200 })
        ]}
        runs={[run('r1', 105, 'First turn prompt', 200)]}
        activity={[]}
        live={false}
        landing={false}
        working={false}
      />
    )

    const firstIdx = html.indexOf('First prompt')
    const answerIdx = html.indexOf('First answer')
    const queuedIdx = html.indexOf('Queued follow-up')

    expect(firstIdx).toBeGreaterThan(-1)
    expect(answerIdx).toBeGreaterThan(firstIdx)
    expect(queuedIdx).toBeGreaterThan(answerIdx)
    expect(html).toContain('class="msg-queued"')
  })

  it('clears the Queued badge and keeps the delivered prompt below the prior answer and above the next turn', () => {
    const html = renderToStaticMarkup(
      <Thread
        messages={[
          msg({ id: 1, role: 'human', text: 'First prompt', ts: 100, deliveredAt: 105 }),
          msg({ id: 3, role: 'agent', text: 'First answer', runId: 'r1', ts: 200 }),
          msg({ id: 2, role: 'human', text: 'Queued follow-up', ts: 150, queued: false, deliveredAt: 250 }),
          msg({ id: 4, role: 'agent', text: 'Second answer', runId: 'r2', ts: 300 })
        ]}
        runs={[
          run('r1', 105, 'First turn prompt', 200),
          run('r2', 260, 'Second turn prompt', 300)
        ]}
        activity={[]}
        live={false}
        landing={false}
        working={false}
      />
    )

    const firstIdx = html.indexOf('First prompt')
    const answer1Idx = html.indexOf('First answer')
    const queuedIdx = html.indexOf('Queued follow-up')
    const answer2Idx = html.indexOf('Second answer')

    expect(html).not.toContain('class="msg-queued"')
    expect(firstIdx).toBeGreaterThan(-1)
    expect(answer1Idx).toBeGreaterThan(firstIdx)
    expect(queuedIdx).toBeGreaterThan(answer1Idx)
    expect(answer2Idx).toBeGreaterThan(queuedIdx)
  })
})

describe('Thread live activity disclosure and last activity age (t1683)', () => {
  it('folds live activity lines into a collapsed expandable badge showing step count and last activity age', () => {
    const now = 1_700_000_020_000
    const html = renderToStaticMarkup(
      <Thread
        messages={[msg({ id: 1, role: 'human', text: 'Investigate bug', ts: now - 30_000, deliveredAt: now - 29_000 })]}
        runs={[run('r1', now - 29_000, 'Investigate prompt')]}
        activity={[
          { text: '[Tool: read_file]', ts: now - 20_000, afterMessageId: 1 },
          { text: '[run: cargo test]', ts: now - 10_000, afterMessageId: 1 }
        ]}
        activityCount={45}
        live={true}
        landing={false}
        now={now}
        working={true}
      />
    )

    expect(html).toContain('class="msg-chip-disclosure msg-live-disclosure"')
    expect(html).not.toContain('msg-live-disclosure" open=')
    expect(html).toContain('Agent is working in 45 steps…')
    expect(html).toContain('[Tool: read_file]')
    expect(html).toContain('[run: cargo test]')
    expect(html).toContain('Last activity 10s ago')
  })

  it('shows Started age under empty Thinking bubble when no activity lines have arrived yet', () => {
    const now = 1_700_000_020_000
    const html = renderToStaticMarkup(
      <Thread
        messages={[msg({ id: 1, role: 'human', text: 'Start work', ts: now - 12_000, deliveredAt: now - 10_000 })]}
        runs={[run('r1', now - 10_000, 'Start prompt')]}
        activity={[]}
        live={true}
        landing={false}
        now={now}
        working={true}
      />
    )

    expect(html).toContain('Thinking…')
    expect(html).toContain('Started 10s ago')
  })
})

describe('Thread duplicate bubble and disclosure prevention (t1690)', () => {
  it('reproduces the t1685 thread shape without duplicating prose, steps disclosure, or landing bubbles', () => {
    const prose = `I have applied all fixes across Steps 1–4.\n\n${'Verification line details. '.repeat(310)}Root causes fixed.`
    const truncatedDup = prose.slice(0, 7998)
    const runWithActivity: Run = {
      ...run('r1', 100, 'Fix prompt', 200),
      activity: [
        { text: '[Tool: read_file]', ts: 110 },
        { text: '[run: cargo test]', ts: 120 }
      ]
    }
    const html = renderToStaticMarkup(
      <Thread
        messages={[
          msg({ id: 1, role: 'human', text: 'Looks like t1684 is stuck.', ts: 100 }),
          msg({ id: 2, role: 'agent', text: prose, runId: 'r1', ts: 200 }),
          msg({ id: 3, role: 'agent', text: 'Fixed deadlock and stall watchdog.', runId: 'r1', event: 'task_complete' as TaskMessage['event'], ts: 200 }),
          msg({ id: 4, role: 'agent', text: truncatedDup, runId: 'r1', ts: 201 }),
          msg({ id: 5, role: 'system', text: 'Landing `warmstart/t1685` onto `main`…', event: 'landing.started', ts: 202 })
        ]}
        runs={[runWithActivity]}
        activity={[]}
        live={false}
        landing={true}
        working={false}
      />
    )

    expect(html.match(/I have applied all fixes across Steps 1–4\./g)?.length).toBe(1)
    expect(html.match(/Fixed deadlock and stall watchdog\./g)?.length).toBe(1)
    expect(html.match(/class="msg-chip-disclosure"/g)?.length).toBe(1)
    expect(html.match(/msg--landing/g)?.length).toBe(1)
    expect(html).not.toContain('Landing `warmstart/t1685`')
  })

  it('keeps prior failed attempt landing.started visible while hiding the active duplicate', () => {
    const html = renderToStaticMarkup(
      <Thread
        messages={[
          msg({ id: 1, role: 'human', text: 'Ship it', ts: 100 }),
          msg({ id: 2, role: 'system', text: 'First landing attempt…', event: 'landing.started', ts: 150 }),
          msg({ id: 3, role: 'system', text: 'Rebase conflict', event: 'landing.failed', ts: 160 }),
          msg({ id: 4, role: 'system', text: 'Second landing attempt…', event: 'landing.started', ts: 200 })
        ]}
        runs={[run('r1', 100, 'Ship it', 140)]}
        activity={[]}
        live={false}
        landing={true}
        working={false}
      />
    )

    expect(html).toContain('First landing attempt…')
    expect(html).toContain('Rebase conflict')
    expect(html).not.toContain('Second landing attempt…')
    expect(html.match(/msg--landing/g)?.length).toBe(1)
  })

  it('shows the static landing.started message again once landing is false', () => {
    const html = renderToStaticMarkup(
      <Thread
        messages={[
          msg({ id: 1, role: 'human', text: 'Ship it', ts: 100 }),
          msg({ id: 2, role: 'system', text: 'Manual landing attempt…', event: 'landing.started', ts: 150 })
        ]}
        runs={[run('r1', 100, 'Ship it', 140)]}
        activity={[]}
        live={false}
        landing={false}
        working={false}
      />
    )

    expect(html).toContain('Manual landing attempt…')
    expect(html).not.toContain('msg--landing')
  })
})
