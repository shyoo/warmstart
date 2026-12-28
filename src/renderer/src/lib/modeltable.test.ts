import { describe, expect, it } from 'vitest'
import type { ModelOptions, Worker } from '@shared/protocol'
import type { ModelRoute } from '@shared/modelroutes'
import {
  effectiveEffort,
  defaultSelectionPatch,
  isDefaultRow,
  isGradingRow,
  isJudgmentRow,
  isSummaryRow,
  modelTableRows,
  poolDefaultEffort,
  routesToStore,
  seedEffort,
  setRowTags
} from './modeltable'

const LEVELS = ['low', 'medium', 'high', 'xhigh', 'max']
const claude: ModelOptions = {
  adapterId: 'claude-code',
  costModelId: 'anthropic',
  selectableEffort: true,
  models: [
    { id: 'claude-opus-5-5', contextWindow: 1_000_000, effortLevels: LEVELS },
    { id: 'claude-opus-5', contextWindow: 1_000_000, effortLevels: LEVELS },
    { id: 'claude-sonnet-5', contextWindow: 1_000_000, effortLevels: LEVELS },
    { id: 'claude-haiku-4-5', contextWindow: 200_000, effortLevels: [] }
  ]
}

type TableWorker = Parameters<typeof modelTableRows>[0]
const worker = (over: Partial<Worker> = {}): TableWorker => ({
  modelRoutes: null,
  defaultModel: null,
  defaultEffort: null,
  defaultModels: null,
  defaultEfforts: null,
  gradingModel: 'claude-haiku-4-5',
  gradingEffort: null,
  judgmentModel: null,
  judgmentEffort: null,
  summarisingModel: null,
  summarisingEffort: null,
  ...over
})
const row = (model: string, effort: string | null, auto = true): ModelRoute => ({ model, effort, tags: [], auto })
const pairs = (rows: Array<{ model: string; effort: string | null }>): string[] =>
  rows.map((r) => `${r.model}${r.effort ? `@${r.effort}` : ''}`)

