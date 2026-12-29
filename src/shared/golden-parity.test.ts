import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'
import type { ModelClass } from './modelclass.js'
import {
  autoCandidates,
  autoModelCount,
  autoRoutes,
  isRoutableModel,
  modelOffered,
  notOffered,
  pairWithTags,
  readAutoModelTiers,
  readRoutes,
  routableTags,
  routeEffortFor,
  routeLabel,
  routesFromAutoModelTiers,
  routesFromLegacy,
  sessionMatchesTags,
  tagBoundEffort,
  tagsOnWorker,
  tagsRoutable,
  tiersFromWorkers,
  type AutoModelTier,
  type AutoModelTierEntry,
  type ModelRoute
} from './modelroutes.js'
import {
  asTierTag,
  checkTags,
  classTag,
  cleanTags,
  fleetTags,
  inferredTags,
  isTierTag,
  matchesModelTags,
  missingTags,
  sameTags,
  tagClass,
  tagDisplay,
  tagKey,
  tagsFromLegacyClass,
  tagsLabel,
  tierHeading,
  tierSlug,
  toggleExclusiveTierTag,
  upgradeLegacyClass,
  withExclusiveTier
} from './modeltags.js'
import {
  isOrchestratorModelId,
  isOrchestratorPresetId,
  makeOrchestratorPresetId,
  orchestratorPresetLabel,
  orchestratorPresetSlug,
  readOrchestratorPresets,
  type OrchestratorPreset
} from './orchestrator.js'
import type { QuotaSnapshot, QuotaWindow } from './protocol.js'
import {
  formatWindowPaceTooltip,
  poolPace,
  quotaPaceUrgency,
  windowDurationMs,
  windowPace,
  type PoolPaceTerm,
  type WindowPace
} from './quotapace.js'
import {
  DEBATE_VERDICTS,
  DEBATE_VERDICT_LABELS,
  isWorkerSubscriptionExpired,
  poolVerdict,
  quotaFreshness,
  resolveModelChoice,
  sessionWindowFor,
  windowExhausted,
  windowExpired,
  windowHighWater,
  windowsForPool,
  type DebateVerdict,
  type PoolVerdict,
  type ResolvedModelChoice
} from './tasks.js'

function loadFixture<T>(name: string): T {
  const path = resolve(import.meta.dirname, '../../test/fixtures/shared-golden', name)
  return JSON.parse(readFileSync(path, 'utf8')) as T
}

const fallbackUrgency = (percentUsed: number): 'ok' | 'warn' | 'danger' => {
  if (percentUsed >= 90) return 'danger'
  if (percentUsed >= 70) return 'warn'
  return 'ok'
}

interface QuotaPaceFixture {
  now: number
  windowDurationMs: Array<{
    window: { id: string; label: string; durationMs?: number }
    expected: number | null
  }>
  windowPace: Array<{
    window: QuotaWindow
    now: number
    pacing?: { mode: 'steady' | 'front_loaded' | 'aggressive' }
    expectedPace: WindowPace | null
    expectedUrgency: 'ok' | 'warn' | 'danger'
    expectedTooltip: string
  }>
  urgencyFallback: Array<{
    percentUsed: number
    expected: 'ok' | 'warn' | 'danger'
  }>
  poolPace: Array<{
    name: string
    windows: QuotaWindow[]
    now: number
    pacing?: { mode: 'steady' | 'front_loaded' | 'aggressive' }
    expected: PoolPaceTerm
  }>
}

