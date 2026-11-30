/** The RPC types, the request context, and the validators every domain shares. */
import type { RpcMethod, RpcParams, RpcResult, Worker } from '@shared/protocol.js'
import { canWork } from '@shared/protocol.js'
import { checkTags, inferredTags, tagsFromLegacyClass, tagsLabel, withExclusiveTier } from '@shared/modeltags.js'
import { modelOffered, notOffered, routeLabel, type ModelRoute } from '@shared/modelroutes.js'
import { isOrchestratorModelId, isOrchestratorPresetId, type OrchestratorPreset } from '@shared/orchestrator.js'
import type { ChildDefaults, Task, TaskConstraints } from '@shared/tasks.js'
import { windowsForPool } from '@shared/tasks.js'
import { adapter } from '../adapters/index.js'
import { listWorkers, requireWorker, modelRoutingActive, routableCandidatesFor, routableModelsFor } from '../workers.js'
import { accountUnavailability } from '../eligibility.js'
import { dispatchCountsByPair } from '../routingdecisions.js'
import type { ModelReport, ModelReportRow, VelocityReport } from '@shared/routing.js'
import { paceFactors, paceFor, paceValue } from '../pace.js'
import { qualityReport } from '../quality.js'
import { weights, WEIGHT_FORMULAS } from '../objective.js'
import { lastQuota } from '../quota.js'
import { benchmarkPrior, benchmarkTable } from '../benchmarks.js'
import { fitnessFor } from '../fitness.js'
import { sessionsForWorker } from '../sessions.js'
import { costModel } from '../costmodel.js'
import { addMessage, getTask, promoteDraft, requireTask, setStatus, updateTask } from '../tasks.js'
import { enqueueConsult } from '../controller.js'
import { gateQuestion, riskOf } from '../judgment.js'
import { estimateTask } from '../estimator.js'
import { DEFAULT_OBJECTIVE } from '../objective.js'
import { settings } from '../settings.js'

export type Handler<M extends RpcMethod> = (params: RpcParams<M>) => RpcResult<M> | Promise<RpcResult<M>>
export type Api = { [M in RpcMethod]: Handler<M> }

/**
 * The prerequisites of a task, as rows rather than ids, with deleted ones dropped.
 *
 * ⚠️ Shared by `task.get` and the two edge methods so the pane redraws from exactly what the detail
 * fetch would have given it. A list assembled twice is a list that disagrees with itself.
 */
export function dependenciesFor(taskId: string): Task[] {
  const task = getTask(taskId)
  if (!task) return []
  return (task.dependsOn || [])
    .map((id) => getTask(id))
    .filter((t): t is Task => !!t && t.deletedAt === null)
}

/** "26825 minutes" is technically true and useless. Say it the way a person would. */
export function describeAge(ms: number): string {
  const minutes = Math.round(ms / 60000)
  if (minutes < 90) return `${minutes} minutes`
  const hours = Math.round(minutes / 60)
  return hours < 48 ? `${hours} hours` : `${Math.round(hours / 24)} days`
}

/**
 * Decide what happens to a task an agent just filed.
 *
 * ⛔ The rule-based assessment is what runs on every filing, and it is free. Only what it returns as
 * `controller` costs a turn - the point of a gate is to contain task explosion, not to add a turn to
 * every instance of it. Plan §7.2.
 */
export function admitAgentTask(taskId: string): void {
  const task = requireTask(taskId)
  const risk = riskOf(task)

  if (risk.gate === 'auto') {
    addMessage(task.id, 'system', 'Admitted automatically', null, [], { detail: `${risk.why}.` })
    promoteDraft(task.id)
    return
  }
  if (risk.gate === 'human') {
    addMessage(task.id, 'system', 'Held for you', null, [], { detail: `${risk.why}.` })
    updateTask(task.id, { assigneeHint: 'human' })
    setStatus(task.id, 'awaiting_human', {
      assignee: 'human',
      holdReason: `an agent filed this and it needs your decision: ${risk.why}`
    })
    return
  }
  if (risk.gate === 'draft') {
    addMessage(task.id, 'system', 'Held as a draft for review', null, [], {
      detail: `${risk.why}. Review and file the task when ready.`
    })
    return
  }

  addMessage(task.id, 'system', 'Held for the controller to review', null, [], { detail: `${risk.why}.` })
  // ⚠️ It stays a draft while the question is open. A draft dispatches nothing and holds nothing, so
  // the cost of waiting - including waiting forever, if there is no controller - is only time.
  enqueueConsult({ kind: 'gate', subjectId: task.id, question: gateQuestion(task, risk.why) })
}