describe('the model table (t638)', () => {
  it('⭐ draws only purpose rows when nothing is configured, so a removed row stays gone', () => {
    const rows = modelTableRows(worker(), claude)
    expect(pairs(rows)).toEqual(['claude-haiku-4-5'])
    expect(rows[0]?.stored).toBe(false)
    // ⛔ A table nobody touched writes nothing back — the inert state routing reads.
    expect(routesToStore(rows)).toEqual([])
  })

  it('⛔ never seeds "CLI default": the account effort where legal, else medium, else the middle level', () => {
    expect(seedEffort(LEVELS, 'high')).toBe('high')
    expect(seedEffort(LEVELS, null)).toBe('medium')
    expect(seedEffort(['a', 'b', 'c'], 'zzz')).toBe('b')
    expect(seedEffort([], 'high')).toBeNull()
  })

  it("orders lines by the adapter's model order, then strongest effort first", () => {
    const rows = modelTableRows(
      worker({ modelRoutes: [row('claude-sonnet-5', 'high'), row('claude-opus-5-5', 'medium'), row('claude-opus-5-5', 'xhigh')] }),
      claude
    )
    expect(pairs(rows)).toEqual([
      'claude-opus-5-5@xhigh',
      'claude-opus-5-5@medium',
      'claude-sonnet-5@high',
      'claude-haiku-4-5'
    ])
    // Written back in that order, which is the order plain Auto reads: the strongest ticked first.
    expect(pairs(routesToStore(rows))).toEqual(['claude-opus-5-5@xhigh', 'claude-opus-5-5@medium', 'claude-sonnet-5@high'])
  })

  it('always has a line for the default, grading, judgment and summary choices', () => {
    const w = worker({
      modelRoutes: [row('claude-opus-5', 'high')],
      defaultModel: 'claude-opus-5',
      defaultEffort: 'low',
      judgmentModel: 'claude-sonnet-5',
      judgmentEffort: 'max',
      summarisingModel: 'claude-opus-5-5'
    })
    const rows = modelTableRows(w, claude)
    expect(pairs(rows)).toContain('claude-opus-5@low')
    expect(pairs(rows)).toContain('claude-sonnet-5@max')
    expect(pairs(rows)).toContain('claude-opus-5-5@medium')
    expect(rows.filter((r) => isDefaultRow(w, claude, r)).map((r) => r.effort)).toEqual(['low'])
    expect(rows.filter((r) => isJudgmentRow(w, claude, r)).map((r) => r.model)).toEqual(['claude-sonnet-5'])
    expect(rows.filter((r) => isGradingRow(w, claude, r)).map((r) => r.model)).toEqual(['claude-haiku-4-5'])
    expect(rows.filter((r) => isSummaryRow(w, claude, r)).map((r) => r.model)).toEqual(['claude-opus-5-5'])
  })

  it('⚠️ a default effort on a model with no levels is the plain line, not a second one', () => {
    const w = worker({ defaultModel: 'claude-haiku-4-5', defaultEffort: 'medium' })
    expect(effectiveEffort(claude, 'claude-haiku-4-5', 'medium')).toBeNull()
    const rows = modelTableRows(w, claude)
    expect(rows.filter((r) => r.model === 'claude-haiku-4-5')).toHaveLength(1)
    expect(rows.filter((r) => isDefaultRow(w, claude, r)).map((r) => r.model)).toEqual(['claude-haiku-4-5'])
  })

  it('reads the default per quota pool on a multi-pool adapter', () => {
    const agy: ModelOptions = {
      adapterId: 'antigravity-cli',
      costModelId: 'google',
      selectableEffort: false,
      models: [
        { id: 'gemini-3.7-flash-high', contextWindow: null, effortLevels: [], pool: 'gemini' },
        { id: 'claude-sonnet-4-6', contextWindow: null, effortLevels: [], pool: 'claude' }
      ],
      pools: [
        { id: 'gemini', label: 'Gemini', models: ['gemini-3.7-flash-high'] },
        { id: 'claude', label: 'Claude/GPT', models: ['claude-sonnet-4-6'] }
      ]
    }
    const w = worker({ gradingModel: null, defaultModels: { gemini: 'gemini-3.7-flash-high', claude: 'claude-sonnet-4-6' } })
    const rows = modelTableRows(w, agy)
    expect(rows.filter((r) => isDefaultRow(w, agy, r)).map((r) => r.model)).toEqual([
      'gemini-3.7-flash-high',
      'claude-sonnet-4-6'
    ])
    expect(rows.every((r) => r.effort === null)).toBe(true)
  })

  it('⛔ marks one effort pair as the multi-pool default, so other Gemini rows can be removed', () => {
    const agy: ModelOptions = {
      adapterId: 'antigravity-cli', costModelId: 'google', selectableEffort: true,
      models: [
        { id: 'gemini-3.8-flash', contextWindow: null, effortLevels: ['low', 'medium', 'high'], pool: 'gemini' },
        { id: 'claude-sonnet-4-6', contextWindow: null, effortLevels: [], pool: 'claude' }
      ],
      pools: [
        { id: 'gemini', label: 'Gemini', models: ['gemini-3.8-flash'] },
        { id: 'claude', label: 'Claude', models: ['claude-sonnet-4-6'] }
      ]
    }
    const w = worker({
      defaultModel: 'gemini-3.8-flash', defaultEffort: null,
      defaultModels: { gemini: 'gemini-3.8-flash' },
      modelRoutes: [row('gemini-3.8-flash', 'low'), row('gemini-3.8-flash', 'medium'), row('gemini-3.8-flash', 'high')]
    })
    const rows = modelTableRows(w, agy)
    expect(rows.filter((r) => isDefaultRow(w, agy, r)).map((r) => r.effort)).toEqual(['medium'])
    expect(rows.filter((r) => r.model === 'gemini-3.8-flash' && !isDefaultRow(w, agy, r)).map((r) => r.effort)).toEqual([
      'high', 'low'
    ])
  })

  it('moves a multi-pool default and its fallback pair together', () => {
    const agy: ModelOptions = {
      adapterId: 'antigravity-cli', costModelId: 'google', selectableEffort: true,
      models: [
        { id: 'gemini-3.8-flash', contextWindow: null, effortLevels: ['low', 'medium', 'high'], pool: 'gemini' },
        { id: 'claude-sonnet-4-6', contextWindow: null, effortLevels: [], pool: 'claude' }
      ],
      pools: [
        { id: 'gemini', label: 'Gemini', models: ['gemini-3.8-flash'] },
        { id: 'claude', label: 'Claude', models: ['claude-sonnet-4-6'] }
      ]
    }
    expect(defaultSelectionPatch(worker({ defaultModels: { gemini: 'gemini-3.8-flash' } }), agy, row('gemini-3.8-flash', 'high'))).toEqual({
      defaultModel: 'gemini-3.8-flash',
      defaultEffort: 'high',
      defaultModels: { gemini: 'gemini-3.8-flash' },
      defaultEfforts: { gemini: 'high' }
    })
  })

  it('keeps multi-pool default efforts independent when editing one pool (t1732)', () => {
    const agy: ModelOptions = {
      adapterId: 'antigravity-cli',
      costModelId: 'google',
      selectableEffort: true,
      models: [
        { id: 'gemini-4-helium', contextWindow: null, effortLevels: ['low', 'medium', 'high'], pool: 'gemini' },
        { id: 'claude-opus-5-5', contextWindow: null, effortLevels: ['low', 'medium', 'high'], pool: 'claude' }
      ],
      pools: [
        { id: 'gemini', label: 'Gemini', models: ['gemini-4-helium'] },
        { id: 'claude', label: 'Claude/GPT', models: ['claude-opus-5-5'] }
      ]
    }
    const legacy = worker({
      defaultModel: 'gemini-4-helium',
      defaultEffort: 'high',
      defaultModels: { gemini: 'gemini-4-helium', claude: 'claude-opus-5-5' },
      defaultEfforts: null
    })
    // Legacy scalar effort belongs only to Gemini; Claude/GPT must not inherit Gemini's high.
    expect(poolDefaultEffort(legacy, agy, 'gemini', 'gemini-4-helium')).toBe('high')
    expect(poolDefaultEffort(legacy, agy, 'claude', 'claude-opus-5-5')).toBe('medium')

    // Changing Gemini med -> high keeps Opus at medium.
    const geminiMed = worker({
      defaultModel: 'gemini-4-helium',
      defaultEffort: 'medium',
      defaultModels: { gemini: 'gemini-4-helium', claude: 'claude-opus-5-5' },
      defaultEfforts: { gemini: 'medium', claude: 'medium' }
    })
    const patchGeminiHigh = defaultSelectionPatch(geminiMed, agy, row('gemini-4-helium', 'high'))
    expect(patchGeminiHigh.defaultEfforts).toEqual({ gemini: 'high', claude: 'medium' })
    const afterGemini = { ...geminiMed, ...patchGeminiHigh }
    expect(poolDefaultEffort(afterGemini, agy, 'gemini', 'gemini-4-helium')).toBe('high')
    expect(poolDefaultEffort(afterGemini, agy, 'claude', 'claude-opus-5-5')).toBe('medium')

    // Changing Opus on a legacy worker preserves Gemini's existing scalar effort in defaultEfforts.
    const legacyLow = worker({
      defaultModel: 'gemini-4-helium',
      defaultEffort: 'low',
      defaultModels: { gemini: 'gemini-4-helium', claude: 'claude-opus-5-5' },
      defaultEfforts: null
    })
    const patchOpusHigh = defaultSelectionPatch(legacyLow, agy, row('claude-opus-5-5', 'high'))
    expect(patchOpusHigh.defaultEfforts).toEqual({ gemini: 'low', claude: 'high' })
    const afterOpus = { ...legacyLow, ...patchOpusHigh }
    expect(poolDefaultEffort(afterOpus, agy, 'gemini', 'gemini-4-helium')).toBe('low')
    expect(poolDefaultEffort(afterOpus, agy, 'claude', 'claude-opus-5-5')).toBe('high')
  })

  it('keeps a stored line for a model the adapter no longer lists, at the end', () => {
    const rows = modelTableRows(worker({ modelRoutes: [row('claude-opus-4-8', 'high')] }), claude)
    expect(pairs(rows).at(-1)).toBe('claude-opus-4-8@high')
  })

  it('⭐ gives Summary to exactly one same-model effort row and keeps the others removable', () => {
    const w = worker({
      summarisingModel: 'claude-opus-5',
      summarisingEffort: 'medium',
      modelRoutes: [row('claude-opus-5', 'low'), row('claude-opus-5', 'medium'), row('claude-opus-5', 'high')]
    })
    const rows = modelTableRows(w, claude)
    expect(rows.filter((r) => isSummaryRow(w, claude, r)).map((r) => r.effort)).toEqual(['medium'])
    expect(routesToStore(rows.filter((r) => !isSummaryRow(w, claude, r))).map((r) => r.effort)).toEqual(['high', 'low'])
  })

  it('turns a legacy selectable blank effort into medium, while a model with no levels remains n/a', () => {
    const rows = modelTableRows(worker({ modelRoutes: [row('claude-opus-5', null), row('claude-haiku-4-5', null)] }), claude)
    expect(pairs(rows)).toEqual(['claude-opus-5@medium', 'claude-haiku-4-5'])
  })
})