interface ModelTagsFixture {
  tagKey: Array<{ input: string; expected: string }>
  cleanTags: Array<{ input: unknown; expected: string[] }>
  checkTags: Array<{
    input: unknown
    hasInput: boolean
    what: string
    ok: boolean
    result?: string[]
    error?: string
  }>
  tierTransforms: Array<{
    input: string
    asTierTag: string
    tagDisplay: string
    tierSlug: string
    tierHeading: string
    isTierTag: boolean
    tagClass: ModelClass | null
  }>
  classTags: Array<{ cls: ModelClass; expected: string }>
  withExclusiveTier: Array<{ input: string[]; expected: string[] }>
  toggleExclusiveTierTag: Array<{ selected: string[]; tag: string; expected: string[] }>
  matching: Array<{
    have: string[] | null
    need: string[] | null
    matches: boolean
    missing: string[]
    same: boolean
    label: string
  }>
  inferredTags: Array<{ model: string | null; expected: string[] }>
  fleetTags: {
    workers: Array<{ modelRoutes?: Array<{ tags?: string[] }> | null } | null>
    expected: string[]
  }
  tagsFromLegacyClass: Array<{
    modelClass: string | null
    ok: boolean
    tags?: string[]
    error?: string
  }>
  upgradeLegacyClass: Array<{
    value: Record<string, unknown>
    classKey: string
    tagsKey: string
    expected: Record<string, unknown>
  }>
}

interface RouteWorkerInput {
  label?: string
  modelRoutes?: ModelRoute[] | null
  defaultModel?: string | null
  defaultEffort?: string | null
  defaultModels?: Record<string, string | null> | null
  identity?: {
    subscriptionType?: string | null
    availableModels?: string[] | null
  } | null
  orchestratorPresets?: Array<{
    id: string
    label: string
    plannerModel: string
    plannerEffort: string | null
    executorModel: string
    executorEffort: string | null
  }> | null
}

interface ModelRoutesFixture {
  readRoutes: Array<{ raw: unknown; expected: ModelRoute[] }>
  modelOffered: Array<{ worker: RouteWorkerInput | null; model: string | null; expected: boolean }>
  tagsOnWorker: Array<{
    worker: RouteWorkerInput | null
    model: string | null
    effort: string | null
    hasEffort: boolean
    expected: string[]
  }>
  pairWithTags: Array<{
    worker: RouteWorkerInput | null
    model: string | null
    preferredEffort: string | null
    tags: string[]
    expected: AutoModelTierEntry | null
  }>
  sessionMatchesTags: Array<{
    worker: RouteWorkerInput | null
    model: string | null
    effort: string | null
    tags: string[] | null
    expected: boolean
  }>
  tagBoundEffort: Array<{
    worker: RouteWorkerInput | null
    model: string | null
    effort: string | null
    tags: string[] | null
    expected: string | null
  }>
  notOffered: {
    worker: RouteWorkerInput & { label: string }
    model: string
    expected: string
  }
  workerQueries: Array<{
    name: string
    worker: RouteWorkerInput
    tags: string[]
    inheritedModel: string | null
    expectedAutoRoutes: ModelRoute[]
    expectedAutoCandidatesNoTag: AutoModelTierEntry[]
    expectedAutoCandidatesTag: AutoModelTierEntry[]
    expectedAutoModelCount: number
    expectedRoutableTags: string[]
    expectedTagsRoutableAudio: boolean
    expectedTagsRoutableHighAudio: boolean
    expectedTagsRoutableHighZdr: boolean
    expectedEffortForOpus: string | null
    expectedIsRoutableHaiku: boolean
    expectedIsRoutableMissing: boolean
  }>
  routesFromLegacy: {
    routable: string[] | null
    efforts: Record<string, string | null> | null
    classes: Record<string, ModelClass> | null
    expected: ModelRoute[]
  }
  routeLabel: Array<{ model: string; effort: string | null; expected: string }>
  autoModelTiers: {
    raw: unknown
    parsed: AutoModelTier[]
    projected: ModelRoute[]
    fromWorkers: AutoModelTier[]
  }
}

