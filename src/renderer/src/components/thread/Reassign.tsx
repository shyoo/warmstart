import type { ModelEffortOption } from '../ModelEffortPicker'
import { WorkerModelPicker, modelChoices, modelEfforts, workerModelCatalog, type WorkerModelChoice } from '../WorkerModelPicker'
/**
 * One next-run assignment shared by the composer and Resolve & retry.
 * A changed assignment turns Send into Reassign and carries the reply into the next run.
 */
import { canWork, type ModelOptions } from '@shared/protocol'
import { isOrchestratorModelId } from '@shared/orchestrator'
import { routableTags, tagsRoutable, type ModelRoute } from '@shared/modelroutes'
import {
  fleetTags,
  nextTagsForAutoTier,
  orderedAutoTierTags,
  sameTags,
  tagsLabel
} from '@shared/modeltags'
import { resolveModelChoice, type Task } from '@shared/tasks'
import { useEffect, useState } from 'react'
import { rpc, type FleetEntry } from '../../lib/daemon'
import { effortLabel, modelLabel } from '../../lib/modelname'
import { effortLookupModel, filedReassignEffort } from '../../lib/taskview'
import type { PillOption } from '../Pill'

export function initialSelectedModel(
  model?: string,
  modelPolicy?: 'auto' | 'inherit' | 'smart',
  modelTags?: readonly string[]
): string {
  if (model) return model
  if (modelPolicy === 'smart') return '__smart__'
  if (modelPolicy === 'auto') return '__auto__'
  // ⛔ A tag requirement is filed without a policy (the composer never stores `'auto'`), and it is
  // still Auto — not the account's default.
  if (modelTags && modelTags.length > 0 && modelPolicy !== 'inherit') return '__auto__'
  return ''
}

/** The tags this particular account can honour for Auto Model. Kept pure for L1 coverage. */
export function availableAutoTags(
  worker: { modelRoutes?: ModelRoute[] | null; defaultEffort?: string | null } | null,
  inheritedModel: string | null
): string[] {
  return routableTags(worker, inheritedModel)
}

/**
 * The requirement `tags` asks for that the selected account cannot honour, or null.
 *
 * ⛔ **No account selected is not an account with no routes (t899).** On an Auto-worker task the
 * scheduler picks the account, so there is no table to test the tags against; treating "no worker" as
 * "no route" made *Auto Model (Med)* read as unrunnable on a task that was filed with it and had run
 * on a Med row. ⚠️ All of them on one pair: `High` and `Audio` each on the table, but on two pairs,
 * is not a route.
 */
export function unavailableAutoTags(
  model: string,
  tags: readonly string[],
  worker: { modelRoutes?: ModelRoute[] | null; defaultEffort?: string | null } | null,
  inheritedModel: string | null
): string[] | null {
  if (!worker || !model.startsWith('__auto__') || tags.length === 0) return null
  return tagsRoutable(worker, tags, inheritedModel) ? null : [...tags]
}

/**
 * What the task is on *now*: the latest run's account, the model it answered with, and the effort
 * its session observed. Null until something has run.
 */
export interface CurrentAssignment {
  workerId: string
  model: string | null
  effort: string | null
}

/**
 * The words on the three pills.
 *
 * ⛔ **A pin of "Auto" is not what the task is on.** Once a run has happened the scheduler has made
 * its choice, and a pill reading *Auto model* under a thread whose run said Opus hides the one fact
 * the row is there for (t674). Where the selection is untouched and the pin leaves a field to the
 * scheduler, the pill names what the latest run actually used — but only while the selected account
 * *is* that run's account: a reassignment to another account that has not started yet has no
 * current model, and borrowing the previous account's would be a claim about the wrong CLI.
 */
