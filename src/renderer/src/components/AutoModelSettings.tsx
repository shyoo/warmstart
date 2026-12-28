import { useCallback, useEffect, useMemo, useState } from 'react'
import type {
  AutoModelTier,
  AutoModelTierEntry,
  ControllerReport,
  ModelOptions,
  SmartRoutePolicy,
  SmartRouteQuotaPolicy
} from '@shared/protocol'
import {
  DEFAULT_SMART_ROUTE_POLICY,
  MAX_SMART_ROUTE_HOURLY_CAP,
  MAX_SMART_ROUTE_TIMEOUT_SECONDS,
  MIN_SMART_ROUTE_HOURLY_CAP,
  MIN_SMART_ROUTE_TIMEOUT_SECONDS,
  SMART_ROUTE_QUOTA_POLICY_HINTS,
  SMART_ROUTE_QUOTA_POLICY_LABELS,
  resolveSmartRoutePolicy
} from '@shared/smartroute'
import { samePair, tiersFromWorkers } from '@shared/modelroutes'
import {
  MAX_TAG_LENGTH,
  TIER_PREFIX,
  asTierTag,
  cleanTags,
  tagDisplay,
  tagKey,
  tierHeading,
  tierSlug
} from '@shared/modeltags'
import { isLocalModelId, localModelLabel } from '@shared/localmodel'
import { errorMessage } from '@shared/errors.js'
import { rpc, type FleetEntry } from '../lib/daemon'
import { effortLabel, modelLabel } from '../lib/modelname'
import { ModelEffortPicker } from './ModelEffortPicker'
import { SettingRow, SettingSwitch } from './SettingRow'
import { SettingButtonSelect } from './SettingButtonSelect'

/**
 * Fleet-wide capability tiers for Auto Model routing and delegation (t1322).
 *
 * ⭐ Replaces per-worker Auto-route and Tag matrices with one page where the operator assigns
 * `(model, effort)` pairs to capability tiers (`High tier [tier:high]`, `Med tier [tier:med]`,
 * `Low tier [tier:low]`, or custom tiers).
 *
 * - A task or delegated piece selects **at most one** capability tier (exclusive), optionally
 *   combined with orthogonal feature tags.
 * - A `(model, effort)` pair may belong to **multiple** tiers at once (for example, placing
 *   `Claude Opus 5.5` in both `Med tier` and `Low tier` so either tier can route to it).
 * - Saving writes `settings.autoModelTiers` and syncs `modelRoutes` across every worker whose
 *   adapter offers those models.
 */