export interface ApiContext {
  version: string
  startedAt: number
  port: number
}

/**
 * Is this account's default model — and effort, where it has one — something its CLI could run?
 *
 * ⚠️ `null` is always allowed and never checked: it means "let the CLI pick", which is the state
 * every worker ships in and the one the operator returns to by clearing the box.
 */
export function checkWorkerDefaults(
  adapterId: string,
  patch: {
    defaultModel?: string | null
    gradingModel?: string | null
    summarisingModel?: string | null
    summarisingEffort?: string | null
    gradingEffort?: string | null
    defaultEffort?: string | null
    defaultModels?: Record<string, string | null> | null
    modelRoutes?: ModelRoute[] | null
    orchestratorPresets?: OrchestratorPreset[] | null
    judgmentModel?: string | null
    judgmentEffort?: string | null
  }
): void {
  const info = adapter(adapterId).info
  const cm = costModel(info.policy.costModelId)
  // An adapter whose models are its server's takes any id under its prefix; a bare name is the
  // old mistake (a cloud model's id, or a file name without the namespace) and says so.
  const prefix = cm.dynamicModelPrefix()
  const refused = (m: string): Error =>
    new Error(
      prefix && !m.startsWith(prefix)
        ? `'${m}' is not how ${info.label} names a model: it is '${prefix}<id the server reports>' — probe the worker to see them`
        : `'${m}' is not a model ${info.label} can be priced for`
    )

  const pendingPresets = new Map<string, { effort_levels: string[]; pool?: string }>()
  if (patch.orchestratorPresets !== undefined && patch.orchestratorPresets !== null) {
    if (patch.orchestratorPresets.length > 0 && !info.capabilities.customOrchestrator) {
      throw new Error(`${info.label} does not support custom orchestrator presets`)
    }
    const seen = new Set<string>()
    for (const p of patch.orchestratorPresets) {
      const id = typeof p?.id === 'string' ? p.id.trim() : ''
      if (!isOrchestratorPresetId(id)) {
        throw new Error(`custom orchestrator preset id '${id}' must start with 'orchestrator:'`)
      }
      if (seen.has(id)) throw new Error(`custom orchestrator preset '${id}' is listed twice`)
      seen.add(id)
      const label = typeof p.label === 'string' ? p.label.trim() : ''
      if (!label || label.length > 80) {
        throw new Error(`custom orchestrator preset '${id}' needs a name (1–80 characters)`)
      }
      const plannerModel = typeof p.plannerModel === 'string' ? p.plannerModel.trim() : ''
      const executorModel = typeof p.executorModel === 'string' ? p.executorModel.trim() : ''
      if (!plannerModel || isOrchestratorModelId(plannerModel)) {
        throw new Error(`preset '${label}' needs a non-orchestrator planner model`)
      }
      if (!executorModel || isOrchestratorModelId(executorModel)) {
        throw new Error(`preset '${label}' needs a non-orchestrator executor model`)
      }
      const plannerSpec = cm.modelSpec(plannerModel)
      if (!plannerSpec) throw refused(plannerModel)
      const executorSpec = cm.modelSpec(executorModel)
      if (!executorSpec) throw refused(executorModel)
      if (p.plannerEffort) {
        if (!info.capabilities.selectableEffort) {
          throw new Error(`${info.label} takes no effort flag, so '${plannerModel}' has no effort to set`)
        }
        if (Array.isArray(plannerSpec.effort_levels) && !plannerSpec.effort_levels.includes(p.plannerEffort)) {
          throw new Error(`'${plannerModel}' has no effort level '${p.plannerEffort}'`)
        }
      }
      if (p.executorEffort) {
        if (!info.capabilities.selectableEffort) {
          throw new Error(`${info.label} takes no effort flag, so '${executorModel}' has no effort to set`)
        }
        if (Array.isArray(executorSpec.effort_levels) && !executorSpec.effort_levels.includes(p.executorEffort)) {
          throw new Error(`'${executorModel}' has no effort level '${p.executorEffort}'`)
        }
      }
      const pool = plannerSpec.pool ?? executorSpec.pool
      pendingPresets.set(id, { effort_levels: [], ...(pool ? { pool } : {}) })
    }
  }

  const specOf = (m: string) => pendingPresets.get(m) ?? cm.modelSpec(m)

  if (patch.defaultModel && !specOf(patch.defaultModel)) throw refused(patch.defaultModel)
  if (patch.gradingModel && !specOf(patch.gradingModel)) throw refused(patch.gradingModel)
  if (patch.summarisingModel && !specOf(patch.summarisingModel)) throw refused(patch.summarisingModel)

  if (patch.defaultModels) {
    for (const [pool, m] of Object.entries(patch.defaultModels)) {
      if (m) {
        const spec = specOf(m)
        if (!spec) throw refused(m)
        const matchesPool =
          spec.pool === pool ||
          (pool === 'claude' && (spec.pool === 'claude' || spec.pool === 'gpt'))
        if (spec.pool && !matchesPool) {
          throw new Error(`'${m}' does not belong to pool '${pool}'`)
        }
      }
    }
  }

  if (patch.modelRoutes) {
    const seen = new Set<string>()
    for (const r of patch.modelRoutes) {
      // ⛔ The same rule `'model.options'` documents: a model that can be chosen is one that can be
      // priced, gated and estimated for. A row the cost model does not declare is refused on write,
      // never stored — `routableCandidatesFor` and the scorer both trust that every row is legal.
      const spec = specOf(r.model)
      if (!spec) throw refused(r.model)
      // ⛔ Tags are bounded at the door: an over-long tag is refused, never truncated into another tag.
      // An old window still sends `modelClass` on a row (`null` = the built-in): read as its one tag.
      const legacy = (r as { modelClass?: string | null }).modelClass
      delete (r as { modelClass?: unknown }).modelClass
      if (r.tags === undefined && legacy !== undefined) {
        r.tags = legacy === null ? inferredTags(r.model) : tagsFromLegacyClass(legacy)
      }
      r.tags = checkTags(r.tags, `tags for model '${r.model}'`)
      if (r.effort) {
        if (!info.capabilities.selectableEffort) {
          throw new Error(`${info.label} takes no effort flag, so '${r.model}' has no effort to set`)
        }
        if (Array.isArray(spec.effort_levels) && !spec.effort_levels.includes(r.effort)) {
          throw new Error(`'${r.model}' has no effort level '${r.effort}'`)
        }
      }
      // ⚠️ A repeated pair is two rows that can never disagree about anything but their flags, and
      // the table would have no way to tell which one an edit meant.
      const key = `${r.model}:${r.effort ?? ''}`
      if (seen.has(key)) throw new Error(`'${routeLabel(r)}' is listed twice`)
      seen.add(key)
    }
  }

  if (patch.judgmentModel && !specOf(patch.judgmentModel)) throw refused(patch.judgmentModel)
  if (patch.judgmentEffort) {
    if (!info.capabilities.selectableEffort) {
      throw new Error(`${info.label} takes no effort flag, so it has no judgment effort to set`)
    }
    const spec = patch.judgmentModel ? specOf(patch.judgmentModel) : null
    if (!spec) throw new Error('set a judgment model before choosing its effort')
    if (!spec.effort_levels.includes(patch.judgmentEffort)) {
      throw new Error(`'${patch.judgmentModel}' has no effort level '${patch.judgmentEffort}'`)
    }
  }

  if (patch.gradingEffort) {
    if (!info.capabilities.selectableEffort) {
      throw new Error(`${info.label} takes no effort flag, so it has no grading effort to set`)
    }
    const gradingSpec = patch.gradingModel ? specOf(patch.gradingModel) : null
    if (!gradingSpec) {
      throw new Error('set a grading model before choosing its effort')
    }
    if (!gradingSpec.effort_levels.includes(patch.gradingEffort)) {
      throw new Error(`'${patch.gradingModel}' has no effort level '${patch.gradingEffort}'`)
    }
  }

  if (patch.summarisingEffort) {
    if (!info.capabilities.selectableEffort) {
      throw new Error(`${info.label} takes no effort flag, so it has no title-summary effort to set`)
    }
    const summarisingSpec = patch.summarisingModel ? specOf(patch.summarisingModel) : null
    if (!summarisingSpec) throw new Error('set a title-summary model before choosing its effort')
    if (!summarisingSpec.effort_levels.includes(patch.summarisingEffort)) {
      throw new Error(`'${patch.summarisingModel}' has no effort level '${patch.summarisingEffort}'`)
    }
  }

  if (patch.defaultEffort) {
    if (!info.capabilities.selectableEffort) {
      // ⛔ Not "ignored" — measured 2026-08-29, agy *refuses* the flag and the dispatch fails
      // outright, so accepting an effort here would store a value that breaks every run.
      throw new Error(`${info.label} takes no effort flag, so it has no default effort to set`)
    }
    // The effort has to be legal for the model it will be sent with, and that is the default model
    // unless a task overrides both. ⚠️ Checked against the *stored* model only when one is set here;
    // a task that pins a different model is checked again by `checkConstraints` on its own way in.
    const spec = patch.defaultModel ? specOf(patch.defaultModel) : null
    if (spec && !spec.effort_levels.includes(patch.defaultEffort)) {
      throw new Error(`'${patch.defaultModel}' has no effort level '${patch.defaultEffort}'`)
    }
  }
}

