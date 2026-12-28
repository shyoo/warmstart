import '../styles/modelpicker.css'
import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import {
  MAX_TAGS,
  cleanTags,
  isTierTag,
  nextTagsForAutoTier,
  orderedAutoTierTags,
  tagDisplay,
  tagKey,
  tagsLabel,
  tierSlug
} from '@shared/modeltags'
import { effortLabel } from '../lib/modelname'
import { Pill, type PillOption } from './Pill'
import { TriangleDownIcon } from './UiIcons'

export type ModelAutoTagsChange =
  | { kind: 'tier'; tier: string | null }
  | { kind: 'feature'; tag: string }

export interface ModelAutoTagsConfig {
  available: readonly string[]
  selected: readonly string[]
  onChange: (nextTags: string[], change: ModelAutoTagsChange) => void
}

export interface ModelEffortOption extends PillOption {
  effortLevels?: readonly string[]
  autoTags?: ModelAutoTagsConfig
}

function hasOptionSubmenu(option: ModelEffortOption): boolean {
  return (option.effortLevels?.length ?? 0) > 0 || option.autoTags !== undefined
}

/** One transaction selects a model and its effort (or Auto Model tier and feature tags). Hover reveals submenus; click and keys do too. */
export function ModelEffortMenu({ options, value, effort, onPick, onClose, ariaLabel, defaultEffort = true, focusOnOpen = true, previewSubmenu = true }: {
  options: ModelEffortOption[]
  value: string | null
  effort?: string | null
  onPick: (model: string, effort: string | null) => void
  onClose?: () => void
  ariaLabel: string
  defaultEffort?: boolean
  focusOnOpen?: boolean
  previewSubmenu?: boolean
}): React.JSX.Element {
  const [active, setActive] = useState<string | null>(() => {
    const current = options.find((o) => o.value === value && !o.disabled)
    return current && hasOptionSubmenu(current) ? current.value : null
  })
  const root = useRef<HTMLDivElement>(null)
  const enterSubmenu = useRef(false)
  const returnToModel = useRef(false)
  const [showDetails, setShowDetails] = useState(false)
  const selected = options.find((o) => o.value === active && !o.disabled)
  const levels = selected?.effortLevels ?? []
  const autoTags = levels.length === 0 ? selected?.autoTags : undefined
  const hasAnySubmenu = options.some(hasOptionSubmenu)
  const openSubmenu = (model: string): void => {
    if (!options.some((option) => option.value === model && hasOptionSubmenu(option))) return
    if (active === model && showDetails) {
      root.current?.querySelector<HTMLButtonElement>('[data-submenu-row]:not(:disabled)')?.focus()
      return
    }
    enterSubmenu.current = true
    setShowDetails(true)
    setActive(model)
  }
  const closeDetails = (): void => {
    returnToModel.current = true
    setShowDetails(false)
  }
  useLayoutEffect(() => {
    if (returnToModel.current) {
      returnToModel.current = false
      const rows = root.current?.querySelectorAll<HTMLButtonElement>('[data-model-row]')
      ;[...(rows ?? [])].find((row) => row.dataset.modelRow === active)?.focus()
    }
    if (!enterSubmenu.current) return
    enterSubmenu.current = false
    root.current?.querySelector<HTMLButtonElement>('[data-submenu-row]:not(:disabled)')?.focus()
  }, [active, showDetails])
  useEffect(() => {
    if (!focusOnOpen) return
    if (root.current?.contains(document.activeElement)) return
    const rows = root.current?.querySelectorAll<HTMLButtonElement>('[data-model-row]:not(:disabled)')
    const current = [...(rows ?? [])].find((row) => row.dataset.modelRow === value)
    ;(current ?? rows?.[0])?.focus()
  }, [value, focusOnOpen])

  const back = <button type="button" className="model-effort-back pill-option" onClick={closeDetails}>‹ Models</button>
  return <div ref={root} className={`model-effort-menu${hasAnySubmenu ? ' model-effort-menu--split' : ''}`}
    data-details={showDetails && !!selected ? '' : undefined} onKeyDown={(e) => {
    const target = e.target as HTMLButtonElement
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp' || e.key === 'Home' || e.key === 'End') {
      const group = target.closest('[role="menu"]')
      const rows = [...(group?.querySelectorAll<HTMLButtonElement>(':is([data-model-row], [data-submenu-row]):not(:disabled)') ?? [])]
      if (!rows.length) return
      e.preventDefault()
      e.stopPropagation()
      const at = rows.indexOf(target)
      const next = e.key === 'Home' ? 0 : e.key === 'End' ? rows.length - 1 : (at + (e.key === 'ArrowDown' ? 1 : -1) + rows.length) % rows.length
      rows[next]?.focus()
    }
    if (e.key === 'ArrowRight' && target.dataset.modelRow !== undefined) {
      e.preventDefault()
      openSubmenu(target.dataset.modelRow)
    }
    if (e.key === 'ArrowLeft' && target.dataset.submenuRow !== undefined) {
      e.preventDefault()
      if (showDetails) closeDetails()
      else {
        const rows = root.current?.querySelectorAll<HTMLButtonElement>('[data-model-row]')
        ;[...(rows ?? [])].find((row) => row.dataset.modelRow === active)?.focus()
      }
    }
  }}>
    <div role="menu" aria-label={ariaLabel} className="model-effort-models">
      {options.map((option) => {
        const hasSubmenu = hasOptionSubmenu(option)
        return <button key={option.value} type="button" role="menuitem"
          data-model-row={option.value} disabled={option.disabled}
          aria-haspopup={hasSubmenu ? 'menu' : undefined}
          aria-expanded={hasSubmenu ? active === option.value : undefined}
          className={`pill-option${value === option.value ? ' pill-option--on' : ''}`}
          onPointerEnter={(event) => {
            if (previewSubmenu && event.pointerType === 'mouse') setActive(option.disabled ? null : option.value)
          }}
          onFocus={() => { if (previewSubmenu) setActive(option.value) }}
          onClick={() => {
            if (hasSubmenu) {
              openSubmenu(option.value)
            } else onPick(option.value, null)
          }}>
          <span className="pill-option-text"><span>{option.label}</span>
            {option.hint && <span className="pill-option-hint">{option.hint}</span>}
          </span>
          <span aria-hidden="true">{value === option.value ? '✓ ' : ''}{hasSubmenu ? '›' : ''}</span>
        </button>
      })}
      {options.length === 0 && <span className="dim">No models available</span>}
    </div>
    {levels.length > 0 && selected && <div role="menu" aria-label={`Effort for ${selected.label}`} className="model-effort-levels">
      {back}
      <div className="dim model-effort-heading">{selected.label}</div>
      {(defaultEffort ? ['', ...levels] : levels).map((level) => <button key={level} type="button"
        role="menuitemradio" aria-checked={value === selected.value && (effort ?? '') === level}
        data-submenu-row={level} data-effort-row={level} className="pill-option" onClick={() => onPick(selected.value, level || null)}>
        {effortLabel(level) ?? 'Default effort'}
        {value === selected.value && (effort ?? '') === level && <span aria-hidden="true">✓</span>}
      </button>)}
    </div>}
    {autoTags && selected && (() => {
      const isSelectedOption = value === selected.value
      const activeTags = isSelectedOption ? autoTags.selected : []
      const selectedTier = activeTags.find(isTierTag) ?? null
      const tiers = orderedAutoTierTags(autoTags.available, activeTags)
      const features = cleanTags([...autoTags.available, ...activeTags]).filter((t) => !isTierTag(t))
      const full = activeTags.length >= MAX_TAGS
      const anyChecked = isSelectedOption && selectedTier === null
      return <div role="menu" aria-label={`Tiers for ${selected.label}`} className="model-effort-levels">
        {back}
        <div className="dim model-effort-heading">{selected.label}</div>
        <button
          type="button"
          role="menuitemradio"
          aria-checked={anyChecked}
          data-submenu-row=""
          data-tier-row=""
          className={`pill-option${anyChecked ? ' pill-option--on' : ''}`}
          onClick={() => {
            autoTags.onChange(nextTagsForAutoTier(activeTags, null), { kind: 'tier', tier: null })
            onClose?.()
          }}
        >
          <span>Any tier</span>
          {anyChecked && <span aria-hidden="true">✓</span>}
        </button>
        {tiers.map((tier) => {
          const checked = isSelectedOption && selectedTier !== null && tagKey(selectedTier) === tagKey(tier)
          return <button
            key={tagKey(tier)}
            type="button"
            role="menuitemradio"
            aria-checked={checked}
            data-submenu-row={tier}
            data-tier-row={tier}
            title={`[${tierSlug(tier)}]`}
            disabled={!checked && full && selectedTier === null}
            className={`pill-option${checked ? ' pill-option--on' : ''}`}
            onClick={() => {
              autoTags.onChange(nextTagsForAutoTier(activeTags, tier), { kind: 'tier', tier })
              onClose?.()
            }}
          >
            <span>{tagDisplay(tier)}</span>
            {checked && <span aria-hidden="true">✓</span>}
          </button>
        })}
        {features.length > 0 && <>
          <div className="dim model-effort-subheading">Feature tags</div>
          {features.map((tag) => {
            const key = tagKey(tag)
            const checked = isSelectedOption && activeTags.some((t) => tagKey(t) === key)
            return <button
              key={key}
              type="button"
              role="menuitemcheckbox"
              aria-checked={checked}
              data-submenu-row={tag}
              data-feature-row={tag}
              disabled={!checked && full}
              className={`pill-option${checked ? ' pill-option--on' : ''}`}
              onClick={() => {
                const next = checked
                  ? activeTags.filter((t) => tagKey(t) !== key)
                  : [...activeTags, tag]
                autoTags.onChange(next, { kind: 'feature', tag })
              }}
            >
              <span className="pill-option-text"><span>{tagDisplay(tag)}</span></span>
              <span className="model-effort-check" aria-hidden="true">{checked ? '✓' : ''}</span>
            </button>
          })}
        </>}
      </div>
    })()}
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
  const selectedOption = options.find((o) => o.value === value)
  const name = label ?? selectedOption?.label ?? value
  const hasAnySubmenu = options.some(hasOptionSubmenu)
  const autoSuffix = selectedOption?.autoTags && selectedOption.autoTags.selected.length > 0
    ? tagsLabel(selectedOption.autoTags.selected)
    : ''
  const suffix = effort ? effortLabel(effort) : autoSuffix
  return <Pill className="model-effort-picker" menuClassName={`model-effort-popover${hasAnySubmenu ? '' : ' model-effort-popover--single'}`} align={align}
    label={
      <>
        <span>{name}{suffix ? ` · ${suffix}` : ''}</span>
        <TriangleDownIcon className="model-picker-caret" />
      </>
    }
    ariaLabel={ariaLabel} disabled={disabled} title={title} muted={muted}
    menu={(close) => <ModelEffortMenu options={options} value={value} effort={effort}
      defaultEffort={defaultEffort} ariaLabel={ariaLabel} onClose={close}
      onPick={(model, level) => { close(); onChange(model, level) }} />}
  />
}
