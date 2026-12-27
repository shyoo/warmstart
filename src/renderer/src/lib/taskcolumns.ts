import { TASK_COLUMNS, type TaskColumn } from './prefs'

export const SEQ_COLUMN_WIDTH = 44

/**
 * Fixed pixel widths for optional `.tbl--tasks` columns.
 * Must stay in sync with `.tbl--tasks .tbl-col-*` in `src/renderer/src/styles/app.css`.
 */
export const TASK_COLUMN_WIDTHS: Readonly<Record<Exclude<TaskColumn, 'title'>, number>> = {
  kind: 116,
  from: 74,
  worker: 94,
  dep: 62,
  took: 72,
  price: 74,
  quality: 94,
  created: 96,
  updated: 96,
  status: 86,
  action: 72
}

/** Minimum readable width reserved for the flexible Title column when enabled. */
export const MIN_TITLE_WIDTH = 160

/**
 * Secondary columns that yield in order when the task table panel is narrower than the enabled
 * column budget. `created` yields before `updated` because `updated` is the default sort column.
 * Core operational columns (`title`, `worker`, `price`, `status`, `action`) never yield.
 */
export const YIELD_ORDER = ['created', 'updated', 'from', 'quality', 'kind', 'dep', 'took'] as const

export type YieldableTaskColumn = (typeof YIELD_ORDER)[number]

export interface TaskColumnBreakpoint {
  column: YieldableTaskColumn
  maxWidth: number
}

const YIELDABLE_SET: ReadonlySet<TaskColumn> = new Set<TaskColumn>(YIELD_ORDER)

export function isYieldableTaskColumn(column: TaskColumn): column is YieldableTaskColumn {
  return YIELDABLE_SET.has(column)
}

/** Deduplicates and orders selected columns strictly according to canonical `TASK_COLUMNS`. */
export function normalizeTaskColumns(columns: readonly TaskColumn[]): TaskColumn[] {
  const selected = new Set(columns)
  return TASK_COLUMNS.filter((column) => selected.has(column))
}

/** Toggles one column while preserving canonical `TASK_COLUMNS` order. */
export function toggleTaskColumn(columns: readonly TaskColumn[], column: TaskColumn): TaskColumn[] {
  const selected = new Set(columns)
  if (selected.has(column)) {
    selected.delete(column)
  } else {
    selected.add(column)
  }
  return TASK_COLUMNS.filter((item) => selected.has(item))
}

/**
 * Computes responsive `@container task-table (max-width: ...)` thresholds from the columns the
 * operator actually enabled, freeing width whenever optional columns are unchecked.
 */
export function computeTaskColumnBreakpoints(
  columns: readonly TaskColumn[]
): TaskColumnBreakpoint[] {
  const ordered = normalizeTaskColumns(columns)
  const active = new Set(ordered)
  const minTitle = active.has('title') ? MIN_TITLE_WIDTH : 0

  let fixedSum = SEQ_COLUMN_WIDTH
  for (const column of ordered) {
    if (column !== 'title') {
      fixedSum += TASK_COLUMN_WIDTHS[column]
    }
  }

  const breakpoints: TaskColumnBreakpoint[] = []
  for (const column of YIELD_ORDER) {
    if (!active.has(column)) continue
    const maxWidth = fixedSum + minTitle - 1
    if (maxWidth > 0) {
      breakpoints.push({ column, maxWidth })
    }
    fixedSum -= TASK_COLUMN_WIDTHS[column]
  }
  return breakpoints
}

/** Pure helper returning selected columns that remain visible at `panelWidth`. */
export function visibleTaskColumnsAtWidth(
  columns: readonly TaskColumn[],
  panelWidth: number
): TaskColumn[] {
  const ordered = normalizeTaskColumns(columns)
  const collapsed = new Set<TaskColumn>(
    computeTaskColumnBreakpoints(ordered)
      .filter((bp) => panelWidth <= bp.maxWidth)
      .map((bp) => bp.column)
  )
  return ordered.filter((column) => !collapsed.has(column))
}

/**
 * Generates scoped `@container task-table` CSS rules using `visibility: collapse; width: 0` on
 * `<col>` (preserving Blink grid layout and headless test compatibility) plus a CSS-driven
 * `narrow` label in the Columns menu whenever a checked column is hidden by container width.
 */
export function taskColumnContainerCss(columns: readonly TaskColumn[]): string {
  const ordered = normalizeTaskColumns(columns)
  const breakpoints = computeTaskColumnBreakpoints(ordered)
  if (breakpoints.length === 0) return ''
  const key = ordered.join(',')
  return breakpoints
    .map(
      ({ column, maxWidth }) =>
        `@container task-table (max-width: ${maxWidth}px) {\n` +
        `  .tbl--tasks[data-task-columns="${key}"] .tbl-col-${column} { visibility: collapse; width: 0; }\n` +
        `  .tasks-columns-menu[data-task-columns="${key}"] .tasks-columns-item--${column} .tasks-columns-narrow { display: inline; }\n` +
        `}`
    )
    .join('\n')
}