/**
 * Every model this task could actually be dispatched on when it pins none of its own.
 *
 * ⚠️ Plural on purpose. A multi-pool account holds one default per pool and the scheduler picks
 * between them at dispatch on live quota, so an effort level has to be legal for *all* of them —
 * validating only the one that happens to win today would let the other pool fail at dispatch.
 */
export function inheritedModels(worker: Worker | null): string[] {
  if (!worker) return []
  const models = Object.values(worker.defaultModels ?? {}).filter(
    (m): m is string => typeof m === 'string' && m.trim() !== ''
  )
  if (worker.defaultModel) models.push(worker.defaultModel)
  return [...new Set(models)]
}

/**
 * Validate the accounts and models a plan's pieces are to be filed with.
 *
 * ⛔ Through `checkConstraints`, never a second copy of the same rules. The Pieces row carries the
 * same three questions the task's own row does — which account, which model, which effort — and two
 * validators for one question is how they drift.
 */
export function checkedChildAccounts(defaults: ChildDefaults): Partial<ChildDefaults> {
  const checked = checkConstraints({
    ...(defaults.workerIds?.length ? { workerIds: defaults.workerIds } : {}),
    ...(defaults.modelsByWorker ? { modelsByWorker: defaults.modelsByWorker } : {}),
    ...(defaults.effortsByWorker ? { effortsByWorker: defaults.effortsByWorker } : {})
  })
  return {
    ...(checked.workerIds ? { workerIds: checked.workerIds } : {}),
    ...(checked.modelsByWorker ? { modelsByWorker: checked.modelsByWorker } : {}),
    ...(checked.effortsByWorker ? { effortsByWorker: checked.effortsByWorker } : {})
  }
}

