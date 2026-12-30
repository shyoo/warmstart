import { describe, expect, it, vi } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import type { Task } from '@shared/tasks'
import { ChildrenFact, CommitsBox, EpochBriefBody, summarizeChildStatuses, Thread, ThreadLoadingView } from './TaskThread'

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
    // Closed epoch brief body is lazily mounted only once expanded (t1863).
    expect(html).not.toContain('<strong>t12</strong>')
    const briefHtml = renderToStaticMarkup(
      <EpochBriefBody detail={'## Next steps\n- Check **t12**\n<script>alert(1)</script>'} />
    )
    expect(briefHtml).toContain('<strong>t12</strong>')
    expect(briefHtml).not.toContain('<script>')
  })

  it('renders full multi-section daemon brief with blockquotes, code fences, and trailing snapshot', () => {
    const detail = [
      'Rolled over from Epoch 1 at ~231k (trigger: `vendor_compact`). Context was rebuilt cleanly from task records and workspace state.',
      'Read these orientation files first if relevant: `AGENTS.md`, `HANDOFF.md`, `README.md`.',
      '## Task Objective',
      'Audit all 2026 state return forms and prepare ready ones.',
      '## Workspace & Run State',
      '- Branch: `warmstart/t1754-state-forms` (target `main`)',
      '- Unlanded commits on branch:',
      '  - `abc12345` feat: intake AZ and GA',
      '- Modified files (1): `src/va.rs`',
      '- Untracked files (1): `notes/nm.md`',
      '## Prior Thread Context',
      '_(1 earlier thread message(s) omitted)_',
      '**[agent]**',
      '> First line of agent reply.',
      '> ```rust',
      '> let ok = true;',
      '> ```',
      '## Live Orchestration Snapshot (daemon-verified)',
      '### Children & Delegations',
      '- t1755 [running] Finish GA validation'
    ].join('\n\n')
    const html = renderToStaticMarkup(
      <Thread
        messages={[
          {
            id: 43,
            taskId: 't1754',
            role: 'system',
            event: 'epoch.rolled_over',
            text: 'Epoch 2 started — rolled over after vendor auto-compact (was 231k) (daemon snapshot)',
            detail,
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
    expect(html).toContain('Epoch 2 started')
    expect(html).toContain('Epoch brief')
    const briefHtml = renderToStaticMarkup(<EpochBriefBody detail={detail} />)
    expect(briefHtml).toContain('Task Objective')
    expect(briefHtml).toContain('Workspace &amp; Run State')
    expect(briefHtml).toContain('warmstart/t1754-state-forms')
    expect(briefHtml).toContain('abc12345')
    expect(briefHtml).toContain('src/va.rs')
    expect(briefHtml).toContain('notes/nm.md')
    expect(briefHtml).toContain('Prior Thread Context')
    expect(briefHtml).toContain('md-quote')
    expect(briefHtml).toContain('Live Orchestration Snapshot (daemon-verified)')
    expect(briefHtml).toContain('t1755 [running] Finish GA validation')
  })
})

describe('TaskThread composer Complete action (t1796)', () => {
  it('uses COMPLETABLE for the Complete button while keeping Resume scoped to paused_user or failed', () => {
    const source = readFileSync(
      fileURLToPath(new URL('./TaskThread.tsx', import.meta.url)),
      'utf8'
    )
    expect(source).toContain('const completable = COMPLETABLE.has(task.status)')
    expect(source).toContain('{completable && (')
    expect(source).toContain('const resuming = (stoppedByYou || isFailed) && !hasBody && !reassigning')
  })
})

describe('TaskThread right-pane collapsible children and commits (t1868)', () => {
  const child = (id: string, seq: number, status: Task['status'], title = `Child ${seq}`): Task =>
    ({
      id,
      seq,
      title,
      status,
      holdReason: null,
      gradingWorkerId: null,
      landing: false,
      idleSince: undefined
    }) as unknown as Task

  it('summarizes child statuses in priority order and folds ChildrenFact by default', () => {
    const tasks = [
      child('c1', 1, 'completed'),
      child('c2', 2, 'running'),
      child('c3', 3, 'failed'),
      child('c4', 4, 'completed')
    ]
    expect(summarizeChildStatuses(tasks)).toBe('1 failed, 1 running, 2 completed')

    const html = renderToStaticMarkup(<ChildrenFact tasks={tasks} />)
    expect(html).toContain('<details class="fact-children-disclosure">')
    expect(html).not.toMatch(/<details[^>]*\bopen\b/)
    expect(html).toContain('<summary class="fact-children-summary"')
    expect(html).toContain('<span class="fact-children-caret" aria-hidden="true">▶</span>')
    expect(html).toContain('4 tasks')
    expect(html).toContain('1 failed, 1 running, 2 completed')
    expect(html).toContain('t1')
  })

  it('uses singular task wording for one child', () => {
    const html = renderToStaticMarkup(<ChildrenFact tasks={[child('c1', 1, 'completed')]} />)
    expect(html).toContain('1 task')
    expect(html).toContain('1 completed')
  })

  it('folds CommitsBox by default and defers mounting commit rows until opened', () => {
    const html = renderToStaticMarkup(
      <CommitsBox
        taskId="t1"
        commits={[
          {
            sha: 'abc12345def67890',
            subject: 'feat: add folding',
            target: 'main',
            authoredAt: 1_700_000_000_000,
            recordedAt: 1_700_000_005_000,
            source: 'landing'
          },
          {
            sha: 'fedcba9876543210',
            subject: 'fix: caret alignment',
            target: 'main',
            authoredAt: 1_700_000_060_000,
            recordedAt: 1_700_000_065_000,
            source: 'landing'
          }
        ]}
      />
    )
    expect(html).toContain('<details class="detail-side-box side-commits-disclosure">')
    expect(html).not.toMatch(/<details[^>]*\bopen\b/)
    expect(html).toContain('<summary class="side-label side-commits-summary"')
    expect(html).toContain('<span class="side-commits-caret" aria-hidden="true">▶</span>')
    expect(html).toContain('commits in this task')
    expect(html).toContain('<span class="side-commits-count">(2)</span>')
    expect(html).not.toContain('abc12345')
    expect(html).not.toContain('feat: add folding')
  })

  it('hides native disclosure markers and rotates carets for children and commits disclosures', () => {
    const css = readFileSync(fileURLToPath(new URL('../styles/app.css', import.meta.url)), 'utf8')
    expect(css).toMatch(/\.fact-children-summary\s*\{[\s\S]*list-style:\s*none;/)
    expect(css).toMatch(/\.fact-children-summary::-webkit-details-marker\s*\{\s*display:\s*none;\s*\}/)
    expect(css).toMatch(
      /\.fact-children-disclosure\[open\]\s*>\s*\.fact-children-summary\s+\.fact-children-caret\s*\{\s*transform:\s*rotate\(90deg\);\s*\}/
    )
    expect(css).toMatch(/\.side-commits-summary\s*\{[\s\S]*list-style:\s*none;/)
    expect(css).toMatch(/\.side-commits-summary::-webkit-details-marker\s*\{\s*display:\s*none;\s*\}/)
    expect(css).toMatch(
      /\.side-commits-disclosure\[open\]\s*>\s*\.side-commits-summary\s+\.side-commits-caret\s*\{\s*transform:\s*rotate\(90deg\);\s*\}/
    )
  })
})
