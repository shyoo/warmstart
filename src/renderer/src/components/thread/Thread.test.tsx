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