/**
 * The account a pin may name: one that exists and can take work — and, when `switchedOn`, is enabled.
 *
 * ⛔ `switchedOn` is asked of **filing** (create, plan, debate, update), not of every write. A pin on a disabled or retired account is a task nothing can start. The scheduler's eligibility
 * list refuses it on every tick and, after the standing-hold grace, hands it to a person (t969 ←
 * t986). Saying no here costs the filer one sentence; saying it there costs a task that sat unseen.
 */
function requirePinnableWorker(id: string, switchedOn: boolean): Worker {
  const w = requireWorker(id)
  if (!canWork(w.role)) {
    throw new Error(`${w.label} has role '${w.role}' and cannot be assigned to work tasks`)
  }
  if (switchedOn && w.retiredAt) throw new Error(`${w.label} is retired and cannot be assigned work`)
  if (switchedOn && !w.enabled) throw new Error(`${w.label} is disabled — enable it, or leave the worker on Auto`)
  return w
}

/**
 * Reject a constraint that names something that does not exist, here, at the door.
 *
 * ⛔ Admission is the only cheap place to say no. A bad worker id makes a task that no candidate loop
 * can ever match and that sits in `ready` looking like a scheduling problem; a model the cost model
 * cannot price is one agentyard cannot gate, estimate for or reason about the context window of, and
 * it would surface minutes later as a CLI argument error charged to a real window. `knownModels` in
 * judgment.ts refuses an unpriceable model from the *controller* for exactly these reasons - a person
 * filing a task deserves the same door.
 *
 * ⚠️ The adapter is derived from the pinned worker rather than taken on trust. Two fields that can
 * disagree about which CLI will run this are two fields that will eventually disagree.
 */
