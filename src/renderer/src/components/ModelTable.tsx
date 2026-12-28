import { useState } from 'react'
import { ModelEffortPicker } from './ModelEffortPicker'
import type { ModelOptions, OrchestratorPreset, RpcParams, Worker } from '@shared/protocol'
import { modelOffered, notOffered } from '@shared/modelroutes'
import { isLocalModelId, localModelLabel } from '@shared/localmodel'
import { isOrchestratorModelId, makeOrchestratorPresetId } from '@shared/orchestrator'
import { modelLabel } from '../lib/modelname'
import { defaultSelectionPatch, effectiveEffort, effortLevelsFor, poolDefaultEffort, seedEffort } from '../lib/modeltable'

/**
 * The line under a worker's default model control in Settings → Workers (t1322).
 *
 * ⭐ Auto-routable models and capability tiers moved to Settings → Auto model, so each worker row
 * here sets only the account's own default model and effort (what Inherit resolves to).
 */
export const MODEL_TABLE_HELP =
  'Sets this account’s default and Judgment & summary models. Auto-routable models and capability tiers are configured in Settings › Auto model.'

export type WorkerPatch = Omit<RpcParams<'worker.update'>, 'id'>

export function ModelTable({
  worker,
  options,
  busy,
  onPatch
}: {
  worker: Worker
  options: ModelOptions | null
  fleetTags?: readonly string[]
  busy: boolean
  onPatch: (patch: WorkerPatch) => void
}): React.JSX.Element {
  const models = options?.models ?? []
  const pools = options?.pools && options.pools.length >= 2 ? options.pools : null
  const presets = worker.orchestratorPresets ?? []
  const name = (model: string): string => {
    const custom =
      options?.models.find((m) => m.id === model)?.label ??
      presets.find((p) => p.id === model)?.label
    if (custom) return custom
    return isLocalModelId(model) ? localModelLabel(model) : (modelLabel(model) ?? model)
  }

  const baseModels = models.filter((m) => !isOrchestratorModelId(m.id) && modelOffered(worker, m.id))
  const [editingId, setEditingId] = useState<string | null>(null)
  const [draftLabel, setDraftLabel] = useState('')
  const [draftPlanner, setDraftPlanner] = useState('')
  const [draftPlannerEffort, setDraftPlannerEffort] = useState<string | null>(null)
  const [draftExecutor, setDraftExecutor] = useState('')
  const [draftExecutorEffort, setDraftExecutorEffort] = useState<string | null>(null)

  const openNewPreset = (): void => {
    const first = baseModels[0]?.id ?? ''
    const second = baseModels[1]?.id ?? first
    setEditingId('new')
    setDraftLabel('')
    setDraftPlanner(first)
    setDraftPlannerEffort(seedEffort(effortLevelsFor(options, first), 'high'))
    setDraftExecutor(second)
    setDraftExecutorEffort(seedEffort(effortLevelsFor(options, second), 'high'))
  }

  const openEditPreset = (preset: OrchestratorPreset): void => {
    setEditingId(preset.id)
    setDraftLabel(preset.label)
    setDraftPlanner(preset.plannerModel)
    setDraftPlannerEffort(effectiveEffort(options, preset.plannerModel, preset.plannerEffort))
    setDraftExecutor(preset.executorModel)
    setDraftExecutorEffort(effectiveEffort(options, preset.executorModel, preset.executorEffort))
  }

  const closeEditor = (): void => {
    setEditingId(null)
  }

  const savePreset = (): void => {
    const label = draftLabel.trim()
    if (!label || !draftPlanner || !draftExecutor) return
    const plannerLevels = effortLevelsFor(options, draftPlanner)
    const executorLevels = effortLevelsFor(options, draftExecutor)
    const entry: OrchestratorPreset = {
      id: editingId === 'new' ? makeOrchestratorPresetId(label, presets.map((p) => p.id)) : editingId!,
      label,
      plannerModel: draftPlanner,
      plannerEffort: plannerLevels.length > 0 ? (draftPlannerEffort ?? seedEffort(plannerLevels, 'high')) : null,
      executorModel: draftExecutor,
      executorEffort: executorLevels.length > 0 ? (draftExecutorEffort ?? seedEffort(executorLevels, 'high')) : null
    }
    const next =
      editingId === 'new' ? [...presets, entry] : presets.map((p) => (p.id === entry.id ? entry : p))
    onPatch({ orchestratorPresets: next })
    setEditingId(null)
  }

  const removePreset = (id: string): void => {
    const next = presets.filter((p) => p.id !== id)
    if (editingId === id) setEditingId(null)
    onPatch({ orchestratorPresets: next.length > 0 ? next : null })
  }

  const currentModel = worker.defaultModel ?? ''
  const controllerModel = worker.judgmentModel ?? worker.summarisingModel ?? ''
  const controllerRawEffort = worker.judgmentModel ? worker.judgmentEffort : worker.summarisingEffort
  const controllerEffort = controllerModel ? effectiveEffort(options, controllerModel, controllerRawEffort) : null
  const splitControllerModels =
    Boolean(worker.judgmentModel) &&
    Boolean(worker.summarisingModel) &&
    (worker.judgmentModel !== worker.summarisingModel ||
      (worker.judgmentEffort ?? null) !== (worker.summarisingEffort ?? null))
  const allPickerModelIds = [
    ...new Set([
      ...models.map((m) => m.id),
      ...(currentModel ? [currentModel] : []),
      ...(controllerModel ? [controllerModel] : [])
    ])
  ]
  const pickerOptions = (ids: string[]) => [
    { value: '', label: 'CLI default' },
    ...ids.map((id) => ({ value: id, label: name(id), disabled: !modelOffered(worker, id), hint: !modelOffered(worker, id) ? notOffered(worker, id) : undefined,
      effortLevels: options?.selectableEffort ? effortLevelsFor(options, id) : [] }))
  ]

  return (
    <div className="worker-models">
      {pools ? (
        <div className="worker-models-pools">
          {pools.map((pool) => {
            const poolModel = worker.defaultModels?.[pool.id] ?? ''
            const poolEffort = poolModel ? (poolDefaultEffort(worker, options, pool.id, poolModel) ?? '') : ''
            return (
              <div key={pool.id} className="worker-models-default-row">
                <span className="dim">{pool.label}</span>
                <ModelEffortPicker
                  value={poolModel} effort={poolEffort} disabled={busy}
                  ariaLabel={`Default ${pool.label} model for ${worker.label}`}
                  options={pickerOptions(pool.models)} defaultEffort={false}
                  onChange={(model, effort) => {
                    if (!model) {
                      const nextMap = { ...(worker.defaultModels ?? {}) }
                      delete nextMap[pool.id]
                      const nextEfforts = { ...(worker.defaultEfforts ?? {}) }
                      delete nextEfforts[pool.id]
                      onPatch({
                        defaultModels: Object.keys(nextMap).length ? nextMap : null,
                        defaultEfforts: Object.keys(nextEfforts).length ? nextEfforts : null,
                        ...(worker.defaultModel === poolModel ? { defaultModel: null, defaultEffort: null } : {})
                      })
                    } else onPatch(defaultSelectionPatch(worker, options, { model, effort, tags: [], auto: false }))
                  }}
                />
              </div>
            )
          })}
        </div>
      ) : (
        <div className="worker-models-default-row">
          <ModelEffortPicker value={currentModel}
            effort={currentModel ? effectiveEffort(options, currentModel, worker.defaultEffort) : null}
            disabled={busy || (models.length === 0 && !currentModel)}
            ariaLabel={`Default model for ${worker.label}`} defaultEffort={false}
            options={pickerOptions([...new Set([...models.map((m) => m.id), ...(currentModel ? [currentModel] : [])])])}
            onChange={(model, effort) => onPatch({ defaultModel: model || null, defaultEffort: effort })}
          />
        </div>
      )}
      <div className="worker-models-default-row">
        <span className="dim">Judgment &amp; summary</span>
        <ModelEffortPicker
          value={controllerModel}
          effort={controllerEffort}
          disabled={busy || (models.length === 0 && !controllerModel)}
          ariaLabel={`Judgment and summary model for ${worker.label}`}
          defaultEffort={false}
          options={pickerOptions(allPickerModelIds)}
          onChange={(model, effort) => {
            const nextModel = model || null
            const nextEffort = nextModel ? effort : null
            onPatch({
              judgmentModel: nextModel,
              judgmentEffort: nextEffort,
              summarisingModel: nextModel,
              summarisingEffort: nextEffort
            })
          }}
        />
      </div>
      {splitControllerModels && (
        <p className="worker-models-help">
          Currently split: judgment uses {name(worker.judgmentModel!)}, summaries use {name(worker.summarisingModel!)}. Selecting a model above sets both.
        </p>
      )}
      {options?.customOrchestrator && (
        <div className="worker-presets">
          <div className="worker-presets-head">
            <span className="dim">Custom orchestrators</span>
            {editingId === null && (
              <button
                type="button"
                className="btn-link"
                disabled={busy || baseModels.length === 0}
                onClick={openNewPreset}
              >
                + Add preset
              </button>
            )}
          </div>
          {presets.length > 0 && (
            <div className="worker-presets-list">
              {presets.map((p) => {
                const plannerText = modelLabel(p.plannerModel, p.plannerEffort) ?? p.plannerModel
                const executorText = modelLabel(p.executorModel, p.executorEffort) ?? p.executorModel
                return (
                  <div key={p.id} className="worker-preset-row">
                    <div className="worker-preset-info" title={`${p.id}\nPlanner: ${p.plannerModel}${p.plannerEffort ? ` (${p.plannerEffort})` : ''}\nExecutor: ${p.executorModel}${p.executorEffort ? ` (${p.executorEffort})` : ''}`}>
                      <span className="worker-preset-name">{p.label}</span>
                      <span className="dim worker-preset-pair">
                        {plannerText} → {executorText}
                      </span>
                    </div>
                    <div className="worker-preset-actions">
                      <button
                        type="button"
                        className="btn-link"
                        disabled={busy}
                        onClick={() => openEditPreset(p)}
                      >
                        Edit
                      </button>
                      <button
                        type="button"
                        className="btn-link danger-link"
                        disabled={busy}
                        aria-label={`Remove ${p.label}`}
                        onClick={() => removePreset(p.id)}
                      >
                        Remove
                      </button>
                    </div>
                  </div>
                )
              })}
            </div>
          )}
          {editingId !== null && (
            <div className="worker-preset-form">
              <input
                type="text"
                className="worker-preset-input"
                placeholder="Preset name (e.g. Neon + Sonnet)"
                maxLength={80}
                value={draftLabel}
                disabled={busy}
                aria-label="Orchestrator preset name"
                onChange={(e) => setDraftLabel(e.target.value)}
              />
              <div className="worker-preset-role-row">
                <span className="dim worker-preset-role-label">Planner</span>
                <ModelEffortPicker value={draftPlanner} effort={draftPlannerEffort}
                  disabled={busy} ariaLabel="Planner model" defaultEffort={false}
                  options={baseModels.map((m) => ({ value: m.id, label: name(m.id), effortLevels: options?.selectableEffort ? m.effortLevels : [] }))}
                  onChange={(model, effort) => { setDraftPlanner(model); setDraftPlannerEffort(effort) }}
                />
              </div>
              <div className="worker-preset-role-row">
                <span className="dim worker-preset-role-label">Executor</span>
                <ModelEffortPicker value={draftExecutor} effort={draftExecutorEffort}
                  disabled={busy} ariaLabel="Executor model" defaultEffort={false}
                  options={baseModels.map((m) => ({ value: m.id, label: name(m.id), effortLevels: options?.selectableEffort ? m.effortLevels : [] }))}
                  onChange={(model, effort) => { setDraftExecutor(model); setDraftExecutorEffort(effort) }}
                />
              </div>
              <div className="worker-preset-form-actions">
                <button
                  type="button"
                  className="btn-primary btn-sm"
                  disabled={busy || !draftLabel.trim() || !draftPlanner || !draftExecutor}
                  onClick={savePreset}
                >
                  {editingId === 'new' ? 'Save preset' : 'Update preset'}
                </button>
                <button
                  type="button"
                  className="btn-ghost btn-sm"
                  disabled={busy}
                  onClick={closeEditor}
                >
                  Cancel
                </button>
              </div>
            </div>
          )}
        </div>
      )}
      <p className="worker-models-help">{MODEL_TABLE_HELP}</p>
    </div>
  )
}