export function pillLabels(input: {
  workerId: string
  model: string
  effort: string
  changed: boolean
  worker: { label: string; defaultEffort?: string | null } | null
  inheritedLabel: string
  /** The resolved account default model when a concrete worker is pinned with `inherit`. */
  inheritedModel?: string | null
  current: CurrentAssignment | null
  currentWorkerLabel: string | null
  invalidConcreteModel?: boolean
  /** The selected Auto tags have no pair on the selected account. */
  invalidAutoTags?: boolean
  /** True when the displayed model declares no effort levels (or is an orchestrator model). */
  modelHasNoEffort?: boolean
  tags?: readonly string[]
  smartRouteTier?: string | null
  /** Optional model label resolver (e.g. for live renamed custom orchestrator presets). */
  modelName?: (id: string) => string | null
}): {
  workerLabel: string
  modelLabel: string
  effortLabel: string
  currentEffort: boolean
  showEffort: boolean
  noEffort: boolean
  selectedWorkerId: string
} {
  const { workerId, model, effort, worker, current } = input
  const formatModel = (id: string): string => (input.modelName ?? modelLabel)(id) ?? id
  const onCurrent =
    !input.changed && !!current && (!workerId || workerId === current.workerId)
  const isConcretePin = Boolean(model) && model !== '__inherit__' && !model.startsWith('__auto__')
  const isInheritWithDefault =
    Boolean(workerId) && !isConcretePin && !model.startsWith('__auto__') && Boolean(input.inheritedModel)
  const schedulerChosenModel = !isConcretePin && !isInheritWithDefault
  const showingCurrentRunModel = onCurrent && schedulerChosenModel && Boolean(current?.model)
  const isSmart = model === '__smart__'
  const displayedModel = showingCurrentRunModel
    ? (current?.model ?? null)
    : isConcretePin
      ? model
      : isInheritWithDefault
        ? (input.inheritedModel ?? null)
        : null
  const noEffort = Boolean(input.modelHasNoEffort || isOrchestratorModelId(displayedModel))
  const defaultEffort = worker?.defaultEffort
    ? `Auto effort (${effortLabel(worker.defaultEffort) ?? worker.defaultEffort})`
    : 'Auto effort'
  const onCurrentModel =
    onCurrent && (!current?.model || (displayedModel !== null && displayedModel === current.model))
  const currentEffort = showingCurrentRunModel
    ? !noEffort && Boolean(current?.effort)
    : !noEffort && onCurrentModel && !effort && Boolean(current?.effort)
  const selectedWorkerId =
    onCurrent && !workerId && current?.workerId ? current.workerId : workerId
  return {
    workerLabel: worker
      ? worker.label
      : onCurrent && input.currentWorkerLabel
        ? input.currentWorkerLabel
        : 'Auto worker',
    modelLabel:
      showingCurrentRunModel && current?.model
        ? formatModel(current.model)
        : input.invalidAutoTags
          ? 'Choose another model'
        : input.invalidConcreteModel
          ? `Invalid model: ${formatModel(model)}`
        : isSmart
          ? input.smartRouteTier && !input.changed
            ? `Smart Route · ${input.smartRouteTier}`
            : 'Smart Route'
        : model.startsWith('__auto__') || (!workerId && !model && Boolean(input.tags && input.tags.length > 0))
          ? input.tags && input.tags.length > 0
            ? `Auto Model · ${tagsLabel(input.tags)}`
            : 'Auto Model'
        : !workerId
          ? model && model !== '__inherit__'
            ? formatModel(model)
            : 'Auto model'
          : !model || model === '__inherit__'
            ? input.inheritedLabel
            : formatModel(model),
    effortLabel: noEffort
      ? defaultEffort
      : showingCurrentRunModel
        ? current?.effort
          ? (effortLabel(current.effort) ?? current.effort)
          : defaultEffort
        : effort
          ? (effortLabel(effort) ?? effort)
          : currentEffort && current?.effort
            ? (effortLabel(current.effort) ?? current.effort)
            : defaultEffort,
    currentEffort,
    showEffort: showingCurrentRunModel ? currentEffort : !noEffort && Boolean(effort || currentEffort),
    noEffort,
    selectedWorkerId
  }
}

export { nextTagsForAutoTier, orderedAutoTierTags }

/** Build the exact `task.setWorker` RPC payload for a Reassign selection. */
export function reassignApplyPayload(input: {
  taskId: string
  workerId: string
  model: string
  tags: readonly string[]
  filedEffort: string | null
}): {
  id: string
  workerId: string | null
  model?: string | null
  modelPolicy?: 'auto' | 'inherit' | 'smart' | null
  modelTags?: string[]
  effort?: string | null
} {
  const { taskId, workerId, model, tags, filedEffort } = input
  if (model === '__smart__') {
    return {
      id: taskId,
      workerId: null,
      modelPolicy: 'smart',
      modelTags: []
    }
  }
  const isAuto = model.startsWith('__auto__')
  const modelPolicy = isAuto ? 'auto' : !model || model === '__inherit__' ? 'inherit' : null
  const modelTags = isAuto ? [...tags] : []
  const pinned = isAuto || model === '__inherit__' ? null : model || null
  return {
    id: taskId,
    workerId: workerId || null,
    ...(workerId ? { model: pinned, modelPolicy, modelTags, effort: filedEffort } : { modelTags: [...tags] })
  }
}