export function AutoModelSettings({
  fleet,
  refresh
}: {
  fleet: FleetEntry[]
  refresh: () => Promise<void>
}): React.JSX.Element {
  const [storedTiers, setStoredTiers] = useState<AutoModelTier[] | null>(null)
  const [smartRouteEnabled, setSmartRouteEnabled] = useState(false)
  const [smartPolicy, setSmartPolicy] = useState<SmartRoutePolicy>(() => resolveSmartRoutePolicy(null))
  const [generalRulesDraft, setGeneralRulesDraft] = useState(DEFAULT_SMART_ROUTE_POLICY.generalRules)
  const [generalRulesDirty, setGeneralRulesDirty] = useState(false)
  const [tierRuleDrafts, setTierRuleDrafts] = useState<Record<string, string>>({})
  const [controllerReport, setControllerReport] = useState<ControllerReport | null>(null)
  const [options, setOptions] = useState<ModelOptions[]>([])
  const [newTierName, setNewTierName] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const load = useCallback(async () => {
    try {
      const [settings, report] = await Promise.all([
        rpc('settings.get'),
        rpc('controller.report', { limit: 1, offset: 0 }).catch(() => null)
      ])
      setStoredTiers(settings.autoModelTiers ?? null)
      setSmartRouteEnabled(settings.smartRouteEnabled ?? false)
      const resolved = resolveSmartRoutePolicy(settings.smartRoutePolicy)
      setSmartPolicy(resolved)
      setGeneralRulesDraft(resolved.generalRules)
      setGeneralRulesDirty(false)
      setTierRuleDrafts(resolved.tierRules)
      setControllerReport(report)
    } catch (err) {
      setError(errorMessage(err))
    }
  }, [])

  useEffect(() => {
    void load()
  }, [load])

  const catalogKey = JSON.stringify(fleet.map((e) => [e.worker.id, e.worker.orchestratorPresets, e.worker.identity?.discoveredModels, e.worker.identity?.availableModels]))
  useEffect(() => {
    let active = true
    void rpc('model.options').then((value) => { if (active) setOptions(value) }).catch(() => {})
    return () => { active = false }
  }, [catalogKey])

  const tiers = useMemo<AutoModelTier[]>(
    () => storedTiers ?? tiersFromWorkers(fleet.map((f) => f.worker)),
    [storedTiers, fleet]
  )

  const catalog = useMemo(() => {
    const seen = new Map<string, { id: string; effortLevels: string[] }>()
    for (const opt of options) {
      for (const m of opt.models) {
        if (!seen.has(m.id)) {
          seen.set(m.id, {
            id: m.id,
            effortLevels: opt.selectableEffort ? m.effortLevels : []
          })
        }
      }
    }
    return [...seen.values()]
  }, [options])

  const nameOf = (model: string): string => {
    const custom = options.flatMap((o) => o.models).find((m) => m.id === model)?.label
    if (custom) return custom
    return isLocalModelId(model) ? localModelLabel(model) : (modelLabel(model) ?? model)
  }

  const entryChipLabel = (entry: AutoModelTierEntry): string => {
    const base = nameOf(entry.model)
    if (!entry.effort) return base
    return `${base} ${effortLabel(entry.effort) ?? entry.effort}`
  }

  const saveSmartSettings = async (patch: {
    smartRouteEnabled?: boolean
    smartRoutePolicy?: SmartRoutePolicy
  }): Promise<void> => {
    setBusy(true)
    setError(null)
    try {
      const updated = await rpc('settings.set', patch)
      if (typeof updated.smartRouteEnabled === 'boolean') {
        setSmartRouteEnabled(updated.smartRouteEnabled)
      }
      if (updated.smartRoutePolicy) {
        const resolved = resolveSmartRoutePolicy(updated.smartRoutePolicy)
        setSmartPolicy(resolved)
        setTierRuleDrafts(resolved.tierRules)
        if (!generalRulesDirty || patch.smartRoutePolicy) {
          setGeneralRulesDraft(resolved.generalRules)
          setGeneralRulesDirty(false)
        }
      }
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const updateSmartPolicy = (patch: Partial<SmartRoutePolicy>): void => {
    const next = resolveSmartRoutePolicy({ ...smartPolicy, ...patch })
    void saveSmartSettings({ smartRoutePolicy: next })
  }

  const saveTierRule = (tierTag: string, value: string): void => {
    const canonical = asTierTag(tierTag)
    const trimmed = value.trim()
    const current = smartPolicy.tierRules[canonical] ?? ''
    if (trimmed === current) return
    const nextTierRules = { ...smartPolicy.tierRules, [canonical]: trimmed }
    updateSmartPolicy({ tierRules: nextTierRules })
  }

  const readyController = controllerReport?.controllers.find((c) => c.available) ?? null
  const readyControllerModel = readyController?.judgmentModel
    ? (modelLabel(readyController.judgmentModel, readyController.judgmentEffort) ?? readyController.judgmentModel)
    : null
  const tierTags = tiers.map((t) => asTierTag(t.tag))

  const saveTiers = async (next: AutoModelTier[]): Promise<void> => {
    setBusy(true)
    setError(null)
    try {
      const updated = await rpc('settings.set', { autoModelTiers: next })
      setStoredTiers(updated.autoModelTiers ?? next)
      await refresh()
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  const addEntry = (tierTag: string, draft: AutoModelTierEntry): void => {
    if (!draft.model) return
    const key = tagKey(tierTag)
    const next = tiers.map((tier) => {
      if (tagKey(tier.tag) !== key) return tier
      if (tier.entries.some((e) => samePair(e, draft))) return tier
      return { ...tier, entries: [...tier.entries, { model: draft.model, effort: draft.effort }] }
    })
    void saveTiers(next)
  }

  const removeEntry = (tierTag: string, index: number): void => {
    const key = tagKey(tierTag)
    const next = tiers.map((tier) =>
      tagKey(tier.tag) === key
        ? { ...tier, entries: tier.entries.filter((_, i) => i !== index) }
        : tier
    )
    void saveTiers(next)
  }

  const removeTier = (tierTag: string): void => {
    const key = tagKey(tierTag)
    void saveTiers(tiers.filter((t) => tagKey(t.tag) !== key))
  }

  const addTier = (): void => {
    const [cleaned] = cleanTags([newTierName])
    if (!cleaned) return
    const tag = asTierTag(cleaned)
    if (!tag || tag.length > MAX_TAG_LENGTH) return
    setNewTierName('')
    if (tiers.some((t) => tagKey(t.tag) === tagKey(tag))) return
    void saveTiers([...tiers, { tag, entries: [] }])
  }

  return (
    <div className="panel auto-model-settings">
      <header className="panel-head">
        <div>
          <h2>Auto model</h2>
          <p className="panel-sub">
            Assign models and efforts to capability tiers across the fleet. Tasks and delegated
            pieces pick at most one tier (such as <code>[tier:high]</code>, <code>[tier:med]</code>,
            or <code>[tier:low]</code>), while the same model may be placed in multiple tiers.
          </p>
        </div>
      </header>

      {error && <div className="alert">{error}</div>}

      <section className="panel smart-route-settings" aria-label="Smart Route">
        <div className="setting-list">
          <SettingRow
            title="Smart Route"
            description={
              <>
                Let the small judgment model pick each task&apos;s Auto tier from your rules and
                live bucket quota before its first run.{' '}
                {readyController ? (
                  <span className="ok">
                    Judgment model ready: {readyControllerModel ?? 'CLI default'} on{' '}
                    {readyController.label}
                  </span>
                ) : (
                  <span className="warn">
                    No controller account is ready — deterministic complexity fallback will be used
                    until one is set to controller or both in Workers.
                  </span>
                )}
              </>
            }
            control={
              <SettingSwitch
                label="Enable Smart Route"
                on={smartRouteEnabled}
                busy={busy}
                onToggle={() => void saveSmartSettings({ smartRouteEnabled: !smartRouteEnabled })}
              />
            }
          />
          <SettingRow
            title="Quota pressure behavior"
            description={SMART_ROUTE_QUOTA_POLICY_HINTS[smartPolicy.quotaPolicy]}
            control={
              <SettingButtonSelect
                value={smartPolicy.quotaPolicy}
                aria-label="Smart Route quota policy"
                disabled={busy}
                onChange={(val) =>
                  updateSmartPolicy({ quotaPolicy: val as SmartRouteQuotaPolicy })
                }
                options={(['rule-guided', 'availability-first', 'strict-capability'] as const).map(
                  (value) => ({ value, label: SMART_ROUTE_QUOTA_POLICY_LABELS[value] })
                )}
              />
            }
          />
        </div>

        <div className="smart-route-grid">
          <label className="epoch-settings-field">
            <span>Fallback tier</span>
            <select
              className="finish-picker setting-row-control-select"
              aria-label="Smart Route fallback tier"
              disabled={busy || tierTags.length === 0}
              value={smartPolicy.fallbackTier}
              onChange={(e) => updateSmartPolicy({ fallbackTier: e.target.value })}
            >
              {tierTags.map((tag) => (
                <option key={tagKey(tag)} value={tag}>
                  {tagDisplay(tag)}
                </option>
              ))}
            </select>
          </label>
          <label className="epoch-settings-field">
            <span>Default delegation tier</span>
            <select
              className="finish-picker setting-row-control-select"
              aria-label="Smart Route default delegation tier"
              disabled={busy}
              value={smartPolicy.defaultDelegationTier ?? ''}
              onChange={(e) =>
                updateSmartPolicy({
                  defaultDelegationTier: e.target.value ? e.target.value : null
                })
              }
            >
              <option value="">None (no hint)</option>
              {tierTags.map((tag) => (
                <option key={tagKey(tag)} value={tag}>
                  {tagDisplay(tag)}
                </option>
              ))}
            </select>
          </label>
          <label className="epoch-settings-field">
            <span>Hourly cap</span>
            <input
              type="number"
              className="text-input epoch-num-input"
              min={MIN_SMART_ROUTE_HOURLY_CAP}
              max={MAX_SMART_ROUTE_HOURLY_CAP}
              disabled={busy}
              value={smartPolicy.hourlyCap}
              aria-label="Smart Route hourly cap"
              onChange={(e) => {
                const n = Number(e.target.value)
                if (Number.isFinite(n)) updateSmartPolicy({ hourlyCap: n })
              }}
            />
          </label>
          <label className="epoch-settings-field">
            <span>Timeout (s)</span>
            <input
              type="number"
              className="text-input epoch-num-input"
              min={MIN_SMART_ROUTE_TIMEOUT_SECONDS}
              max={MAX_SMART_ROUTE_TIMEOUT_SECONDS}
              disabled={busy}
              value={smartPolicy.timeoutSeconds}
              aria-label="Smart Route timeout seconds"
              onChange={(e) => {
                const n = Number(e.target.value)
                if (Number.isFinite(n)) updateSmartPolicy({ timeoutSeconds: n })
              }}
            />
          </label>
        </div>

        <div className="smart-route-general">
          <label className="setting-row-title" htmlFor="smart-route-general-rules">
            General Smart Route rules
          </label>
          <textarea
            id="smart-route-general-rules"
            className="text-input"
            rows={2}
            disabled={busy}
            value={generalRulesDraft}
            placeholder="Cross-tier guidance, quota trade-offs, and delegation rules…"
            onChange={(e) => {
              setGeneralRulesDraft(e.target.value)
              setGeneralRulesDirty(true)
            }}
          />
          <div className="tbl-actions">
            <button
              type="button"
              className="btn btn--primary"
              disabled={busy || !generalRulesDirty}
              onClick={() => updateSmartPolicy({ generalRules: generalRulesDraft })}
            >
              Save rules
            </button>
            <button
              type="button"
              className="btn btn--ghost"
              disabled={busy}
              onClick={() => {
                const reset = resolveSmartRoutePolicy(DEFAULT_SMART_ROUTE_POLICY)
                setGeneralRulesDraft(reset.generalRules)
                setGeneralRulesDirty(false)
                setTierRuleDrafts(reset.tierRules)
                void saveSmartSettings({ smartRoutePolicy: reset })
              }}
            >
              Reset to defaults
            </button>
          </div>
        </div>
      </section>

      <div className="stack">
        {tiers.length === 0 ? (
          <div className="empty-inline">
            <p>No capability tiers configured.</p>
            <p className="dim">
              Add a tier below to group models for Auto Model routing and delegation.
            </p>
          </div>
        ) : (
          tiers.map((tier) => {
            const heading = tierHeading(tier.tag)
            const slug = tierSlug(tier.tag)
            return (
              <section
                key={tagKey(tier.tag)}
                className="panel auto-model-tier"
                aria-label={heading}
                data-tier={slug}
              >
                <header className="panel-head">
                  <div>
                    <h3>
                      {heading} <span className="dim mono">[{slug}]</span>
                    </h3>
                  </div>
                  <button
                    type="button"
                    className="btn btn--ghost"
                    disabled={busy}
                    aria-label={`Remove ${heading}`}
                    title={`Remove ${heading} ([${slug}])`}
                    onClick={() => removeTier(tier.tag)}
                  >
                    Remove tier
                  </button>
                </header>

                <div className="auto-model-tier-entries auto-model-chips">
                  {tier.entries.length === 0 ? (
                    <span className="dim">No models in this tier yet.</span>
                  ) : (
                    <>
                      {tier.entries.map((entry, idx) => {
                        const label = entryChipLabel(entry)
                        return (
                          <span
                            key={`${entry.model}:${entry.effort ?? ''}`}
                            className="tag-chip auto-model-chip"
                            title={`${entry.model}${entry.effort ? ` · ${entry.effort}` : ''}`}
                            data-model={entry.model}
                            data-effort={entry.effort ?? ''}
                          >
                            <span>{label}</span>
                            <button
                              type="button"
                              className="tag-picker-remove"
                              disabled={busy}
                              aria-label={`Remove ${label} from ${heading}`}
                              title={`Remove ${label} from ${heading}`}
                              onClick={() => removeEntry(tier.tag, idx)}
                            >
                              ×
                            </button>
                          </span>
                        )
                      })}
                    </>
                  )}
                  {catalog.length > 0 && (
                    <ModelEffortPicker label="+ Add model" ariaLabel={`Add model to ${heading}`}
                      value="" disabled={busy} defaultEffort={false}
                      options={catalog.map((m) => ({ value: m.id, label: nameOf(m.id), effortLevels: m.effortLevels }))}
                      onChange={(model, effort) => addEntry(tier.tag, { model, effort })}
                    />
                  )}
                </div>

                <label className="smart-route-tier-rule">
                  <span className="dim">When to route here</span>
                  <input
                    type="text"
                    className="text-input"
                    disabled={busy}
                    aria-label={`Smart Route rule for ${heading}`}
                    placeholder={`Describe tasks that belong in ${heading}…`}
                    value={tierRuleDrafts[asTierTag(tier.tag)] ?? smartPolicy.tierRules[asTierTag(tier.tag)] ?? ''}
                    onChange={(e) => {
                      const tag = asTierTag(tier.tag)
                      setTierRuleDrafts((prev) => ({ ...prev, [tag]: e.target.value }))
                    }}
                    onBlur={(e) => saveTierRule(tier.tag, e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter') {
                        e.currentTarget.blur()
                      }
                    }}
                  />
                </label>
              </section>
            )
          })
        )}

        <form
          className="worker-models-add auto-model-add-tier"
          onSubmit={(e) => {
            e.preventDefault()
            addTier()
          }}
        >
          <input
            type="text"
            className="tag-picker-input"
            value={newTierName}
            maxLength={MAX_TAG_LENGTH - TIER_PREFIX.length}
            disabled={busy}
            placeholder="New tier name (e.g. Ultra)"
            aria-label="New tier name"
            onChange={(e) => setNewTierName(e.target.value)}
          />
          <button
            type="submit"
            className="btn btn--primary"
            disabled={busy || cleanTags([newTierName]).length === 0}
          >
            + Add tier
          </button>
        </form>
      </div>
    </div>
  )
}
