import { createElement } from 'react'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { TASK_TYPE_LABELS, type PullRequestDelivery, type Task, type TaskTypeKey } from '@shared/tasks'
import { OPENS_ASCENDING, prBannerHeading, prLabelFrom, qualityWho, TaskTitleContent } from './Tasks.js'

/**
 * The Quality cell's tooltip names who produced the number. ⚠️ Before t359 a task rated only by
 * the operator showed `—` in the column at all; now that the rating is in the mean, the tooltip must
 * not credit it to "another agent".
 */
describe('qualityWho', () => {
  it('names the operator when the only grade is theirs', () => {
    expect(qualityWho({ qualityReviewCount: 1, qualityManualCount: 1, qualityReviewer: null })).toBe('Your rating')
  })

  it('names the peer adapter for a single peer review', () => {
    expect(qualityWho({ qualityReviewCount: 1, qualityManualCount: 0, qualityReviewer: 'openai-compatible' })).toBe(
      'Scored by openai-compatible'
    )
    expect(qualityWho({ qualityReviewCount: 1, qualityManualCount: 0, qualityReviewer: null })).toBe(
      'Scored by another agent'
    )
  })

  it('says how the average splits when the rating is one of several grades', () => {
    expect(qualityWho({ qualityReviewCount: 2, qualityManualCount: 1, qualityReviewer: 'openai-compatible' })).toBe(
      'Average of 2 grades (1 peer review and your rating)'
    )
    expect(qualityWho({ qualityReviewCount: 3, qualityManualCount: 1, qualityReviewer: 'openai-compatible' })).toBe(
      'Average of 3 grades (2 peer reviews and your rating)'
    )
    expect(qualityWho({ qualityReviewCount: 2, qualityManualCount: 0, qualityReviewer: 'openai-compatible' })).toBe(
      'Average of 2 grades'
    )
  })
})

describe('prBannerHeading', () => {
  it('formats single and multiple pending pull request headings', () => {
    expect(prBannerHeading(1)).toBe('Pending pull request')
    expect(prBannerHeading(2)).toBe('2 pending pull requests')
    expect(prBannerHeading(5)).toBe('5 pending pull requests')
  })
})

describe('prLabelFrom', () => {
  it('extracts PR number from GitHub pull request URLs', () => {
    expect(prLabelFrom('https://github.com/shyoo/awardtracker/pull/375')).toBe('PR #375')
    expect(prLabelFrom('https://github.com/owner/repo/pull/1')).toBe('PR #1')
  })

  it('falls back to PR when URL does not contain pull number', () => {
    expect(prLabelFrom('https://github.com/owner/repo')).toBe('PR')
  })
})

describe('OPENS_ASCENDING', () => {
  it('opens status descending while name columns open ascending', () => {
    expect(OPENS_ASCENDING.has('status')).toBe(false)
    expect(OPENS_ASCENDING.has('title')).toBe(true)
    expect(OPENS_ASCENDING.has('kind')).toBe(true)
    expect(OPENS_ASCENDING.has('from')).toBe(true)
    expect(OPENS_ASCENDING.has('worker')).toBe(true)
  })
})

describe('TaskTitleContent', () => {
  const kinds: Array<{ kind: Task['kind']; key: TaskTypeKey }> = [
    { kind: 'work', key: 'single' },
    { kind: 'plan', key: 'plan-split' },
    { kind: 'conversation', key: 'conversation' },
    { kind: 'debate', key: 'debate' }
  ]

  it('renders a distinct TaskTypeIcon before .tbl-strong for every task type', () => {
    const svgs: string[] = []
    for (const { kind, key } of kinds) {
      const html = renderToStaticMarkup(
        createElement(TaskTitleContent, {
          task: { kind, title: 'Example task', titleSummary: null, lineageDepth: 0 }
        })
      )
      const svgMatch = html.match(/<svg[^>]*class="task-type-icon"[^>]*>.*?<\/svg>/)
      expect(svgMatch, html).not.toBeNull()
      const svg = svgMatch![0]
      const escapedLabel = TASK_TYPE_LABELS[key].replace(/&/g, '&amp;')
      expect(svg).toContain(`data-type="${key}"`)
      expect(svg).toContain(`aria-label="${escapedLabel}"`)
      expect(svg).toContain(`<title>${escapedLabel}</title>`)
      const svgIdx = html.indexOf(svg)
      const strongIdx = html.indexOf('<span class="tbl-strong">')
      expect(svgIdx).toBeGreaterThan(-1)
      expect(strongIdx).toBeGreaterThan(svgIdx + svg.length - 1)
      svgs.push(svg)
    }
    expect(new Set(svgs).size).toBe(4)
  })

  it('keeps subtask marker and title text inside .tbl-strong after the pictogram', () => {
    const html = renderToStaticMarkup(
      createElement(TaskTitleContent, {
        task: { kind: 'work', title: 'Child task', titleSummary: null, lineageDepth: 1 }
      })
    )
    const iconIdx = html.indexOf('class="task-type-icon"')
    const strongIdx = html.indexOf('<span class="tbl-strong">')
    const subtaskIdx = html.indexOf('class="tbl-subtask"')
    expect(iconIdx).toBeGreaterThan(-1)
    expect(strongIdx).toBeGreaterThan(iconIdx)
    expect(subtaskIdx).toBeGreaterThan(strongIdx)
    expect(html).toContain('➥')
    expect(html).toContain('Child task')
  })

  it('renders the pending PR pill after .tbl-strong', () => {
    const taskPr: PullRequestDelivery = {
      id: 'pr-1',
      projectId: 'proj-1',
      taskId: 'task-1',
      url: 'https://github.com/owner/repo/pull/42',
      branch: 'warmstart/t42-test',
      target: 'main',
      headSha: 'abc123',
      state: 'open',
      mergeSha: null,
      observedAt: 1,
      observationError: null,
      reconciledAt: null,
      retireBlocked: null
    }
    const html = renderToStaticMarkup(
      createElement(TaskTitleContent, {
        task: { kind: 'conversation', title: 'PR task', titleSummary: null, lineageDepth: 0 },
        taskPr
      })
    )
    const strongEnd = html.indexOf('</span>')
    const pillIdx = html.indexOf('class="task-pr-pill"')
    expect(strongEnd).toBeGreaterThan(-1)
    expect(pillIdx).toBeGreaterThan(strongEnd)
    expect(html).toContain('PR #42 ↗')
  })

  it('is rendered inside Tasks.tsx title cells', () => {
    const source = readFileSync(
      fileURLToPath(new URL('./Tasks.tsx', import.meta.url)),
      'utf8'
    )
    expect(source).toContain("{shown.has('title') && <td className=\"tbl-title-cell\">")
    expect(source).toContain('<TaskTitleContent task={task} taskPr={taskPr} />')
  })

  it('wires Updated column to taskUpdatedAt(task, liveLines) (t1711)', () => {
    const source = readFileSync(
      fileURLToPath(new URL('./Tasks.tsx', import.meta.url)),
      'utf8'
    )
    expect(source).toContain('const updatedAt = taskUpdatedAt(task, liveLines)')
    expect(source).toContain('title={new Date(updatedAt).toLocaleString()}')
    expect(source).toContain('<Stamp ts={updatedAt} />')
  })
})