export function checkConstraints(c: TaskConstraints, opts: { switchedOn?: boolean } = {}): TaskConstraints {
  const switchedOn = opts.switchedOn === true
  const checked: TaskConstraints = { ...c }

  // ⛔ One requirement shape past this door. `modelClass` (one of three) is still *read* — an old
  // window, an agent's saved call, a script — and becomes one tag; nothing downstream sees it.
  const legacyClass = (checked as { modelClass?: string | null }).modelClass
  delete (checked as { modelClass?: unknown }).modelClass
  const tags = withExclusiveTier(checkTags(c.modelTags, 'modelTags'))
  const required = tags.length > 0 ? tags : tagsFromLegacyClass(legacyClass)
  if (required.length > 0) checked.modelTags = required
  else delete checked.modelTags

  if (c.workerIds) {
    for (const id of c.workerIds) requirePinnableWorker(id, switchedOn)
  }

  if (c.modelsByWorker) {
    for (const [wId, model] of Object.entries(c.modelsByWorker)) {
      if (!model) continue
      const w = requireWorker(wId)
      const info = adapter(w.adapterId).info
      const cm = costModel(info.policy.costModelId)
      const spec = cm.modelSpec(model)
      if (!spec) {
        throw new Error(`'${model}' is not a model ${info.label} can be priced for`)
      }
      if (!modelOffered(w, model)) throw new Error(notOffered(w, model))
    }
  }

  if (c.effortsByWorker) {
    for (const [wId, effort] of Object.entries(c.effortsByWorker)) {
      if (!effort) continue
      const w = requireWorker(wId)
      const info = adapter(w.adapterId).info
      if (!info.capabilities.selectableEffort) {
        throw new Error(`${info.label} takes no effort flag — effort is set inside the session`)
      }
      const cm = costModel(info.policy.costModelId)
      const model = c.modelsByWorker?.[wId]
      if (model) {
        const spec = cm.modelSpec(model)
        if (spec && !spec.effort_levels.includes(effort)) {
          throw new Error(`'${model}' has no effort level '${effort}'`)
        }
      }
    }
  }

  if (c.pieceConstraints) {
    checked.pieceConstraints = checkConstraints(c.pieceConstraints, opts)
  }

  let worker: Worker | null = null
  if (c.workerId) {
    worker = requirePinnableWorker(c.workerId, switchedOn)
    checked.adapterId = worker.adapterId
  }

  // An Auto tier is a promise about this account's next dispatch, not merely a routing preference.
  // Refuse it at admission when the account has no matching pair: otherwise it waits in the queue
  // forever with no action a scheduler tick can take. The picker makes the same test before it
  // offers a tier, but this is the authoritative boundary for stale windows and API callers.
  if (worker && c.modelPolicy === 'auto' && required.length > 0 && routableCandidatesFor(worker, required).length === 0) {
    throw new Error(`${worker.label} has no Auto Model (${tagsLabel(required)}) route — choose other tags or another model`)
  }

  const adapterId = checked.adapterId
  if (c.model || c.effort) {
    if (!adapterId) {
      // Nothing pins the adapter, so nothing can price the model. ⛔ Dropped rather than guessed:
      // picking a default adapter here would let a model chosen for one CLI be passed to another.
      throw new Error('choose a worker before choosing a model — the model list belongs to its CLI')
    }
    const info = adapter(adapterId).info
    const cm = costModel(info.policy.costModelId)

    if (c.effort && !info.capabilities.selectableEffort) {
      throw new Error(`${info.label} takes no effort flag — effort is set inside the session`)
    }

    if (c.model) {
      const spec = cm.modelSpec(c.model)
      if (!spec) {
        throw new Error(`'${c.model}' is not a model ${info.label} can be priced for`)
      }
      if (worker && !modelOffered(worker, c.model)) throw new Error(notOffered(worker, c.model))
      if (c.effort && !spec.effort_levels.includes(c.effort)) {
        throw new Error(`'${c.model}' has no effort level '${c.effort}'`)
      }
    } else if (c.effort) {
      // ⭐ Leaving the model on *inherit* is not leaving it unanswered. `resolveModelChoice` falls to
      // the account's own default, which is the model the New Task form names in the inherit option
      // and offers these very effort levels for — so the level is checked against that model rather
      // than refused for naming none. Refusing here made "the usual model, but think harder"
      // unfileable, which is the one combination the resolver exists to support.
      const inherited = inheritedModels(worker)
      if (inherited.length === 0) {
        // Nothing here or on the account names a model, so the CLI picks one at dispatch and no
        // level can be checked against it. ⛔ Still refused: an unverifiable effort flag fails the
        // whole run later rather than this call now.
        throw new Error('an effort level means nothing without a model to apply it to')
      }
      // ⛔ Held to the rule dispatch applies, not a stricter one. A pool default that declares *no*
      // levels takes no effort, and dispatch drops the flag for it (`scheduler.ts`), so it cannot fail
      // the run. Refusing over it made every effort unfileable on an account that keeps such a model
      // in one pool: Antigravity's `claude-sonnet-4-6` beside `gemini-3.8-flash` swallowed a
      // reassignment to *account default (Gemini 3.8 Flash) · High* (t777). A default that lists
      // levels without this one is still refused, and so is an effort no default takes at all.
      let takesEffort = false
      for (const m of inherited) {
        const spec = cm.modelSpec(m)
        if (!spec) {
          throw new Error(`'${m}' is not a model ${info.label} can be priced for`)
        }
        if (spec.effort_levels.length === 0) continue
        if (!spec.effort_levels.includes(c.effort)) {
          throw new Error(`'${m}' has no effort level '${c.effort}'`)
        }
        takesEffort = true
      }
      if (!takesEffort) {
        throw new Error(`'${inherited.join("', '")}' has no effort level '${c.effort}'`)
      }
    }
  }

  return checked
}