export function taskRouteOptions({ fleet, options, workerId, tags, onAutoTags, smartRouteEnabled = false, alreadySmartRouted = false }: {
  fleet: FleetEntry[]
  options: ModelOptions[]
  workerId: string
  tags: readonly string[]
  onAutoTags: (tags: string[]) => void
  smartRouteEnabled?: boolean
  alreadySmartRouted?: boolean
}): ModelEffortOption[] {
  const entry = fleet.find(({ worker }) => worker.id === workerId)
  const account = entry?.worker
  const catalog = workerModelCatalog(options, account)
  const defaultModel = resolveModelChoice(null, account ?? null, catalog?.selectableEffort ?? false, entry?.quota).model
  const concrete = modelChoices(catalog).map((option) => ({
    ...option,
    label: account?.orchestratorPresets?.find((preset) => preset.id === option.value)?.label ?? option.label
  }))
  const defaultLabel = Object.values(account?.defaultModels ?? {}).filter(Boolean).length > 1
    ? 'Auto-balance'
    : concrete.find((option) => option.value === defaultModel)?.label ?? modelLabel(defaultModel)
  return [
    ...(!account && (smartRouteEnabled || alreadySmartRouted)
      ? [{
          value: '__smart__',
          label: alreadySmartRouted ? 'Re-route (Smart)' : 'Smart Route',
          hint: 'Judgment model picks the Auto tier from rules and live quota'
        }]
      : []),
    {
      value: '__auto__',
      label: 'Auto Model',
      hint: account ? 'Scheduler chooses the model on this account' : 'Scheduler chooses the account and model',
      autoTags: {
        available: account
          ? availableAutoTags(account, defaultModel)
          : fleetTags(fleet.filter(({ worker }) => worker.enabled && canWork(worker.role)).map(({ worker }) => worker)),
        selected: tags,
        onChange: onAutoTags
      }
    },
    ...(account ? [
      {
        value: '',
        label: defaultLabel ? `Account default (${defaultLabel})` : 'Account default',
        effortLevels: modelEfforts(catalog, defaultModel)
      },
      ...concrete
    ] : [])
  ]
}

export interface ReassignChoice {
  workerId: string
  model: string
  effort: string
  /** What `apply` would file for effort: `effort`, unless it is a level an Auto choice is not offering. */
  filedEffort: string | null
  /**
   * The worker shown as selected by the worker pill's dropdown menu. Matches `workerId` when explicitly
   * chosen or pinned, or the latest run's worker when left to the scheduler (`onCurrent`).
   */
  selectedWorkerId: string
  /** The selection differs from what the task is pinned to now. */
  changed: boolean
  chooseRoute: (route: WorkerModelChoice) => void
  reset: () => void
  /** Writes the selection as the task's pin, in one RPC. Does not start a run. */
  apply: () => Promise<void>
  workerOptions: PillOption[]
  routeOptionsFor: (workerId: string) => ModelEffortOption[]
  workerLabel: string
  modelLabel: string
  effortLabel: string
  /** The effort pill names the latest run's effort, which is worth showing even with no list to pick from. */
  currentEffort: boolean
  /** True when the closed model pill should show an effort suffix paired with its displayed model. */
  showEffort: boolean
  /** True when the displayed model has no effort levels (or is an orchestrator model). */
  noEffort: boolean
  /** A previously selected Auto tag requirement cannot run on the newly picked account. */
  invalidModelMessage: string | null
  tags: string[]
  /** Whether the selection is currently router-chosen (Auto Model). */
  showsTags: boolean
}

