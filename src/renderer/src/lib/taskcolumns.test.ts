import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { describe, expect, it } from 'vitest'
import { TASK_COLUMNS, type TaskColumn } from './prefs'
import {
  computeTaskColumnBreakpoints,
  isYieldableTaskColumn,
  MIN_TITLE_WIDTH,
  normalizeTaskColumns,
  SEQ_COLUMN_WIDTH,
  TASK_COLUMN_WIDTHS,
  taskColumnContainerCss,
  toggleTaskColumn,
  visibleTaskColumnsAtWidth,
  YIELD_ORDER
} from './taskcolumns'

const APP_CSS_PATH = fileURLToPath(new URL('../styles/app.css', import.meta.url))

function parseTaskTableColumnWidths(css: string): Map<string, number> {
  const widths = new Map<string, number>()
  const stripped = css.replace(/\/\*[\s\S]*?\*\//g, '')
  const ruleRe = /([^{}]+)\{([^{}]+)\}/g
  for (const match of stripped.matchAll(ruleRe)) {
    const selectors = match[1]!.split(',').map((s) => s.trim())
    const body = match[2]!
    const widthMatch = body.match(/\bwidth\s*:\s*(\d+)px\b/)
    if (!widthMatch) continue
    const width = Number(widthMatch[1])
    for (const selector of selectors) {
      const colMatch = selector.match(/^\.tbl--tasks\s+\.tbl-col-([a-z]+)$/)
      if (colMatch) {
        widths.set(colMatch[1]!, width)
      }
    }
  }
  return widths
}

const SCREENSHOT_COLUMNS: TaskColumn[] = [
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

describe('task column width budget and ordering (t1695)', () => {
  it('computes exact breakpoints for all 12 optional columns and keeps Title >= MIN_TITLE_WIDTH', () => {
    const bps = computeTaskColumnBreakpoints(TASK_COLUMNS)
    expect(bps).toEqual([
      { column: 'created', maxWidth: 1139 },
      { column: 'updated', maxWidth: 1043 },
      { column: 'from', maxWidth: 947 },
      { column: 'quality', maxWidth: 873 },
      { column: 'kind', maxWidth: 779 },
      { column: 'dep', maxWidth: 663 },
      { column: 'took', maxWidth: 601 }
    ])

    // Created yields before Updated so the default sort column remains visible between 1044..1139px.
    expect(visibleTaskColumnsAtWidth(TASK_COLUMNS, 1100)).toContain('updated')
    expect(visibleTaskColumnsAtWidth(TASK_COLUMNS, 1100)).not.toContain('created')
    expect(visibleTaskColumnsAtWidth(TASK_COLUMNS, 1044)).toContain('updated')
    expect(visibleTaskColumnsAtWidth(TASK_COLUMNS, 1043)).not.toContain('updated')

    // At every width from 530px to 1300px, fixed columns always leave >= MIN_TITLE_WIDTH for Title.
    for (let width = 530; width <= 1300; width += 10) {
      const visible = visibleTaskColumnsAtWidth(TASK_COLUMNS, width)
      let fixed = SEQ_COLUMN_WIDTH
      for (const col of visible) {
        if (col !== 'title') fixed += TASK_COLUMN_WIDTHS[col]
      }
      expect(width - fixed, `remaining title width at panelWidth=${width}`).toBeGreaterThanOrEqual(
        MIN_TITLE_WIDTH
      )
    }
  })

  it('keeps Updated visible for the screenshot column set (From, Quality, Created unchecked)', () => {
    const bps = computeTaskColumnBreakpoints(SCREENSHOT_COLUMNS)
    expect(bps).toEqual([
      { column: 'updated', maxWidth: 875 },
      { column: 'kind', maxWidth: 779 },
      { column: 'dep', maxWidth: 663 },
      { column: 'took', maxWidth: 601 }
    ])

    for (const width of [876, 950, 1000, 1050]) {
      expect(visibleTaskColumnsAtWidth(SCREENSHOT_COLUMNS, width), `panelWidth=${width}`).toContain(
        'updated'
      )
    }
    expect(visibleTaskColumnsAtWidth(SCREENSHOT_COLUMNS, 875)).not.toContain('updated')
  })

  it('keeps Updated visible down to 458px in the minimal layout', () => {
    const minimal: TaskColumn[] = ['title', 'updated', 'status', 'action']
    expect(computeTaskColumnBreakpoints(minimal)).toEqual([{ column: 'updated', maxWidth: 457 }])
    expect(visibleTaskColumnsAtWidth(minimal, 458)).toContain('updated')
    expect(visibleTaskColumnsAtWidth(minimal, 457)).not.toContain('updated')
  })

  it('omits MIN_TITLE_WIDTH when Title itself is unchecked', () => {
    const withoutTitle = TASK_COLUMNS.filter((c) => c !== 'title')
    const bps = computeTaskColumnBreakpoints(withoutTitle)
    // 44 + (116+74+94+62+72+74+94+96+96+86+72) - 1 = 44 + 936 - 1 = 979
    expect(bps[0]).toEqual({ column: 'created', maxWidth: 979 })
    expect(bps[1]).toEqual({ column: 'updated', maxWidth: 883 })
  })

  it('identifies yieldable columns and never yields core operational columns', () => {
    for (const col of YIELD_ORDER) {
      expect(isYieldableTaskColumn(col)).toBe(true)
    }
    for (const col of ['title', 'worker', 'price', 'status', 'action'] as const) {
      expect(isYieldableTaskColumn(col)).toBe(false)
    }
  })

  it('preserves canonical TASK_COLUMNS order and deduplicates when normalizing or toggling', () => {
    expect(normalizeTaskColumns(['action', 'updated', 'title', 'updated'])).toEqual([
      'title',
      'updated',
      'action'
    ])

    // Toggling Updated off and back on must restore it between Created and Status, never at the end.
    const withoutUpdated = toggleTaskColumn(TASK_COLUMNS, 'updated')
    expect(withoutUpdated).not.toContain('updated')
    expect(toggleTaskColumn(withoutUpdated, 'updated')).toEqual([...TASK_COLUMNS])

    // Same for Kind and From starting from an out-of-order input.
    const toggledKind = toggleTaskColumn(['status', 'title', 'kind'], 'kind')
    expect(toggledKind).toEqual(['title', 'status'])
    expect(toggleTaskColumn(toggledKind, 'kind')).toEqual(['title', 'kind', 'status'])

    const toggledFrom = toggleTaskColumn(['worker', 'title'], 'from')
    expect(toggledFrom).toEqual(['title', 'from', 'worker'])
  })

  it('generates scoped @container task-table CSS using visibility: collapse and narrow hints', () => {
    const key = SCREENSHOT_COLUMNS.join(',')
    const css = taskColumnContainerCss(SCREENSHOT_COLUMNS)
    expect(css).toContain('@container task-table (max-width: 875px)')
    expect(css).toContain(
      `.tbl--tasks[data-task-columns="${key}"] .tbl-col-updated { visibility: collapse; width: 0; }`
    )
    expect(css).toContain(
      `.tasks-columns-menu[data-task-columns="${key}"] .tasks-columns-item--updated .tasks-columns-narrow { display: inline; }`
    )
    expect(css).not.toContain('display: none')
    expect(css).not.toContain('max-width: 1050px')

    // Non-yieldable subset emits no container rules.
    expect(taskColumnContainerCss(['title', 'worker', 'price', 'status', 'action'])).toBe('')
  })

  it('stays in sync with .tbl--tasks column widths in app.css and has no static @container task-table rules', () => {
    const css = readFileSync(APP_CSS_PATH, 'utf8')
    const parsed = parseTaskTableColumnWidths(css)

    expect(parsed.get('seq')).toBe(SEQ_COLUMN_WIDTH)
    for (const [col, width] of Object.entries(TASK_COLUMN_WIDTHS)) {
      expect(parsed.get(col), `.tbl--tasks .tbl-col-${col}`).toBe(width)
    }

    // Regression guard: static @container task-table rules ignore unchecked columns.
    const stripped = css.replace(/\/\*[\s\S]*?\*\//g, '')
    expect(stripped).not.toMatch(/@container\s+task-table\b/)
  })
})
