import { useId, useState } from 'react'
import type { ModelOptions } from '@shared/protocol'
import { isOrchestratorModelId } from '@shared/orchestrator'
import { effortLabel, modelLabel } from '../lib/modelname'
import { ModelEffortMenu, type ModelEffortOption } from './ModelEffortPicker'
import { Pill, type PillOption } from './Pill'
import { TriangleDownIcon } from './UiIcons'

export interface WorkerModelChoice {
  workerId: string
  model: string
  effort?: string | null
}

export function workerModelCatalog(catalogs: readonly ModelOptions[], worker?: { id: string; adapterId: string } | null): ModelOptions | undefined {
  if (!worker) return undefined
  return catalogs.find((catalog) => catalog.workerId === worker.id) ??
    catalogs.find((catalog) => catalog.adapterId === worker.adapterId && !catalog.workerId)
}

export function modelChoices(catalog: ModelOptions | undefined): ModelEffortOption[] {
  return (catalog?.models ?? []).map((model) => ({
    value: model.id,
    label: model.label ?? modelLabel(model.id) ?? model.id,
    hint: model.detail,
    effortLevels: modelEfforts(catalog, model.id)
  }))
}

export function modelEfforts(catalog: ModelOptions | undefined, model: string | null): readonly string[] {
  return catalog?.selectableEffort && !isOrchestratorModelId(model)
    ? (catalog.models.find((option) => option.id === model)?.effortLevels ?? [])
    : []
}

export function workerModelLabel(workers: readonly PillOption[], choice: WorkerModelChoice, model?: string, effort = choice.effort): string {
  const worker = workers.find((option) => option.value === choice.workerId)?.label
  return [worker, model, effortLabel(effort)].filter(Boolean).join(' · ')
}

interface PickerProps {
  workers: readonly PillOption[]
  optionsFor: (workerId: string) => ModelEffortOption[]
  choice: WorkerModelChoice
  onChange: (choice: WorkerModelChoice) => void
  label: string
  ariaLabel?: string
  title?: string
  disabled?: boolean
  muted?: boolean
  align?: 'left' | 'right'
  className?: string
  notice?: string | null
}

function WorkerModelMenu({ workers, optionsFor, choice, onChange, ariaLabel, notice, close }: PickerProps & { close: () => void }): React.JSX.Element {
  const [browsing, setBrowsing] = useState(() =>
    workers.find((worker) => worker.value === choice.workerId && !worker.disabled)?.value ??
      workers.find((worker) => !worker.disabled)?.value
  )
  const workerHeading = useId()
  const selected = workers.find((worker) => worker.value === browsing && !worker.disabled)
  const modelsHeading = selected?.value ? 'Model' : 'Routing'

  return <section className="worker-model-menu" role="dialog" aria-label={ariaLabel}>
    <div className="worker-model-header">{ariaLabel}</div>
    {notice && <div className="worker-model-notice" role="status">{notice}</div>}
    <div className="worker-model-body">
      <div className="worker-model-workers" role="group" aria-labelledby={workerHeading}>
        <div className="worker-model-heading" id={workerHeading}>Worker</div>
        {workers.map((worker) => <button key={worker.value} type="button"
          className={`pill-option${worker.value === browsing ? ' pill-option--on' : ''}`}
          data-picker-focus={worker.value === browsing ? '' : undefined}
          aria-pressed={worker.value === browsing}
          disabled={worker.disabled}
          onClick={() => setBrowsing(worker.value)}>
          <span className="pill-option-text">
            <span>{worker.label}</span>
            {worker.hint && <span className="pill-option-hint">{worker.hint}</span>}
          </span>
          {worker.value === choice.workerId && <span aria-label="Current worker">✓</span>}
        </button>)}
        {!workers.length && <div className="worker-model-heading">No workers available</div>}
      </div>
      {selected && <div className="worker-model-models">
        <div className="worker-model-heading">{modelsHeading}</div>
        <ModelEffortMenu key={selected.value} options={optionsFor(selected.value)}
          value={selected.value === choice.workerId ? choice.model : null}
          effort={selected.value === choice.workerId ? choice.effort : null}
          focusOnOpen={false} previewSubmenu={false} ariaLabel={modelsHeading} onClose={close}
          onPick={(model, effort) => {
            onChange({ workerId: selected.value, model, effort })
            close()
          }} />
      </div>}
    </div>
  </section>
}

/** Browsing stays inside the menu. A model or routing choice applies the whole assignment. */
export function WorkerModelPicker(props: PickerProps): React.JSX.Element {
  const { label, ariaLabel = 'Worker and model', title, disabled, muted, align, className } = props
  return <Pill className={`model-effort-picker worker-model-picker${className ? ` ${className}` : ''}`}
    menuClassName="worker-model-popover" align={align}
    ariaLabel={`${ariaLabel}: ${label}`} popupRole="dialog" initialFocus="[data-picker-focus]"
    title={title ? `${label}\n${title}` : label} disabled={disabled} muted={muted}
    label={<><span>{label}</span><TriangleDownIcon className="model-picker-caret" /></>}
    menu={(close) => <WorkerModelMenu {...props} ariaLabel={ariaLabel} close={close} />} />
}