describe('editing tags on a line (t1042)', () => {
  it('⛔ writes nothing until a tag changes, and draws an untouched line with its built-in class tag', () => {
    const rows = modelTableRows(worker(), claude)
    expect(rows[0]?.tags).toEqual(['Low'])
    expect(rows[0]?.stored).toBe(false)
    // Opening and closing the popover is no edit: the table is still the inert one.
    expect(routesToStore(rows)).toEqual([])
  })

  it('stores only the edited line, leaving Auto-route, purposes and order exactly as they were', () => {
    const w = worker({
      gradingModel: 'claude-haiku-4-5',
      modelRoutes: [row('claude-opus-5-5', 'xhigh'), row('claude-opus-5-5', 'medium'), row('claude-sonnet-5', 'high', false)]
    })
    const rows = modelTableRows(w, claude)
    const before = pairs(rows)
    const next = setRowTags(rows, 1, ['Med', 'ZDR', 'Audio'])
    expect(pairs(next)).toEqual(before)
    const stored = routesToStore(next)
    expect(stored.map((r) => [r.model, r.effort, r.auto])).toEqual([
      ['claude-opus-5-5', 'xhigh', true],
      ['claude-opus-5-5', 'medium', true],
      ['claude-sonnet-5', 'high', false]
    ])
    expect(stored[1]?.tags).toEqual(['Med', 'ZDR', 'Audio'])
    expect(stored[0]?.tags).toEqual([])
    // The grading choice still points at its line.
    expect(isGradingRow(w, claude, next.find((r) => r.model === 'claude-haiku-4-5')!)).toBe(true)
  })

  it('turns only the edited inferred line into a stored one, and never ticks Auto-route for it', () => {
    const rows = modelTableRows(worker({ defaultModel: 'claude-opus-5-5', defaultEffort: 'high' }), claude)
    const opus = rows.findIndex((r) => r.model === 'claude-opus-5-5')
    const stored = routesToStore(setRowTags(rows, opus, ['High', 'ZDR']))
    expect(stored).toEqual([{ model: 'claude-opus-5-5', effort: 'high', tags: ['High', 'ZDR'], auto: false }])
  })

  it('keeps tags on a stored line whose model is no longer offered, so they stay visible and removable', () => {
    const w = worker({ modelRoutes: [{ model: 'claude-retired-1', effort: null, tags: ['ZDR'], auto: false }] })
    const rows = modelTableRows(w, claude)
    const retired = rows.find((r) => r.model === 'claude-retired-1')
    expect(retired?.tags).toEqual(['ZDR'])
    const cleared = setRowTags(rows, rows.indexOf(retired!), [])
    expect(routesToStore(cleared).find((r) => r.model === 'claude-retired-1')?.tags).toEqual([])
  })

  it('tidies what is stored: trimmed, de-duplicated by case, spelling kept', () => {
    const rows = modelTableRows(worker({ modelRoutes: [row('claude-opus-5', 'high')] }), claude)
    const idx = rows.findIndex((r) => r.model === 'claude-opus-5')
    expect(routesToStore(setRowTags(rows, idx, [' ZDR', 'zdr', '', 'Audio']))[0]?.tags).toEqual(['ZDR', 'Audio'])
  })
})