/**
 * Who can take work right now, and how fast each account has been measured to work.
 *
 * ⛔ **The two halves are read from the two places that own them**, never re-derived here:
 * availability from `accountUnavailability` — the one shared list of account gates, which work and
 * judgment both read — and pace from `pace.ts`, which is what the `pace` scoring term reads. A third
 * copy of either would be a third answer to a question the scheduler has already answered.
 *
 * ⚠️ Capacity is reported rather than folded into `unavailable`: a worker at its concurrency limit is
 * busy, not unfit, and the two look identical in a single boolean.
 */
export function velocityReport(): VelocityReport {
  const objective = settings().objective ?? DEFAULT_OBJECTIVE
  const factors = paceFactors()
  const w = weights(objective)
  return {
    generatedAt: Date.now(),
    objective,
    paceWeight: w.pace,
    paceFormula: WEIGHT_FORMULAS.pace,
    neutralActiveMs: factors.neutralActiveMs,
    samples: factors.samples,
    workers: listWorkers()
      .filter((worker) => !worker.retiredAt)
      .map((worker) => {
        const measured = paceFor(factors, worker.adapterId, worker.defaultModel)
        const quota = lastQuota(worker.id)
        // ⚠️ The *tightest* applicable window, not the 5h one by name: an account can be fine on its
        // five hours and nearly out of its week, and routing is held by whichever bites first.
        const window =
          quota && !quota.stale
            ? [...quota.windows].sort((a, b) => b.percent - a.percent)[0] ?? null
            : null
        return {
          workerId: worker.id,
          label: worker.label,
          adapterId: worker.adapterId,
          medianActiveMs: measured.medianActiveMs,
          samples: measured.samples,
          factor: measured.factor,
          value: paceValue(measured.factor),
          basis: measured.basis,
          running: sessionsForWorker(worker.id).filter((session) => session.purpose === 'work').length,
          maxConcurrent: worker.maxConcurrent,
          unavailable: accountUnavailability(worker),
          windowPercent: window ? window.percent : null,
          windowLabel: window ? (window.label ?? window.id) : null
        }
      })
  }
}

