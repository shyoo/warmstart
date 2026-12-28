import type { ModelOptions, Worker } from '@shared/protocol'
import { samePair, type ModelRoute } from '@shared/modelroutes'
import { cleanTags, inferredTags } from '@shared/modeltags'

/**
 * One line of the model table in Settings → Workers (t638).
 *
 * ⭐ **Every model the adapter can price has a line, whether or not anybody stored one.** The
 * operator's ask was to see all of them and tick which does what, rather than open a menu to find
 * out what exists. A line nobody has touched is `stored: false` and is not written back: it names a
 * model, a seeded effort and the built-in class as its one tag, and nothing about it is a setting until
 * it is — opening its Tags popover writes nothing; changing a tag stores that one line.
 */
export interface ModelTableRow extends ModelRoute {
  /** Written back on the next edit. False for a line drawn only so the model is on screen. */
  stored: boolean
}

type TableWorker = Pick<
  Worker,
  | 'modelRoutes'
  | 'defaultModel'
  | 'defaultEffort'
  | 'defaultModels'
  | 'defaultEfforts'
  | 'gradingModel'
  | 'gradingEffort'
  | 'judgmentModel'
  | 'judgmentEffort'
  | 'summarisingModel'
  | 'summarisingEffort'
>

/**
 * The levels a line may be set to, or none.
 *
 * ⛔ Both halves, as everywhere else: the CLI must take an effort flag *and* the model must declare
 * levels. `claude-haiku-4-5` declares none, so its line reads `n/a` rather than offering a choice
 * that fails at dispatch.
 */
export function effortLevelsFor(options: ModelOptions | null, model: string): string[] {
  if (!options?.selectableEffort) return []
  return options.models.find((m) => m.id === model)?.effortLevels ?? []
}

/**
 * The effort a line is drawn with before anybody picks one.
 *
 * ⛔ **Never "CLI default".** The operator asked for that choice to go: a line is a (model, effort)
 * pair and says which effort. The account's own default effort where this model has it, else
 * `medium`, else the middle level. ⚠️ `null` only where there are no levels to choose from.
 */
export function seedEffort(levels: string[], accountDefault: string | null): string | null {
  if (levels.length === 0) return null
  if (accountDefault && levels.includes(accountDefault)) return accountDefault
  if (levels.includes('medium')) return 'medium'
  return levels[Math.floor(levels.length / 2)] ?? null
}

/**
 * The effort a stored choice really carries for this model.
 *
 * ⚠️ An account defaulting to `medium` on `claude-haiku-4-5` sends no effort at all — the dispatch
 * drops a level the model does not declare — so that choice is the haiku line with no effort, not a
 * second haiku line at `medium` that no dispatch could ever run.
 */
export function effectiveEffort(options: ModelOptions | null, model: string, effort: string | null | undefined): string | null {
  const known = options?.models.find((m) => m.id === model)
  if (!options?.selectableEffort) return options ? null : effort ?? null
  if (known?.effortLevels.length === 0) return null
  // Old rows predate per-row effort. They are displayed and subsequently written as the explicit
  // medium choice, never as a selectable "not set" state.
  return effort ?? (known ? seedEffort(known.effortLevels, null) : null)
}

const pairOf = (options: ModelOptions | null, model: string | null | undefined, effort: string | null | undefined) =>
  model ? { model, effort: effectiveEffort(options, model, effort) } : null

/** A model's quota pool on a multi-pool adapter (Antigravity), where the default is per pool. */
export function poolOf(options: ModelOptions | null, model: string): string | null {
  if (!options?.pools || options.pools.length < 2) return null
  return options.pools.find((p) => p.models.includes(model))?.id ?? null
}

/**
 * The effective default effort for one quota pool's default model.
 *
 * Per-pool `defaultEfforts[poolId]` takes precedence; legacy rows that only stored scalar
 * `defaultModel` / `defaultEffort` apply that scalar only to the matching pool model so one
 * pool's effort never leaks onto another pool.
 */
export function poolDefaultEffort(
  worker: TableWorker,
  options: ModelOptions | null,
  poolId: string,
  poolModel: string
): string | null {
  if (!poolModel) return null
  const perPool = worker.defaultEfforts?.[poolId]
  const raw =
    perPool !== undefined && perPool !== null
      ? perPool
      : worker.defaultModel === poolModel
        ? worker.defaultEffort
        : null
  return effectiveEffort(options, poolModel, raw)
}

/** Is this line the account's default? Per pool on a multi-pool adapter. */
export function isDefaultRow(worker: TableWorker, options: ModelOptions | null, row: ModelRoute): boolean {
  const pool = poolOf(options, row.model)
  if (pool) {
    if (worker.defaultModels?.[pool] !== row.model) return false
    return samePair(row, { model: row.model, effort: poolDefaultEffort(worker, options, pool, row.model) })
  }
  const pair = pairOf(options, worker.defaultModel, worker.defaultEffort)
  return pair !== null && samePair(row, pair)
}

/**
 * Persist a Default click as a complete model/effort pair.
 *
 * Multi-pool adapters retain one model and one effort per quota pool (`defaultModels` and
 * `defaultEfforts`) while keeping `defaultModel` / `defaultEffort` in step as the no-quota
 * fallback. Preserving sibling pools' effective efforts prevents editing one pool from flipping
 * another pool's effort.
 */
