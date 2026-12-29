import { describe, expect, it } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import type { RpcResult } from '@shared/protocol'
import type { Task } from '@shared/tasks'
import { DebateBoard, DebateBoardView } from './DebateBoard'

function debateTask(over: Partial<Task> = {}): Task {
  return {
    id: 'deb-1',
    seq: 42,
    kind: 'debate',
    status: 'awaiting_human',
    title: 'Choose storage layout',
    updatedAt: 1000,
    debate: {
      seats: [
        { workerId: 'w1', model: 'claude-sonnet-5' },
        { workerId: 'w2', model: 'gpt-5.6-terra' }
      ],
      rounds: 3,
      exchange: 'full',
      round: 1,
      verdict: null
    },
    ...over
  } as Task
}

const sampleBoard: NonNullable<RpcResult<'task.debateState'>> = {
  debate: {
    seats: [
      { workerId: 'w1', model: 'claude-sonnet-5' },
      { workerId: 'w2', model: 'gpt-5.6-terra' }
    ],
    rounds: 3,
    exchange: 'full',
    round: 1,
    verdict: 'discuss'
  },
  seats: [
    {
      taskId: 'seat-1',
      seq: 43,
      status: 'completed',
      workerId: 'w1',
      adapterId: 'claude-code',
      model: 'claude-sonnet-5',
      rounds: [
        {
          round: 1,
          text: 'Use WAL. <script>alert(1)</script> [bad](javascript:alert(1)) [ok](https://example.com)',
          confidence: 'High (0.9)',
          citations: [
            { path: 'src/valid.ts', exists: true },
            { path: 'src/missing.ts', exists: false }
          ]
        }
      ]
    },
    {
      taskId: 'seat-2',
      seq: 44,
      status: 'running',
      workerId: 'w2',
      adapterId: 'openai-compatible',
      model: 'gpt-5.6-terra',
      rounds: []
    }
  ],
  organizer: [{ round: 1, text: 'Organizer summary for round 1.' }]
}

describe('DebateBoard', () => {
  it('returns null when task carries no debate state', () => {
    const html = renderToStaticMarkup(<DebateBoard task={debateTask({ debate: null })} />)
    expect(html).toBe('')
  })

  it('stays mounted after discuss verdict converts task.kind to conversation', () => {
    const html = renderToStaticMarkup(
      <DebateBoardView task={debateTask({ kind: 'conversation' })} board={sampleBoard} />
    )
    expect(html).toContain('2 seats')
    expect(html).toContain('round 1 of at most 3')
    expect(html).toContain('verbatim exchange')
    expect(html).toContain('Verdict: Ask follow-up questions')
    expect(html).toContain('Organizer summary for round 1.')
    expect(html).toContain('Still running.')
  })

  it('reports only unresolved citations and omits resolved paths', () => {
    const html = renderToStaticMarkup(<DebateBoardView task={debateTask()} board={sampleBoard} />)
    expect(html).toContain('Cites 1 path that does not resolve in this repository: src/missing.ts.')
    expect(html).not.toContain('src/valid.ts')
    expect(html).toContain('High (0.9)')
  })

  it('treats seat output as untrusted text without raw HTML or javascript links', () => {
    const html = renderToStaticMarkup(<DebateBoardView task={debateTask()} board={sampleBoard} />)
    expect(html).not.toContain('<script>')
    expect(html).not.toContain('href="javascript:')
    expect(html).toContain('href="https://example.com"')
  })
})