export function useReassignChoice(
  task: Task,
  fleet: FleetEntry[],
  options: ModelOptions[],
  current: CurrentAssignment | null = null,
  smartRouteEnabled = false
): ReassignChoice {
  const c = task.constraints
  const pinnedModel = initialSelectedModel(c.model, c.modelPolicy, c.modelTags)
  const pinnedTags = pinnedModel === '__auto__' ? (c.modelTags ?? []) : []
  const pinnedTagsKey = pinnedTags.join('\u0000')
  const [workerId, setWorkerId] = useState<string>(c.workerId ?? '')
  const [model, setModel] = useState<string>(pinnedModel)
  const [tags, setTags] = useState<string[]>(pinnedTags)
  const [effort, setEffort] = useState<string>(c.effort ?? '')
  const [userPickedWorker, setUserPickedWorker] = useState(false)

  const reset = (): void => {
    setWorkerId(c.workerId ?? '')
    setModel(pinnedModel)
    setTags(pinnedTags)
    setEffort(c.effort ?? '')
    setUserPickedWorker(false)
  }
  // ⚠️ The pin moved underneath (a write from here, another window, the scheduler): follow it.
  useEffect(() => {
    setWorkerId(c.workerId ?? '')
    setModel(pinnedModel)
    setTags(pinnedTags)
    setEffort(c.effort ?? '')
    setUserPickedWorker(false)
    // eslint-disable-next-line react-hooks/exhaustive-deps -- pinnedTags is derived from pinnedTagsKey
  }, [c.workerId, pinnedModel, pinnedTagsKey, c.effort])

  const entry = fleet.find((e) => e.worker.id === workerId) ?? null
  const worker = entry?.worker ?? null
  const adapter = workerModelCatalog(options, worker)
  const offeredModels = adapter?.models ?? []
  const canSetEffort = adapter?.selectableEffort ?? false
  const inheritedModel = resolveModelChoice(null, worker, canSetEffort, entry?.quota).model
  const unavailableTags = unavailableAutoTags(model, tags, worker, inheritedModel)
  const isInvalidConcreteModel = Boolean(
    model &&
    !model.startsWith('__auto__') &&
    model !== '__inherit__' &&
    offeredModels.length > 0 &&
    !offeredModels.some((m) => m.id === model)
  )
  const offeredEfforts = canSetEffort
    ? (offeredModels.find((m) => m.id === effortLookupModel(model, inheritedModel))?.effortLevels ?? [])
    : []

  const workerChanged =
    workerId !== (c.workerId ?? '') ||
    (userPickedWorker && !workerId && !!current?.workerId && current.workerId !== (c.workerId ?? ''))
  const smartRerouteRequested = userPickedWorker && model === '__smart__' && Boolean(c.smartRoute)
  const changed =
    workerChanged ||
    smartRerouteRequested ||
    model !== pinnedModel ||
    (model === '__auto__' && !sameTags(tags, pinnedTags)) ||
    effort !== (c.effort ?? '')
  const filedEffort = filedReassignEffort(model, effort, offeredEfforts)

  const chooseRoute = (next: WorkerModelChoice, nextTags: string[] = []): void => {
    setUserPickedWorker(true)
    setWorkerId(next.workerId)
    setModel(next.model)
    setEffort(next.effort ?? '')
    setTags(nextTags)
  }

  const apply = async (): Promise<void> => {
    if (unavailableTags) throw new Error('choose other tags or another model before reassigning')
    if (isInvalidConcreteModel) throw new Error('choose another model before reassigning')
    // ⛔ One write. The scheduler can dispatch after the worker write, so a following model write
    // is too late — it was how an explicit Opus reassignment resumed on the account's Haiku default.
    await rpc(
      'task.setWorker',
      reassignApplyPayload({ taskId: task.id, workerId, model, tags, filedEffort })
    )
  }

  // Prefer live `fleet` preset labels first so renaming a custom orchestrator preset updates an
  // already-open thread pill and menu immediately, even before `model.options` is re-fetched.
  const resolveName = (id: string): string | null => {
    const livePreset =
      worker?.orchestratorPresets?.find((p) => p.id === id)?.label ??
      fleet.flatMap((e) => e.worker.orchestratorPresets ?? []).find((p) => p.id === id)?.label
    if (livePreset) return livePreset
    const optLabel =
      offeredModels.find((m) => m.id === id)?.label ??
      options.flatMap((o) => o.models).find((m) => m.id === id)?.label
    if (optLabel) return optLabel
    return modelLabel(id)
  }

  const inheritedLabel = inheritedModel ? (resolveName(inheritedModel) ?? inheritedModel) : 'CLI default model'
  const onCurrent = !changed && !!current && (!workerId || workerId === current.workerId)
  const isConcretePin = Boolean(model) && model !== '__inherit__' && !model.startsWith('__auto__')
  const isInheritWithDefault =
    Boolean(workerId) && !isConcretePin && !model.startsWith('__auto__') && Boolean(inheritedModel)
  const showingCurrentRunModel =
    onCurrent && !isConcretePin && !isInheritWithDefault && Boolean(current?.model)
  const displayedModel = showingCurrentRunModel
    ? (current?.model ?? null)
    : isConcretePin
      ? model
      : !model.startsWith('__auto__')
        ? inheritedModel
        : null
  const displayedSpec = displayedModel
    ? (offeredModels.find((m) => m.id === displayedModel) ?? null)
    : null
  const modelHasNoEffort =
    isOrchestratorModelId(displayedModel) ||
    (displayedSpec !== null && displayedSpec.effortLevels.length === 0)
  const labels = pillLabels({
    workerId,
    model,
    effort,
    changed,
    worker,
    inheritedLabel,
    inheritedModel,
    current,
    currentWorkerLabel: current
      ? (fleet.find((e) => e.worker.id === current.workerId)?.worker.label ?? current.workerId.slice(0, 8))
      : null,
    invalidConcreteModel: isInvalidConcreteModel,
    invalidAutoTags: unavailableTags !== null,
    modelHasNoEffort,
    tags,
    smartRouteTier: c.smartRoute?.tier ?? null,
    modelName: resolveName
  })

  const activeWorkers = fleet.filter(({ worker }) => worker.enabled && canWork(worker.role))

  return {
    workerId,
    model,
    effort,
    filedEffort,
    changed,
    chooseRoute,
    reset,
    apply,
    workerOptions: [
      { value: '', label: 'Auto worker', hint: 'Scheduler chooses the account' },
      ...activeWorkers.map(({ worker }) => ({ value: worker.id, label: worker.label, hint: worker.adapterId })),
      ...(workerId && !activeWorkers.some(({ worker }) => worker.id === workerId)
        ? [{ value: workerId, label: labels.workerLabel, hint: 'Unavailable', disabled: true }]
        : [])
    ],
    routeOptionsFor: (id) => taskRouteOptions({
      fleet, options, workerId: id,
      tags: id === workerId && model.startsWith('__auto__') ? tags : [],
      onAutoTags: (next) => chooseRoute({ workerId: id, model: '__auto__' }, next),
      smartRouteEnabled,
      alreadySmartRouted: c.modelPolicy === 'smart'
    }),
    tags,
    showsTags: model.startsWith('__auto__') || (!workerId && (!model || model === '__inherit__')),
    ...labels,
    invalidModelMessage: unavailableTags
      ? `This account has no pair with ${tagsLabel(unavailableTags)} for Auto Model. Choose other tags or another model.`
      : isInvalidConcreteModel
        ? `This account cannot run model '${model}'. Choose another model.`
        : null
  }
}

