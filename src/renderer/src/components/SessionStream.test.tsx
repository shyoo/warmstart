import { describe, expect, it } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import type { DaemonEvent, SessionStreamLine } from '@shared/protocol'
import { SessionStream, StreamRow, applySessionStreamEvent } from './SessionStream'

const makeLine = (over: Partial<SessionStreamLine> = {}): SessionStreamLine => ({
  seq: 1,
  ts: 1_700_000_000_000,
  kind: 'text',
  text: 'hello world',
  ...over
})

describe('SessionStream', () => {
  it('renders empty states for live and ended sessions', () => {
    const liveHtml = renderToStaticMarkup(<SessionStream sessionId="s-1" live />)
    expect(liveHtml).toContain('Nothing said yet.')
    expect(liveHtml).toContain('Working…')

    const endedHtml = renderToStaticMarkup(<SessionStream sessionId="s-1" live={false} />)
    expect(endedHtml).toContain('This session published nothing that is still held in memory.')
    expect(endedHtml).not.toContain('Working…')
  })

  it('ignores the t1741 malformed session.stream payload missing line and accepts valid lines', () => {
    const crashPayload = {
      type: 'session.stream',
      sessionId: 's-1',
      event: { kind: 'assistant_text', text: 'hi' }
    } as unknown as DaemonEvent

    const initial: SessionStreamLine[] = []
    const afterCrash = applySessionStreamEvent(initial, crashPayload, 's-1')
    expect(afterCrash).toBe(initial)
    expect(afterCrash).toEqual([])

    // Also ignores valid events for other sessions.
    const otherSessionEvent: DaemonEvent = {
      type: 'session.stream',
      sessionId: 's-other',
      line: makeLine({ seq: 2, kind: 'tool', text: '[run: ls]' })
    }
    expect(applySessionStreamEvent(afterCrash, otherSessionEvent, 's-1')).toBe(afterCrash)

    // Accepts valid event for this session and renders cleanly via StreamRow.
    const validEvent: DaemonEvent = {
      type: 'session.stream',
      sessionId: 's-1',
      line: makeLine({ seq: 3, kind: 'tool', text: '[run: cargo test]', detail: 'cargo test', tone: 'dim' })
    }
    const afterValid = applySessionStreamEvent(afterCrash, validEvent, 's-1')
    expect(afterValid).toHaveLength(1)
    expect(afterValid[0]?.seq).toBe(3)

    const html = renderToStaticMarkup(
      <StreamRow line={afterValid[0]!} open={false} toggle={() => undefined} />
    )
    expect(html).toContain('[run: cargo test]')
    expect(html).toContain('aria-expanded="false"')
  })

  it('renders every stream line kind and tone, collapsed and expanded, and escapes untrusted HTML', () => {
    const cases: Array<{ line: SessionStreamLine; open: boolean; expectParts: string[]; forbidParts?: string[] }> = [
      {
        line: makeLine({ kind: 'text', text: '<script>alert(1)</script>' }),
        open: false,
        expectParts: ['sstream-row--text', '&lt;script&gt;alert(1)&lt;/script&gt;'],
        forbidParts: ['<script>']
      },
      {
        line: makeLine({ kind: 'thinking', text: 'Thinking', tone: 'dim', thinkingTokens: 1500 }),
        open: false,
        expectParts: ['sstream-row--thinking', 'sstream-row--dim', 'Thinking', '~1.5k tokens']
      },
      {
        line: makeLine({ kind: 'thinking', text: 'Thinking', tone: 'dim' }),
        open: false,
        expectParts: ['sstream-row--thinking', 'Thinking'],
        forbidParts: ['sstream-count']
      },
      {
        line: makeLine({
          kind: 'tool',
          text: '[run: echo hi]',
          detail: '<img src=x onerror=alert(1)>',
          tone: 'dim'
        }),
        open: true,
        expectParts: [
          'sstream-row--tool',
          'sstream-row--open',
          'aria-expanded="true"',
          'sstream-detail',
          '&lt;img src=x onerror=alert(1)&gt;'
        ],
        forbidParts: ['<img ']
      },
      {
        line: makeLine({ kind: 'tool', text: '[Tool: Read]', detail: '   ', tone: 'dim' }),
        open: false,
        expectParts: ['sstream-row--tool', '[Tool: Read]'],
        forbidParts: ['sstream-open']
      },
      {
        line: makeLine({
          kind: 'rate_limit',
          text: 'Rate limit: allowed_warning',
          detail: '5h 82%',
          tone: 'warn'
        }),
        open: false,
        expectParts: ['sstream-row--rate_limit', 'sstream-row--warn', 'Rate limit: allowed_warning']
      },
      {
        line: makeLine({ kind: 'result', text: 'Turn failed', detail: 'error', tone: 'error' }),
        open: true,
        expectParts: ['sstream-row--result', 'sstream-row--error', 'Turn failed', 'error']
      },
      {
        line: makeLine({ kind: 'note', text: 'claude-opus-5-5 · auto', tone: 'dim' }),
        open: false,
        expectParts: ['sstream-row--note', 'claude-opus-5-5 · auto']
      }
    ]

    for (const c of cases) {
      const html = renderToStaticMarkup(
        <StreamRow line={c.line} open={c.open} toggle={() => undefined} />
      )
      for (const part of c.expectParts) expect(html).toContain(part)
      for (const bad of c.forbidParts ?? []) expect(html).not.toContain(bad)
    }
  })
})
