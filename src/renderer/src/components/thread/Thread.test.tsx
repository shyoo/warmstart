import { describe, expect, it } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import type { Run, TaskMessage } from '@shared/tasks'
import { Thread } from '../TaskThread'
import { when } from '../../lib/format'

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

describe('Thread live activity disclosure and timing', () => {
  it('shows last activity as a clock time alongside the elapsed duration of the open run', () => {
    const lastActivityAt = new Date().setHours(23, 23, 15, 0)
    const now = lastActivityAt + 10_000
    const html = renderToStaticMarkup(
      <Thread
        messages={[msg({ id: 1, role: 'human', text: 'Investigate bug', ts: now - 126_000, deliveredAt: now - 125_000 })]}
        runs={[run('r1', now - 125_000, 'Investigate prompt')]}
        activity={[
          { text: '[Tool: read_file]', ts: lastActivityAt - 60_000, afterMessageId: 1 },
          { text: '[run: cargo test]', ts: lastActivityAt, afterMessageId: 1 }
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
    const clockTime = new Date(lastActivityAt).toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' })
    expect(html).toContain(`Last activity <time dateTime="${new Date(lastActivityAt).toISOString()}"`)
    expect(html).toContain(`>${clockTime}</time> · 2m elapsed`)
  })

  it('shows the start time and elapsed duration when no activity lines have arrived yet', () => {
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
    expect(html).toContain(`Started <time dateTime="${new Date(now - 10_000).toISOString()}"`)
    expect(html).toContain(`>${when(now - 10_000)}</time> · &lt;1m elapsed`)
  })
})

describe('Thread mid-turn thinking-bubble preservation and paused run steps (t1712)', () => {
  it('preserves thinking steps after an agent message, assigns evicted count to the first chunk, and shows Continuing…', () => {
    const now = 1_700_000_020_000
    const html = renderToStaticMarkup(
      <Thread
        messages={[
          msg({ id: 1, role: 'agent', text: 'Delegated work', ts: now - 30_000 }),
          msg({ id: 2, role: 'human', text: 'Keep existing behavior', ts: now - 5_000, deliveredAt: now - 4_000 })
        ]}
        runs={[run('r1', now - 25_000, 'Delegated prompt')]}
        activity={[
          { text: 'Step A', ts: now - 20_000, afterMessageId: 1 },
          { text: 'Step B', ts: now - 15_000, afterMessageId: 1 }
        ]}
        activityCount={42}
        live={true}
        landing={false}
        now={now}
        working={true}
      />
    )

    const chunkIdx = html.indexOf('42 steps')
    const stepAIdx = html.indexOf('Step A')
    const humanIdx = html.indexOf('Keep existing behavior')
    const continuingIdx = html.indexOf('Continuing…')

    expect(chunkIdx).toBeGreaterThan(-1)
    expect(stepAIdx).toBeGreaterThan(chunkIdx)
    expect(humanIdx).toBeGreaterThan(stepAIdx)
    expect(continuingIdx).toBeGreaterThan(humanIdx)
    expect(html.indexOf(`Last activity <time dateTime="${new Date(now - 15_000).toISOString()}"`)).toBeGreaterThan(continuingIdx)
    expect(html).not.toContain('Thinking…')
  })

  it('attaches evicted steps to the first chunk without double-counting on the live tail', () => {
    const now = 1_700_000_020_000
    const html = renderToStaticMarkup(
      <Thread
        messages={[
          msg({ id: 1, role: 'system', text: 'Resumed run', ts: now - 30_000 }),
          msg({ id: 2, role: 'human', text: 'Add test coverage', ts: now - 10_000, deliveredAt: now - 9_000 })
        ]}
        runs={[run('r1', now - 25_000, 'Resumed prompt')]}
        activity={[
          { text: 'Before A', ts: now - 20_000, afterMessageId: 1 },
          { text: 'Before B', ts: now - 15_000, afterMessageId: 1 },
          { text: 'After C', ts: now - 5_000, afterMessageId: 2 }
        ]}
        activityCount={10}
        live={true}
        landing={false}
        now={now}
        working={true}
      />
    )

    // Total buffered = 3, evicted = 10 - 3 = 7 => first chunk shows 2 + 7 = 9 steps, live tail shows 1 step.
    expect(html).toContain('<span>9 steps</span>')
    expect(html).toContain('<span>Agent is working in 1 step…</span>')
  })

  it('attaches a paused run activity disclosure onto the paused-for-reply system message', () => {
    const pausedRun: Run = {
      ...run('r-paused', 100, 'Original prompt', 200),
      outcome: 'terminated',
      note: 'Stopped to deliver a new reply',
      activity: [
        { text: '[Tool: read_file]', ts: 120 },
        { text: '[run: cargo test]', ts: 150 }
      ]
    }
    const html = renderToStaticMarkup(
      <Thread
        messages={[
          msg({ id: 1, role: 'human', text: 'Original prompt', ts: 100, deliveredAt: 101 }),
          msg({
            id: 2,
            role: 'system',
            text: 'Paused current turn to deliver your reply — resuming the same conversation',
            runId: 'r-paused',
            ts: 200
          }),
          msg({ id: 3, role: 'human', text: 'Also check edge case', ts: 199, deliveredAt: 210 })
        ]}
        runs={[pausedRun]}
        activity={[]}
        live={false}
        landing={false}
        working={false}
      />
    )

    expect(html).toContain('Paused current turn to deliver your reply')
    expect(html).toContain('<span>2 steps</span>')
    // Completed-run step lists mount lazily when the disclosure is expanded (t1863).
    expect(html).toContain('class="msg-chip-disclosure"')
    expect(html).not.toContain('[Tool: read_file]')
    expect(html).not.toContain('[run: cargo test]')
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

describe('Thread full live activity history and omission notice (t1721)', () => {
  it('renders more than 40 live steps in full with no omission notice when all steps are buffered', () => {
    const now = 1_700_000_100_000
    const activity = Array.from({ length: 65 }, (_, i) => ({
      text: `Live step ${i + 1}`,
      ts: now - (65 - i) * 1000,
      afterMessageId: 1
    }))
    const html = renderToStaticMarkup(
      <Thread
        messages={[msg({ id: 1, role: 'human', text: 'Long run', ts: now - 70_000, deliveredAt: now - 69_000 })]}
        runs={[run('r1', now - 69_000, 'Long run prompt')]}
        activity={activity}
        activityCount={65}
        live={true}
        landing={false}
        now={now}
        working={true}
      />
    )

    expect(html).toContain('Agent is working in 65 steps…')
    expect(html).toContain('Live step 1')
    expect(html).toContain('Live step 65')
    expect(html).not.toContain('omitted')
  })

  it('shows an honest omission notice when activityCount exceeds the buffered tail', () => {
    const now = 1_700_000_100_000
    const activity = [
      { text: 'Recent step A', ts: now - 2_000, afterMessageId: 1 },
      { text: 'Recent step B', ts: now - 1_000, afterMessageId: 1 }
    ]
    const html = renderToStaticMarkup(
      <Thread
        messages={[msg({ id: 1, role: 'human', text: 'Marathon run', ts: now - 70_000, deliveredAt: now - 69_000 })]}
        runs={[run('r1', now - 69_000, 'Marathon prompt')]}
        activity={activity}
        activityCount={45}
        live={true}
        landing={false}
        now={now}
        working={true}
      />
    )

    expect(html).toContain('Agent is working in 45 steps…')
    expect(html).toContain('… 43 earlier steps omitted (showing latest 2)')
    expect(html).toContain('Recent step A')
    expect(html).toContain('Recent step B')
  })

  it('does not count pre-system/agent activity skipped by buildThreadItems as evicted steps', () => {
    const now = 1_700_000_100_000
    const html = renderToStaticMarkup(
      <Thread
        messages={[
          msg({ id: 1, role: 'human', text: 'Start', ts: now - 30_000, deliveredAt: now - 29_000 }),
          msg({ id: 2, role: 'system', text: 'Turn checkpoint', ts: now - 15_000 })
        ]}
        runs={[run('r1', now - 29_000, 'Start prompt')]}
        activity={[
          { text: 'Before checkpoint 1', ts: now - 25_000, afterMessageId: 1 },
          { text: 'Before checkpoint 2', ts: now - 20_000, afterMessageId: 1 },
          { text: 'After checkpoint 1', ts: now - 5_000, afterMessageId: 2 }
        ]}
        activityCount={3}
        live={true}
        landing={false}
        now={now}
        working={true}
      />
    )

    expect(html).toContain('Agent is working in 1 step…')
    expect(html).toContain('After checkpoint 1')
    expect(html).not.toContain('omitted')
  })
})

describe('Thread epoch and middle-turn folding (t1863)', () => {
  it('folds earlier epochs behind click-to-expand bars while keeping opening prompt and latest turns visible', () => {
    const messages: TaskMessage[] = [
      msg({ id: 1, role: 'human', text: 'Opening objective prompt', ts: 1000 }),
      ...Array.from({ length: 16 }, (_, i) =>
        msg({ id: i + 2, role: i % 2 === 0 ? 'agent' : 'human', text: `Early ep1 msg ${i + 2}`, ts: 1000 + (i + 1) * 1000 })
      ),
      msg({
        id: 18,
        role: 'system',
        event: 'epoch.rolled_over',
        text: 'Epoch 2 started — rolled over at 500k tokens',
        detail: '## Epoch 2 Brief\nShould not mount while folded',
        ts: 20_000
      }),
      ...Array.from({ length: 20 }, (_, i) =>
        msg({ id: i + 19, role: i % 2 === 0 ? 'agent' : 'human', text: `Mid ep2 msg ${i + 19}`, ts: 21_000 + i * 1000 })
      ),
      msg({
        id: 39,
        role: 'system',
        event: 'epoch.rolled_over',
        text: 'Epoch 3 started — rolled over at 500k tokens',
        detail: '## Epoch 3 Brief\nLazy body',
        ts: 45_000
      }),
      ...Array.from({ length: 8 }, (_, i) =>
        msg({ id: i + 40, role: i % 2 === 0 ? 'agent' : 'human', text: `Recent ep3 msg ${i + 40}`, ts: 46_000 + i * 1000 })
      )
    ]

    const html = renderToStaticMarkup(
      <Thread
        messages={messages}
        runs={[]}
        activity={[]}
        live={false}
        landing={false}
        working={false}
      />
    )

    expect(html).toContain('Opening objective prompt')
    expect(html).toContain('class="thread-fold"')
    expect(html).toContain('Epoch 1 · 16 messages')
    expect(html).toContain('Epoch 2 · 6 earlier messages')
    expect(html).toContain('Recent ep3 msg 47')
    expect(html).not.toContain('Early ep1 msg 5')
    expect(html).not.toContain('Should not mount while folded')
    expect(html).not.toContain('Lazy body')
  })
})