export function defaultSelectionPatch(
  worker: TableWorker,
  options: ModelOptions | null,
  row: ModelRoute
): Pick<Worker, 'defaultModel' | 'defaultEffort' | 'defaultModels' | 'defaultEfforts'> {
  const pool = poolOf(options, row.model)
  if (!pool) {
    return {
      defaultModel: row.model,
      defaultEffort: row.effort
    }
  }
  const nextModels: Record<string, string | null> = { ...(worker.defaultModels ?? {}), [pool]: row.model }
  const nextEfforts: Record<string, string | null> = { ...(worker.defaultEfforts ?? {}) }
  for (const [otherPool, otherModel] of Object.entries(nextModels)) {
    if (otherPool === pool || !otherModel) continue
    if (nextEfforts[otherPool] == null) {
      const existing = poolDefaultEffort(worker, options, otherPool, otherModel)
      if (existing) nextEfforts[otherPool] = existing
    }
  }
  if (row.effort) nextEfforts[pool] = row.effort
  else delete nextEfforts[pool]
  return {
    defaultModel: row.model,
    defaultEffort: row.effort,
    defaultModels: nextModels,
    defaultEfforts: Object.keys(nextEfforts).length > 0 ? nextEfforts : null
  }
}

export function isGradingRow(worker: TableWorker, options: ModelOptions | null, row: ModelRoute): boolean {
  const pair = pairOf(options, worker.gradingModel, worker.gradingEffort)
  return pair !== null && samePair(row, pair)
}

export function isJudgmentRow(worker: TableWorker, options: ModelOptions | null, row: ModelRoute): boolean {
  const pair = pairOf(options, worker.judgmentModel, worker.judgmentEffort)
  return pair !== null && samePair(row, pair)
}

export function isSummaryRow(worker: TableWorker, options: ModelOptions | null, row: ModelRoute): boolean {
  const pair = pairOf(options, worker.summarisingModel, worker.summarisingEffort)
  return pair !== null && samePair(row, pair)
}

/**
 * Every line of one worker's table, in the order it is drawn and written back.
 *
 * ⛔ **Canonical order: the adapter's model order, then effort strongest first.** The order is
 * load-bearing, because plain Auto takes the first auto line of each model (`autoCandidates`) — so
 * it is the strongest effort ticked, and `Auto (tags)` narrows to the matching lines before that. Writing
 * back in the drawn order is what keeps the order on screen and the order the router reads the same.
 *
 * ⚠️ The default, grading, judgment and summary choices always have a line. A choice with no line to tick
 * would be a setting the table could show no trace of, and unticking it would be impossible.
 */
export function modelTableRows(worker: TableWorker, options: ModelOptions | null): ModelTableRow[] {
  const rows: ModelTableRow[] = (worker.modelRoutes ?? []).map((r) => ({
    ...r,
    effort: effectiveEffort(options, r.model, r.effort),
    stored: true
  }))
  const ensure = (model: string | null | undefined, effort: string | null | undefined): void => {
    const pair = pairOf(options, model, effort)
    if (!pair) return
    if (rows.some((r) => samePair(r, pair))) return
    rows.push({ ...pair, tags: inferredTags(pair.model), auto: false, stored: false })
  }
  ensure(worker.defaultModel, worker.defaultEffort)
  for (const [poolId, model] of Object.entries(worker.defaultModels ?? {})) {
    ensure(model, model ? (worker.defaultEfforts?.[poolId] ?? null) : null)
  }
  ensure(worker.gradingModel, worker.gradingEffort)
  ensure(worker.judgmentModel, worker.judgmentEffort)
  ensure(worker.summarisingModel, worker.summarisingEffort)
  const order = (options?.models ?? []).map((m) => m.id)
  const modelRank = (model: string): number => {
    const i = order.indexOf(model)
    return i < 0 ? order.length : i
  }
  const effortRank = (row: ModelRoute): number => {
    const levels = options?.models.find((m) => m.id === row.model)?.effortLevels ?? []
    // Strongest first; an unset effort sorts after every level.
    return row.effort === null ? Number.MAX_SAFE_INTEGER : -levels.indexOf(row.effort)
  }
  return rows
    .map((row, index) => ({ row, index }))
    .sort(
      (a, b) =>
        modelRank(a.row.model) - modelRank(b.row.model) ||
        effortRank(a.row) - effortRank(b.row) ||
        a.index - b.index
    )
    .map((x) => x.row)
}

/**
 * The rows to write back after an edit: every stored line, and any line the edit touched.
 *
 * ⛔ A line drawn only so the model is on screen is not written, so a table nobody has ticked stays
 * `null` in the store — the "inert until opted in" state `routableCandidatesFor` reads.
 */
export function routesToStore(rows: ModelTableRow[]): ModelRoute[] {
  return rows.filter((r) => r.stored).map(({ model, effort, tags, auto }) => ({ model, effort, tags: [...tags], auto }))
}

/**
 * One line's tags changed (t1042): that line, and only that line, becomes a stored row.
 *
 * ⛔ **An untouched line stays unstored.** The Tags popover draws a line's built-in class as its one
 * tag before anything is saved; opening, closing or ticking nothing writes nothing (`routesToStore`
 * of an untouched table is `[]`, the "inert until opted in" state). Changing a tag stores the edited
 * line with `auto` exactly as it was, so a tag edit can never opt a worker into Auto Model, and every
 * other line — its order, its Auto-route tick, its purposes — is the line it was.
 */
export function setRowTags(rows: ModelTableRow[], index: number, tags: readonly string[]): ModelTableRow[] {
  return rows.map((r, i) => (i === index ? { ...r, tags: cleanTags([...tags]), stored: true } : r))
}