/** A stopped thread can stage its next assignment and send it with the reply. */
export function AssignPills({
  choice,
  disabled,
  disabledReason,
  extra,
  notices
}: {
  choice: ReassignChoice
  disabled: boolean
  disabledReason?: string
  /** Controls that sit in the same row but are not part of the next-run choice (the Delegate pill). */
  extra?: React.ReactNode
  /** Notices rendered underneath the single-line pill row (for example delegation hints/errors). */
  notices?: React.ReactNode
}): React.JSX.Element {
  const hint = disabled
    ? disabledReason
    : 'Choose who takes the next turn. Send becomes Reassign, and your message goes with it.'
  const cls = choice.changed ? 'compose-assign-pill compose-assign-pill--changed' : 'compose-assign-pill'
  return (
    <div className={`compose-assign${choice.changed ? ' compose-assign--changed' : ''}`}>
      <div className="compose-assign-row">
        <WorkerModelPicker className={cls} ariaLabel="Reassign worker and model"
          choice={{
            workerId: choice.workerId,
            model: choice.model === '__smart__'
              ? '__smart__'
              : !choice.workerId || choice.model.startsWith('__auto__')
                ? '__auto__'
                : choice.model === '__inherit__'
                  ? ''
                  : choice.model,
            effort: choice.effort
          }}
          label={[
            !choice.workerId && choice.selectedWorkerId ? 'Auto' : null,
            choice.workerLabel,
            choice.modelLabel,
            choice.showEffort ? choice.effortLabel : null
          ].filter(Boolean).join(' · ')}
          workers={choice.workerOptions} optionsFor={choice.routeOptionsFor} onChange={choice.chooseRoute}
          title={hint} muted={!choice.workerId} disabled={disabled} notice={choice.invalidModelMessage} />
        {choice.changed && !disabled && (
          <button type="button" className="compose-assign-reset" onClick={choice.reset}>
            undo
          </button>
        )}
        {extra}
      </div>
      {notices}
      {choice.invalidModelMessage && <p className="compose-assign-error" role="alert">{choice.invalidModelMessage}</p>}
    </div>
  )
}
