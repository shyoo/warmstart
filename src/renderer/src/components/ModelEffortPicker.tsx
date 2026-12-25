import '../styles/modelpicker.css'
import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import { effortLabel } from '../lib/modelname'
import { Pill, type PillOption } from './Pill'
import { TriangleDownIcon } from './UiIcons'

export interface ModelEffortOption extends PillOption {
  effortLevels?: readonly string[]
}

/** One transaction selects a model and its effort. Hover reveals levels; click and keys do too. */
export function ModelEffortMenu({ options, value, effort, onPick, ariaLabel, defaultEffort = true }: {
  options: ModelEffortOption[]
  value: string
  effort?: string | null
  onPick: (model: string, effort: string | null) => void
  ariaLabel: string
  defaultEffort?: boolean
}): React.JSX.Element {
  const [active, setActive] = useState<string | null>(null)
  const root = useRef<HTMLDivElement>(null)
  const enterEffort = useRef(false)
  const selected = options.find((o) => o.value === active && !o.disabled)
  const levels = selected?.effortLevels ?? []
  const hasAnyEfforts = options.some((o) => (o.effortLevels?.length ?? 0) > 0)
  const openEfforts = (model: string): void => {
    if (active === model) root.current?.querySelector<HTMLButtonElement>('[data-effort-row]')?.focus()
    else {
      enterEffort.current = true
      setActive(model)
    }
  }
  useLayoutEffect(() => {
    if (!enterEffort.current) return
    enterEffort.current = false
    root.current?.querySelector<HTMLButtonElement>('[data-effort-row]')?.focus()
  }, [active])
  useEffect(() => {
    const rows = root.current?.querySelectorAll<HTMLButtonElement>('[data-model-row]:not(:disabled)')
    const current = [...(rows ?? [])].find((row) => row.dataset.modelRow === value)
    ;(current ?? rows?.[0])?.focus()
  }, [value]) // Opening focuses the current model; hovering never moves keyboard focus.

  return <div ref={root} className={`model-effort-menu${hasAnyEfforts ? ' model-effort-menu--split' : ''}`} onKeyDown={(e) => {
    const target = e.target as HTMLButtonElement
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp' || e.key === 'Home' || e.key === 'End') {
      const group = target.closest('[role="menu"]')
      const rows = [...(group?.querySelectorAll<HTMLButtonElement>('button:not(:disabled)') ?? [])]
      if (!rows.length) return
      e.preventDefault()
      e.stopPropagation()
      const at = rows.indexOf(target)
      const next = e.key === 'Home' ? 0 : e.key === 'End' ? rows.length - 1 : (at + (e.key === 'ArrowDown' ? 1 : -1) + rows.length) % rows.length
      rows[next]?.focus()
    }
    if (e.key === 'ArrowRight' && target.dataset.modelRow !== undefined) {
      e.preventDefault()
      openEfforts(target.dataset.modelRow)
    }
    if (e.key === 'ArrowLeft' && target.dataset.effortRow !== undefined) {
      e.preventDefault()
      const rows = root.current?.querySelectorAll<HTMLButtonElement>('[data-model-row]')
      ;[...(rows ?? [])].find((row) => row.dataset.modelRow === active)?.focus()
    }
  }}>
    <div role="menu" aria-label={ariaLabel} className="model-effort-models">
      {options.map((option) => <button key={option.value} type="button" role="menuitem"
        data-model-row={option.value} disabled={option.disabled}
        aria-haspopup={option.effortLevels?.length ? 'menu' : undefined}
        aria-expanded={option.effortLevels?.length ? active === option.value : undefined}
        className={`pill-option${value === option.value ? ' pill-option--on' : ''}`}
        onMouseEnter={() => setActive(option.disabled ? null : option.value)}
        onFocus={() => setActive(option.value)}
        onClick={() => {
          if (option.effortLevels?.length) {
            openEfforts(option.value)
          } else onPick(option.value, null)
        }}>
        <span className="pill-option-text"><span>{option.label}</span>
          {option.hint && <span className="pill-option-hint">{option.hint}</span>}
        </span>
        <span aria-hidden="true">{value === option.value ? '✓ ' : ''}{option.effortLevels?.length ? '›' : ''}</span>
      </button>)}
      {options.length === 0 && <span className="dim">No models available</span>}
    </div>
    {levels.length > 0 && selected && <div role="menu" aria-label={`Effort for ${selected.label}`} className="model-effort-levels">
      <div className="dim model-effort-heading">{selected.label}</div>
      {(defaultEffort ? ['', ...levels] : levels).map((level) => <button key={level} type="button"
        role="menuitemradio" aria-checked={value === selected.value && (effort ?? '') === level}
        data-effort-row={level} className="pill-option" onClick={() => onPick(selected.value, level || null)}>
        {effortLabel(level) ?? 'Default effort'}
        {value === selected.value && (effort ?? '') === level && <span aria-hidden="true">✓</span>}
      </button>)}
    </div>}
  </div>
}

export function ModelEffortPicker({ options, value, effort, label, onChange, ariaLabel, disabled, title, muted, defaultEffort, align }: {
  options: ModelEffortOption[]
  value: string
  effort?: string | null
  label?: React.ReactNode
  onChange: (model: string, effort: string | null) => void
  ariaLabel: string
  disabled?: boolean
  title?: string
  muted?: boolean
  defaultEffort?: boolean
  align?: 'left' | 'right'
}): React.JSX.Element {
  const name = label ?? options.find((o) => o.value === value)?.label ?? value
  const hasAnyEfforts = options.some((o) => (o.effortLevels?.length ?? 0) > 0)
  return <Pill className="model-effort-picker" menuClassName={`model-effort-popover${hasAnyEfforts ? '' : ' model-effort-popover--single'}`} align={align}
    label={
      <>
        <span>{name}{effort ? ` · ${effortLabel(effort)}` : ''}</span>
        <TriangleDownIcon className="model-picker-caret" />
      </>
    }
    ariaLabel={ariaLabel} disabled={disabled} title={title} muted={muted}
    menu={(close) => <ModelEffortMenu options={options} value={value} effort={effort}
      defaultEffort={defaultEffort} ariaLabel={ariaLabel}
      onPick={(model, level) => { close(); onChange(model, level) }} />}
  />
}