interface QuotaHelpersFixture {
  now: number
  windowHighWater: Array<{ window: { id?: string | null; label?: string | null } | null; expected: number }>
  windowExhausted: Array<{ percent: number; expected: boolean }>
  windowExpired: Array<{ window: QuotaWindow; now: number; expected: boolean }>
  poolVerdict: Array<{ name: string; windows: QuotaWindow[]; now: number; expected: PoolVerdict }>
  quotaFreshness: Array<{
    name: string
    quota: { sampledAt: number; windows: unknown[]; stale?: boolean } | null
    now: number
    expected: { ageMs: number; stale: boolean }
  }>
  poolSelection: Array<{
    pool: string | null
    windows: QuotaWindow[]
    expectedSessionWindow: QuotaWindow | null
    expectedPoolWindows: QuotaWindow[]
  }>
  isWorkerSubscriptionExpired: Array<{
    worker: Parameters<typeof isWorkerSubscriptionExpired>[0]
    expected: boolean
  }>
  resolveModelChoice: Array<{
    name: string
    constraints: Parameters<typeof resolveModelChoice>[0]
    worker: Parameters<typeof resolveModelChoice>[1]
    selectableEffort: boolean
    quota: QuotaSnapshot | null
    expected: ResolvedModelChoice
  }>
}

