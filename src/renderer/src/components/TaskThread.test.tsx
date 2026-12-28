import { describe, expect, it, vi } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { Thread, ThreadLoadingView } from './TaskThread'

describe('TaskThread loading and error recovery (t1686)', () => {
  it('shows Loading… when no load error is present', () => {
    const html = renderToStaticMarkup(
      <ThreadLoadingView back={<button>← Tasks</button>} error={null} onRetry={() => {}} />
    )
    expect(html).toContain('Loading…')
    expect(html).not.toContain('Retry')
  })

  it('shows the failure message and a Retry button when task.get rejects', () => {
    const onRetry = vi.fn()
    const html = renderToStaticMarkup(
      <ThreadLoadingView
        back={<button>← Tasks</button>}
        error="daemon request timed out"
        onRetry={onRetry}
      />
    )
    expect(html).toContain('Could not load this task.')
    expect(html).toContain('daemon request timed out')
    expect(html).toContain('Retry')
    expect(html).not.toContain('Loading…')
  })

  it('catches task.get errors per active task and wires Retry to store.refresh without unhandled rejections', () => {
    const source = readFileSync(
      fileURLToPath(new URL('./TaskThread.tsx', import.meta.url)),
      'utf8'
    )
    expect(source).toContain('setLoadError({ taskId: id, message: errorMessage(err) })')
    expect(source).toContain('throw err')
    expect(source).toContain('store.refresh().catch(() => {})')
    expect(source).toContain('error={loadError?.taskId === taskId ? loadError.message : null}')
    expect(source).toContain('onRetry={() => {')
    expect(source).toContain('void refresh()')
  })
})

describe('Thread epoch.rolled_over divider (t1728)', () => {
  it('renders an epoch separator banner with expandable Markdown brief and escapes raw HTML', () => {
    const html = renderToStaticMarkup(
      <Thread
        messages={[
          {
            id: 42,
            taskId: 't1',
            role: 'system',
            event: 'epoch.rolled_over',
            text: 'Epoch 2 started — rolled over at 512k tokens (threshold 500k, agent brief)',
            detail: '## Next steps\n- Check **t12**\n<script>alert(1)</script>',
            runId: null,
            ts: 1_700_000_000_000,
            deliveredAt: 1_700_000_000_000,
            queued: false,
            attachments: []
          }
        ]}
        runs={[]}
        activity={[]}
        live={false}
        landing={false}
        working={false}
      />
    )
    expect(html).toContain('epoch-divider')
    expect(html).toContain('role="separator"')
    expect(html).toContain('Epoch 2 started')
    expect(html).toContain('Epoch brief')
    expect(html).toContain('<strong>t12</strong>')
    expect(html).not.toContain('<script>')
  })
})
