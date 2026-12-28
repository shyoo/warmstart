import { describe, expect, it, vi } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import type { Task } from '@shared/tasks'
import { parseScratch } from '../lib/scratchpad'
import { ScratchCard, type CardActions } from './Scratchpad'

function noopActions(overrides: Partial<CardActions> = {}): CardActions {
  return {
    transfer: async () => {},
    edit: () => {},
    settle: () => {},
    caret: () => {},
    move: () => {},
    moveOnto: () => {},
    insertBelow: () => {},
    split: () => {},
    merge: () => {},
    tag: () => {},
    remove: () => {},
    copy: () => {},
    file: () => {},
    send: async () => {},
    openTask: () => {},
    ...overrides
  }
}

function renderCard(body: string, opts: { preview?: boolean; tasks?: Task[] } = {}): string {
  const doc = parseScratch(body)
  const item = doc.items[0]!
  return renderToStaticMarkup(
    <ScratchCard
      item={item}
      last
      above={undefined}
      below={undefined}
      preview={opts.preview ?? false}
      fading={false}
      autoFocus={false}
      tasks={opts.tasks ?? []}
      targets={[]}
      moveProjects={[]}
      actions={noopActions()}
    />
  )
}

function actionLabels(html: string): string[] {
  const actionsStart = html.indexOf('class="scratch-card-actions"')
  expect(actionsStart).toBeGreaterThan(-1)
  const section = html.slice(actionsStart)
  return [...section.matchAll(/<button\b[^>]*>([\s\S]*?)<\/button>/g)].map((m) =>
    m[1]!.replace(/<[^>]+>/g, '').trim()
  )
}

function completeButtonTag(html: string): string {
  return html.match(/<button\b[^>]*>Complete<\/button>/)?.[0] ?? ''
}

describe('ScratchCard header actions', () => {
  it('places an enabled Complete button immediately before File as task… and omits Preview', () => {
    const html = renderCard('* New\n\nShip **tests**.')
    const labels = actionLabels(html)
    const completeAt = labels.indexOf('Complete')
    const fileAt = labels.indexOf('File as task…')

    expect(completeAt).toBeGreaterThanOrEqual(0)
    expect(fileAt).toBe(completeAt + 1)
    expect(labels).not.toContain('Preview')
    expect(labels).not.toContain('Edit')

    const btn = completeButtonTag(html)
    expect(btn).toBeTruthy()
    expect(btn).not.toContain('disabled')
    expect(html).not.toContain('New ▾')
    expect(html).not.toContain('Prompt status')
    expect(html).not.toContain('scratch-status')
    expect(html).not.toContain('scratch-tag')
  })

  it('enables Complete for untagged prompts too', () => {
    const html = renderCard('Untagged legacy prompt')
    const btn = completeButtonTag(html)
    expect(btn).toBeTruthy()
    expect(btn).not.toContain('disabled')
    expect(html).not.toContain('No status')
    expect(html).not.toContain('Prompt status')
    expect(html).not.toContain('scratch-status')
    expect(html).not.toContain('scratch-tag')
  })

  it('disables Complete on cards already marked Completed, Filed, or Sent', () => {
    for (const [body, expectedTag] of [
      ['* Completed\n\nAlready done.', '<span class="scratch-tag scratch-tag--done">Completed</span>'],
      ['* Filed t42\n\nAlready filed.', '<span class="scratch-tag scratch-tag--filed" title="Not a task in this project">Filed t42</span>'],
      ['* Sent t99\n\nAlready sent.', '<span class="scratch-tag scratch-tag--sent" title="Not a task in this project">Sent t99</span>']
    ] as const) {
      const html = renderCard(body)
      const btn = completeButtonTag(html)
      expect(btn).toBeTruthy()
      expect(btn).toContain('disabled=""')
      expect(html).not.toContain('Completed ▾')
      expect(html).not.toContain('Prompt status')
      expect(html).not.toContain('scratch-status')
      expect(html).toContain(expectedTag)
    }

    const linkedTask = {
      id: 'task-42',
      seq: 42,
      title: 'Linked task'
    } as Task
    const linkedHtml = renderCard('* Filed t42\n\nAlready filed.', { tasks: [linkedTask] })
    expect(linkedHtml).toMatch(/<button[^>]*class="scratch-tag scratch-tag--filed"[^>]*>Filed t42<\/button>/)
  })

  it('still draws markdown preview without adding a card-level Edit/Preview button when global preview is active', () => {
    const html = renderCard('* New\n\nHello **world**', { preview: true })
    expect(html).toContain('class="scratch-card-preview"')
    expect(html).toContain('<strong>world</strong>')
    expect(actionLabels(html)).not.toContain('Edit')
    expect(actionLabels(html)).not.toContain('Preview')
    expect(actionLabels(html)).toContain('Complete')
  })

  it('still keeps vi usable when invoking action callbacks directly', () => {
    const tag = vi.fn()
    const actions = noopActions({ tag })
    actions.tag(7, { kind: 'done' })
    expect(tag).toHaveBeenCalledWith(7, { kind: 'done' })
  })
})
