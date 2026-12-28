import { canWork, type ModelOptions, type RpcResult } from '@shared/protocol'
import { resolveModelChoice } from '@shared/tasks'
import type { ModelEffortOption } from '../../../renderer/src/components/ModelEffortPicker'
import { modelChoices, modelEfforts, workerModelCatalog } from '../../../renderer/src/components/WorkerModelPicker'

type Fleet = RpcResult<'fleet.list'>

export function routingWorkers(fleet: Fleet) {
  return [
    { value: '', label: 'Auto worker', hint: 'Scheduler chooses the account' },
    ...fleet.filter(({ worker }) => worker.enabled && canWork(worker.role))
      .map(({ worker }) => ({ value: worker.id, label: worker.label, hint: worker.adapterId }))
  ]
}

export function routingModels(
  fleet: Fleet,
  catalogs: ModelOptions[],
  workerId: string,
  smartRouteEnabled = false
): ModelEffortOption[] {
  const entry = fleet.find(({ worker }) => worker.id === workerId)
  const catalog = workerModelCatalog(catalogs, entry?.worker)
  const defaultModel = resolveModelChoice(null, entry?.worker ?? null, catalog?.selectableEffort ?? false, entry?.quota).model
  const concrete = modelChoices(catalog)
  const defaultLabel = concrete.find((model) => model.value === defaultModel)?.label ?? defaultModel
  return [
    ...(!workerId && smartRouteEnabled
      ? [{ value: '__smart__', label: 'Smart Route', hint: 'Judgment model picks the Auto tier' }]
      : []),
    { value: '__auto__', label: 'Auto Model', hint: 'Scheduler chooses the model' },
    {
      value: '',
      label: defaultLabel ? `Account default · ${defaultLabel}` : 'Account default',
      effortLevels: modelEfforts(catalog, defaultModel)
    },
    ...concrete
  ]
}