/**
 * Every (worker, model) pair the fleet could route to, and what fed its `fitness` and `price` terms.
 *
 * ⛔ **Every priced model on every commissioned worker, not only its allowlist.** `routable` is what
 * tells the two apart: an operator deciding whether to *add* a model needs to see its prior and its
 * fitness before it has ever run a task, which is exactly the row an allowlist-only report would omit.
 *
 * ⚠️ `costUsd` is `estimateTask` on a fleet-neutral pseudo-task — `{ estTokens: null, projectId:
 * null }` — the same object shape `overrunFactor` (`estimator.ts`) builds when it has a real task's
 * numbers and nothing else. It answers "what would an average task cost on this pair", never "what
 * would *this* task cost", because there is no task in a table of pairs.
 */
export function modelReport(): ModelReport {
  const objective = settings().objective ?? DEFAULT_OBJECTIVE
  const w = weights(objective)
  const pace = paceFactors()
  const dispatchCounts = dispatchCountsByPair()
  // ⛔ One quality report for the whole table. This loop runs every priced model on every
  // commissioned worker — a hundred-odd rows on a mixed fleet — and `fitnessFor` would otherwise
  // reload the reviews table for each. See its `keys` parameter.
  const qualityKeys = qualityReport().keys
  const rows: ModelReportRow[] = []

  for (const worker of listWorkers()) {
    if (worker.retiredAt) continue
    let ids: string[]
    let cm: ReturnType<typeof costModel>
    try {
      cm = costModel(adapter(worker.adapterId).info.policy.costModelId)
      ids = cm.modelIds()
    } catch {
      continue
    }
    const routable = new Set(routableModelsFor(worker).filter((m): m is string => m !== null))
    const quota = lastQuota(worker.id)

    for (const model of ids) {
      const prior = benchmarkPrior(model)
      const fit = fitnessFor(worker.adapterId, model, qualityKeys)
      const estimate = estimateTask({ estTokens: null, projectId: null } as Task, {
        adapterId: worker.adapterId,
        model
      })
      const paced = paceFor(pace, worker.adapterId, model)
      const pool = cm.modelSpec(model)?.pool ?? null
      const windows = quota && !quota.stale ? windowsForPool(quota.windows, pool) : []
      const worst = windows.reduce<(typeof windows)[number] | null>(
        (max, win) => (!max || win.percent > max.percent ? win : max),
        null
      )
      const counts = dispatchCounts.get(`${worker.id}:${model}`)

      rows.push({
        workerId: worker.id,
        label: worker.label,
        adapterId: worker.adapterId,
        model,
        routable: routable.has(model),
        prior: prior.agentic,
        priorBasis: prior.basis,
        priorSource: prior.source,
        cleanComposite: fit.measured === null ? null : fit.measured * 10,
        cleanSamples: fit.samples,
        fitness: fit.value,
        fitnessBasis: fit.basis,
        costUsd: estimate.usd,
        costConfidence: estimate.usdConfidence,
        paceFactor: paced.samples > 0 ? paced.factor : null,
        paceSamples: paced.samples,
        pool,
        poolPercent: worst ? worst.percent : null,
        dispatches: counts?.dispatches ?? 0,
        explorations: counts?.explorations ?? 0
      })
    }
  }

  return {
    generatedAt: Date.now(),
    objective,
    active: modelRoutingActive(),
    fitnessWeight: w.fitness,
    fitnessFormula: WEIGHT_FORMULAS.fitness,
    priceWeight: w.price,
    priceFormula: WEIGHT_FORMULAS.price,
    rows,
    // ⛔ Shipped with the report, not looked up in the renderer: `benchmarks/*.json` is readable
    // only here, and a prior shown without the leaderboard it came from is exactly the confident
    // unsourced number AGENTS.md forbids.
    benchmarkSources: benchmarkTable().flatMap((file) =>
      (file.sources ?? []).map((src) => ({
        fileId: file.id,
        effectiveFrom: file.effective_from,
        name: src.name,
        url: src.url,
        retrieved: src.retrieved
      }))
    )
  }
}