describe('shared-golden TS↔Rust parity fixtures', () => {
  it('matches quotapace.json across duration, pace, urgency, tooltip, and poolPace', () => {
    const fixture = loadFixture<QuotaPaceFixture>('quotapace.json')

    for (const c of fixture.windowDurationMs) {
      expect(windowDurationMs(c.window)).toBe(c.expected)
    }

    for (const c of fixture.windowPace) {
      const pace = windowPace(c.window, c.now, c.pacing)
      if (c.expectedPace === null) {
        expect(pace).toBeNull()
      } else {
        expect(pace).not.toBeNull()
        expect(pace!.durationMs).toBe(c.expectedPace.durationMs)
        expect(pace!.frontLoaded).toBe(c.expectedPace.frontLoaded)
        expect(pace!.status).toBe(c.expectedPace.status)
        expect(pace!.elapsedPct).toBeCloseTo(c.expectedPace.elapsedPct, 11)
        expect(pace!.targetPct).toBeCloseTo(c.expectedPace.targetPct, 11)
        expect(pace!.usedPct).toBeCloseTo(c.expectedPace.usedPct, 11)
        expect(pace!.deltaPct).toBeCloseTo(c.expectedPace.deltaPct, 11)
      }
      expect(quotaPaceUrgency(c.window.percent, pace, fallbackUrgency)).toBe(c.expectedUrgency)
      expect(formatWindowPaceTooltip(c.window, pace)).toBe(c.expectedTooltip)
    }

    for (const c of fixture.urgencyFallback) {
      expect(quotaPaceUrgency(c.percentUsed, null, fallbackUrgency)).toBe(c.expected)
    }

    for (const c of fixture.poolPace) {
      const term = poolPace(c.windows, c.now, c.pacing)
      expect(term.measurable, c.name).toBe(c.expected.measurable)
      expect(term.basis, c.name).toBe(c.expected.basis)
      expect(term.value, c.name).toBeCloseTo(c.expected.value, 11)
    }
  })

  it('matches modeltags.json across normalization, validation, matching, tiers, and legacy upgrade', () => {
    const fixture = loadFixture<ModelTagsFixture>('modeltags.json')

    for (const c of fixture.tagKey) {
      expect(tagKey(c.input)).toBe(c.expected)
    }

    for (const c of fixture.cleanTags) {
      expect(cleanTags(c.input)).toEqual(c.expected)
    }

    for (const c of fixture.checkTags) {
      const input = c.hasInput ? c.input : undefined
      if (c.ok) {
        expect(checkTags(input, c.what)).toEqual(c.result)
      } else {
        expect(c.error).toBeTruthy()
        expect(() => checkTags(input, c.what)).toThrow(c.error)
      }
    }

    for (const c of fixture.tierTransforms) {
      expect(asTierTag(c.input)).toBe(c.asTierTag)
      expect(tagDisplay(c.input)).toBe(c.tagDisplay)
      expect(tierSlug(c.input)).toBe(c.tierSlug)
      expect(tierHeading(c.input)).toBe(c.tierHeading)
      expect(isTierTag(c.input)).toBe(c.isTierTag)
      expect(tagClass(c.input)).toBe(c.tagClass)
    }

    for (const c of fixture.classTags) {
      expect(classTag(c.cls)).toBe(c.expected)
    }

    for (const c of fixture.withExclusiveTier) {
      expect(withExclusiveTier(c.input)).toEqual(c.expected)
    }

    for (const c of fixture.toggleExclusiveTierTag) {
      expect(toggleExclusiveTierTag(c.selected, c.tag)).toEqual(c.expected)
    }

    for (const c of fixture.matching) {
      expect(matchesModelTags(c.have, c.need)).toBe(c.matches)
      expect(missingTags(c.have, c.need)).toEqual(c.missing)
      expect(sameTags(c.have, c.need)).toBe(c.same)
      expect(tagsLabel(c.need ?? [])).toBe(c.label)
    }

    for (const c of fixture.inferredTags) {
      expect(inferredTags(c.model)).toEqual(c.expected)
    }

    expect(fleetTags(fixture.fleetTags.workers)).toEqual(fixture.fleetTags.expected)

    for (const c of fixture.tagsFromLegacyClass) {
      if (c.ok) {
        expect(tagsFromLegacyClass(c.modelClass)).toEqual(c.tags)
      } else {
        expect(c.error).toBeTruthy()
        expect(() => tagsFromLegacyClass(c.modelClass)).toThrow(c.error)
      }
    }

    for (const c of fixture.upgradeLegacyClass) {
      expect(upgradeLegacyClass(c.value, c.classKey, c.tagsKey)).toEqual(c.expected)
    }
  })

  it('matches modelroutes.json across routes, offers, tags, efforts, and auto tiers', () => {
    const fixture = loadFixture<ModelRoutesFixture>('modelroutes.json')

    for (const c of fixture.readRoutes) {
      expect(readRoutes(c.raw)).toEqual(c.expected)
    }

    for (const c of fixture.modelOffered) {
      expect(modelOffered(c.worker, c.model)).toBe(c.expected)
    }

    for (const c of fixture.tagsOnWorker) {
      const got = c.hasEffort
        ? tagsOnWorker(c.worker, c.model, c.effort)
        : tagsOnWorker(c.worker, c.model)
      expect(got).toEqual(c.expected)
    }

    for (const c of fixture.pairWithTags) {
      expect(pairWithTags(c.worker, c.model, c.preferredEffort, c.tags)).toEqual(c.expected)
    }

    for (const c of fixture.sessionMatchesTags) {
      expect(sessionMatchesTags(c.worker, c.model, c.effort, c.tags)).toBe(c.expected)
    }

    for (const c of fixture.tagBoundEffort) {
      expect(tagBoundEffort(c.worker, c.model, c.effort, c.tags)).toBe(c.expected)
    }

    expect(notOffered(fixture.notOffered.worker, fixture.notOffered.model)).toBe(
      fixture.notOffered.expected
    )

    for (const q of fixture.workerQueries) {
      expect(autoRoutes(q.worker), q.name).toEqual(q.expectedAutoRoutes)
      expect(autoCandidates(q.worker), q.name).toEqual(q.expectedAutoCandidatesNoTag)
      expect(autoCandidates(q.worker, q.tags), q.name).toEqual(q.expectedAutoCandidatesTag)
      expect(autoModelCount(q.worker), q.name).toBe(q.expectedAutoModelCount)
      expect(routableTags(q.worker, q.inheritedModel), q.name).toEqual(q.expectedRoutableTags)
      expect(tagsRoutable(q.worker, ['Audio'], q.inheritedModel), q.name).toBe(
        q.expectedTagsRoutableAudio
      )
      expect(tagsRoutable(q.worker, ['High', 'Audio'], q.inheritedModel), q.name).toBe(
        q.expectedTagsRoutableHighAudio
      )
      expect(tagsRoutable(q.worker, ['High', 'ZDR'], q.inheritedModel), q.name).toBe(
        q.expectedTagsRoutableHighZdr
      )
      const probeModel = q.name === 'audioWorker' ? 'claude-opus-5-5' : 'gpt-6-sol'
      expect(routeEffortFor(q.worker, probeModel), q.name).toBe(q.expectedEffortForOpus)
      const routableProbe = q.name === 'audioWorker' ? 'claude-haiku-4-5' : 'gpt-5.6-terra'
      expect(isRoutableModel(q.worker, routableProbe), q.name).toBe(q.expectedIsRoutableHaiku)
      const missingProbe = q.name === 'audioWorker' ? 'claude-opus-4-8' : 'unknown'
      expect(isRoutableModel(q.worker, missingProbe), q.name).toBe(q.expectedIsRoutableMissing)
    }

    expect(
      routesFromLegacy(
        fixture.routesFromLegacy.routable,
        fixture.routesFromLegacy.efforts,
        fixture.routesFromLegacy.classes
      )
    ).toEqual(fixture.routesFromLegacy.expected)

    for (const c of fixture.routeLabel) {
      expect(routeLabel({ model: c.model, effort: c.effort })).toBe(c.expected)
    }

    const parsedTiers = readAutoModelTiers(fixture.autoModelTiers.raw)
    expect(parsedTiers).toEqual(fixture.autoModelTiers.parsed)

    const existingRow: ModelRoute = {
      model: 'claude-opus-5-5',
      effort: 'high',
      tags: ['ZDR', 'High'],
      auto: true
    }
    expect(
      routesFromAutoModelTiers(parsedTiers, new Set(['claude-opus-5-5', 'claude-sonnet-5']), [
        existingRow
      ])
    ).toEqual(fixture.autoModelTiers.projected)

    expect(
      tiersFromWorkers(
        fixture.workerQueries.map((q) => q.worker),
        ['Tier:Ultra']
      )
    ).toEqual(fixture.autoModelTiers.fromWorkers)
  })

  it('matches quota_helpers.json across poolVerdict, windowHighWater, quotaFreshness, and model choice', () => {
    const fixture = loadFixture<QuotaHelpersFixture>('quota_helpers.json')

    for (const c of fixture.windowHighWater) {
      expect(windowHighWater(c.window)).toBe(c.expected)
    }

    for (const c of fixture.windowExhausted) {
      expect(windowExhausted({ percent: c.percent })).toBe(c.expected)
    }

    for (const c of fixture.windowExpired) {
      expect(windowExpired(c.window, c.now)).toBe(c.expected)
    }

    for (const c of fixture.poolVerdict) {
      const got = poolVerdict(c.windows, c.now)
      expect(got.active, c.name).toEqual(c.expected.active)
      expect(got.turnedOver, c.name).toBe(c.expected.turnedOver)
      if (c.expected.blocking === null) {
        expect(got.blocking, c.name).toBeNull()
      } else {
        expect(got.blocking, c.name).not.toBeNull()
        expect(got.blocking!.window, c.name).toEqual(c.expected.blocking.window)
        expect(got.blocking!.threshold, c.name).toBe(c.expected.blocking.threshold)
        expect(got.blocking!.deficit, c.name).toBeCloseTo(c.expected.blocking.deficit, 11)
        expect(got.blocking!.exhausted, c.name).toBe(c.expected.blocking.exhausted)
      }
    }

    for (const c of fixture.quotaFreshness) {
      expect(quotaFreshness(c.quota, c.now), c.name).toEqual(c.expected)
    }

    for (const c of fixture.poolSelection) {
      expect(sessionWindowFor(c.windows, c.pool) ?? null).toEqual(c.expectedSessionWindow)
      expect(windowsForPool(c.windows, c.pool)).toEqual(c.expectedPoolWindows)
    }

    for (const c of fixture.isWorkerSubscriptionExpired) {
      expect(isWorkerSubscriptionExpired(c.worker)).toBe(c.expected)
    }

    for (const c of fixture.resolveModelChoice) {
      expect(
        resolveModelChoice(c.constraints, c.worker, c.selectableEffort, c.quota),
        c.name
      ).toEqual(c.expected)
    }
  })

  it('matches debate_verdicts.json across button IDs, aliases, and typed reply prefixes', () => {
    interface VerdictFixture {
      cases: Array<{
        name: string
        optionIds: string[]
        text: string | null
        expected: DebateVerdict | null
      }>
    }
    const fixture = loadFixture<VerdictFixture>('debate_verdicts.json')
    const aliases: Record<string, DebateVerdict> = {
      implement: 'execute',
      delegate: 'split'
    }
    const labelsByVerdict: Record<DebateVerdict, string[]> = {
      execute: [DEBATE_VERDICT_LABELS.execute.toLowerCase(), 'implement here'],
      split: [DEBATE_VERDICT_LABELS.split.toLowerCase(), 'delegate pieces'],
      discuss: [DEBATE_VERDICT_LABELS.discuss.toLowerCase(), 'keep discussing'],
      complete: [DEBATE_VERDICT_LABELS.complete.toLowerCase(), 'complete as report'],
      stop: [DEBATE_VERDICT_LABELS.stop.toLowerCase(), 'stop']
    }
    for (const c of fixture.cases) {
      let got: DebateVerdict | null = null
      for (const id of c.optionIds) {
        if ((DEBATE_VERDICTS as readonly string[]).includes(id)) {
          got = id as DebateVerdict
          break
        }
        if (id in aliases) {
          got = aliases[id]!
          break
        }
      }
      if (!got && c.text) {
        const lower = c.text.trim().toLowerCase()
        const hits = DEBATE_VERDICTS.filter((v) =>
          labelsByVerdict[v].some((lbl) => lower.startsWith(lbl) && !/[a-z0-9]/.test(lower.charAt(lbl.length)))
        )
        got = hits.length === 1 ? hits[0]! : null
      }
      expect(got, c.name).toBe(c.expected)
    }
  })

  it('matches orchestrator_presets.json across preset helpers and per-pool effort resolution', () => {
    interface OrchFixture {
      isPresetId: Array<{ id: string | null; expected: boolean }>
      isModelId: Array<{ id: string | null; expected: boolean }>
      slugs: Array<{ label: string; expected: string }>
      makeId: Array<{ label: string; existing: string[]; expected: string }>
      labels: Array<{ id: string; expected: string }>
      readPresets: { raw: unknown; expected: OrchestratorPreset[] }
      resolveOrchestratorChoices: Array<{
        name: string
        constraints: Parameters<typeof resolveModelChoice>[0]
        worker: Parameters<typeof resolveModelChoice>[1]
        selectableEffort: boolean
        expected: ResolvedModelChoice
      }>
    }
    const fixture = loadFixture<OrchFixture>('orchestrator_presets.json')
    for (const c of fixture.isPresetId) {
      expect(isOrchestratorPresetId(c.id)).toBe(c.expected)
    }
    for (const c of fixture.isModelId) {
      expect(isOrchestratorModelId(c.id)).toBe(c.expected)
    }
    for (const c of fixture.slugs) {
      expect(orchestratorPresetSlug(c.label)).toBe(c.expected)
    }
    for (const c of fixture.makeId) {
      expect(makeOrchestratorPresetId(c.label, c.existing)).toBe(c.expected)
    }
    for (const c of fixture.labels) {
      expect(orchestratorPresetLabel(c.id)).toBe(c.expected)
    }
    expect(readOrchestratorPresets(fixture.readPresets.raw)).toEqual(fixture.readPresets.expected)
    for (const c of fixture.resolveOrchestratorChoices) {
      expect(
        resolveModelChoice(c.constraints, c.worker, c.selectableEffort, null),
        c.name
      ).toEqual(c.expected)
    }
  })
})
