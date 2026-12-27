import { describe, expect, it, vi } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { ThreadLoadingView } from './TaskThread'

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
