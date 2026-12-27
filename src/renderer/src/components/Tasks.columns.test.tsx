import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it } from 'vitest'
import { Tasks } from './Tasks'

const TASKS_TSX_PATH = fileURLToPath(new URL('./Tasks.tsx', import.meta.url))

function stubStorage(store: Record<string, string>): void {
  ;(globalThis as { window?: unknown }).window = {
    localStorage: {
      getItem: (key: string) => store[key] ?? null,
      setItem: (key: string, value: string) => {
        store[key] = value
      }
    }
  }
}

describe('Tasks column visibility and dynamic breakpoints (t1695)', () => {
  afterEach(() => {
    delete (globalThis as { window?: unknown }).window
  })

  it('emits dynamic @container rules and narrow hints matching the screenshot column selection', () => {
    const screenshotCols = [
      'title',
      'kind',
      'worker',
      'dep',
      'took',
      'price',
      'updated',
      'status',
      'action'
    ]
    stubStorage({ 'warmstart.taskColumnsV2': JSON.stringify(screenshotCols) })

    const html = renderToStaticMarkup(
      <Tasks projects={[]} projectId="proj-1" fleet={[]} onOpenTask={() => undefined} />
    )

    const key = screenshotCols.join(',')
    expect(html).toContain('<style>')
    expect(html).toContain('@container task-table (max-width: 875px)')
    expect(html).toContain(`.tbl--tasks[data-task-columns="${key}"] .tbl-col-updated`)
    expect(html).not.toContain('max-width: 1050px')
    expect(html).toContain(`data-task-columns="${key}"`)

    // Updated is checked and carries a narrow hint span.
    const updatedLabel = html.match(
      /<label class="tasks-columns-item tasks-columns-item--updated">[\s\S]*?<\/label>/
    )
    expect(updatedLabel?.[0]).toBeTruthy()
    expect(updatedLabel?.[0]).toContain('checked=""')
    expect(updatedLabel?.[0]).toContain('tasks-columns-narrow')

    // Unchecked columns do not carry a narrow hint span.
    for (const unchecked of ['from', 'quality', 'created']) {
      const label = html.match(
        new RegExp(
          `<label class="tasks-columns-item tasks-columns-item--${unchecked}">[\\s\\S]*?<\\/label>`
        )
      )
      expect(label?.[0]).toBeTruthy()
      expect(label?.[0]).not.toContain('checked=""')
      expect(label?.[0]).not.toContain('tasks-columns-narrow')
    }

    // Core non-yieldable columns never carry a narrow hint span.
    for (const fixed of ['title', 'worker', 'price', 'status', 'action']) {
      const label = html.match(
        new RegExp(
          `<label class="tasks-columns-item tasks-columns-item--${fixed}">[\\s\\S]*?<\\/label>`
        )
      )
      expect(label?.[0]).toBeTruthy()
      expect(label?.[0]).not.toContain('tasks-columns-narrow')
    }
  })

  it('normalizes out-of-order stored columns to canonical order in data-task-columns', () => {
    stubStorage({ 'warmstart.taskColumnsV2': JSON.stringify(['action', 'updated', 'title']) })

    const html = renderToStaticMarkup(
      <Tasks projects={[]} projectId="proj-1" fleet={[]} onOpenTask={() => undefined} />
    )

    expect(html).toContain('data-task-columns="title,updated,action"')
    expect(html).toContain('@container task-table (max-width: 371px)')
  })

  it('uses canonical orderedColumns in toggleColumn, colgroup, table, and Columns menu', () => {
    const source = readFileSync(TASKS_TSX_PATH, 'utf8')
    expect(source).toContain('toggleTaskColumn(orderedColumns, column)')
    expect(source).toContain(
      '{orderedColumns.map((column) => <col key={column} className={`tbl-col-${column}`} />)}'
    )
    expect(source).toContain('<table className="tbl tbl--tasks" data-task-columns={columnsKey}>')
    expect(source).toContain('className="tasks-columns-menu" data-task-columns={columnsKey}')
    expect(source).toContain('colSpan={orderedColumns.length + 1}')
  })
})
