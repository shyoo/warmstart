import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState, type JSX } from 'react'
import { createPortal } from 'react-dom'
import { menuPosition, type MenuPlacement } from '../lib/menuposition'
import { Working } from '../lib/taskview'
import type { RoutingTab } from './RoutingModel'
import type { StatisticsTab } from './Statistics'

export type UtilityGroup = 'analytics' | 'history' | 'settings'

export type UtilityRoute =
  | { kind: 'analytics'; page: 'routing-model'; tab: RoutingTab }
  | { kind: 'analytics'; page: 'statistics'; tab: StatisticsTab }
  | { kind: 'analytics'; page: 'quality-review'; taskId?: string }
  | { kind: 'history'; page: 'conversations' | 'logs'; taskId?: string }
  | { kind: 'settings'; page: 'workers' | 'auto-model' | 'global' }

export interface WorkerCounts {
  running: number
  active: number
  total: number
}

export const UTILITY_GROUPS: ReadonlyArray<{ id: UtilityGroup; label: string }> = [
  { id: 'analytics', label: 'Analytics' },
  { id: 'history', label: 'History' },
  { id: 'settings', label: 'Settings' }
]

const GROUP_ICONS: Record<UtilityGroup, JSX.Element> = {
  analytics: (
    <>
      <path d="M2 13.5h12" />
      <rect x="3.2" y="8" width="2.2" height="5.5" rx="0.5" />
      <rect x="6.9" y="4.5" width="2.2" height="9" rx="0.5" />
      <rect x="10.6" y="2.5" width="2.2" height="11" rx="0.5" />
    </>
  ),
  history: (
    <>
      <path d="M2.6 8a5.4 5.4 0 1 0 1.4-3.6L2.5 5.8" />
      <path d="M2.5 2.8v3h3" />
      <path d="M8 5.2v3l2 1.2" />
    </>
  ),
  settings: (
    <>
      <circle cx="8" cy="8" r="2.2" />
      <path d="M6.5 1.8h3l.5 1.5 1.3.7 1.5-.4 1.5 2.6-1.1 1.1v1.4l1.1 1.1-1.5 2.6-1.5-.4-1.3.7-.5 1.5h-3L6 12.7l-1.3-.7-1.5.4-1.5-2.6 1.1-1.1V7.3L1.7 6.2l1.5-2.6 1.5.4L6 3.3Z" />
    </>
  )
}

export function SidebarFooterIcon({ group }: { group: UtilityGroup }): JSX.Element {
  return (
    <svg
      className="sidebar-footer-icon"
      viewBox="0 0 16 16"
      width={16}
      height={16}
      fill="none"
      stroke="currentColor"
      strokeWidth={1.4}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      {GROUP_ICONS[group]}
    </svg>
  )
}

export function SidebarFooterMenu({
  group,
  activeKind,
  activePage,
  counts,
  qualityBatchRunning,
  onSelect
}: {
  group: UtilityGroup
  activeKind: string
  activePage?: string
  counts: WorkerCounts
  qualityBatchRunning: boolean
  onSelect: (route: UtilityRoute) => void
}): JSX.Element {
  const label = UTILITY_GROUPS.find((entry) => entry.id === group)?.label ?? group
  const isActive = (kind: UtilityGroup, page: string): boolean =>
    activeKind === kind && activePage === page

  const itemClass = (active: boolean): string =>
    `nav-item sidebar-footer-item${active ? ' nav-item--active' : ''}`

  return (
    <>
      <div className="sidebar-footer-menu-head">{label}</div>
      {group === 'analytics' && (
        <>
          <button
            type="button"
            role="menuitem"
            className={itemClass(isActive('analytics', 'routing-model'))}
            aria-current={isActive('analytics', 'routing-model') ? 'page' : undefined}
            onClick={() => onSelect({ kind: 'analytics', page: 'routing-model', tab: 'overview' })}
          >
            <span>Routing Model</span>
          </button>
          <button
            type="button"
            role="menuitem"
            className={itemClass(isActive('analytics', 'statistics'))}
            aria-current={isActive('analytics', 'statistics') ? 'page' : undefined}
            onClick={() => onSelect({ kind: 'analytics', page: 'statistics', tab: 'price' })}
          >
            <span>Statistics</span>
          </button>
          <button
            type="button"
            role="menuitem"
            className={itemClass(isActive('analytics', 'quality-review'))}
            aria-current={isActive('analytics', 'quality-review') ? 'page' : undefined}
            onClick={() => onSelect({ kind: 'analytics', page: 'quality-review' })}
          >
            <span>Quality Review</span>
            {qualityBatchRunning && <Working />}
          </button>
        </>
      )}
      {group === 'history' && (
        <>
          <button
            type="button"
            role="menuitem"
            className={itemClass(isActive('history', 'conversations'))}
            aria-current={isActive('history', 'conversations') ? 'page' : undefined}
            onClick={() => onSelect({ kind: 'history', page: 'conversations' })}
          >
            <span>Conversations</span>
          </button>
          <button
            type="button"
            role="menuitem"
            className={itemClass(isActive('history', 'logs'))}
            aria-current={isActive('history', 'logs') ? 'page' : undefined}
            onClick={() => onSelect({ kind: 'history', page: 'logs' })}
          >
            <span>Logs</span>
          </button>
        </>
      )}
      {group === 'settings' && (
        <>
          <button
            type="button"
            role="menuitem"
            className={itemClass(isActive('settings', 'workers'))}
            aria-current={isActive('settings', 'workers') ? 'page' : undefined}
            onClick={() => onSelect({ kind: 'settings', page: 'workers' })}
          >
            <span>Workers</span>
            <span
              className="nav-count num"
              title={`${counts.running} running · ${counts.active} active · ${counts.total} total worker${counts.total === 1 ? '' : 's'}`}
            >
              {counts.running}/{counts.active}/{counts.total}
            </span>
          </button>
          <button
            type="button"
            role="menuitem"
            className={itemClass(isActive('settings', 'auto-model'))}
            aria-current={isActive('settings', 'auto-model') ? 'page' : undefined}
            onClick={() => onSelect({ kind: 'settings', page: 'auto-model' })}
          >
            <span>Auto model</span>
          </button>
          <button
            type="button"
            role="menuitem"
            className={itemClass(isActive('settings', 'global'))}
            aria-current={isActive('settings', 'global') ? 'page' : undefined}
            onClick={() => onSelect({ kind: 'settings', page: 'global' })}
          >
            <span>Global</span>
          </button>
        </>
      )}
    </>
  )
}

function buttonTitle(
  group: UtilityGroup,
  counts: WorkerCounts,
  qualityBatchRunning: boolean
): string {
  if (group === 'analytics') {
    return qualityBatchRunning ? 'Analytics (quality review running)' : 'Analytics'
  }
  if (group === 'settings') {
    return `Settings · Workers ${counts.running}/${counts.active}/${counts.total}`
  }
  return 'History'
}

export function SidebarFooter({
  route,
  counts,
  qualityBatchRunning,
  onNavigate
}: {
  route: { kind: string; page?: string }
  counts: WorkerCounts
  qualityBatchRunning: boolean
  onNavigate: (route: UtilityRoute) => void
}): JSX.Element {
  const [openGroup, setOpenGroup] = useState<UtilityGroup | null>(null)
  const [place, setPlace] = useState<MenuPlacement | null>(null)
  const [returnFocusGroup, setReturnFocusGroup] = useState<UtilityGroup | null>(null)
  const footerRef = useRef<HTMLDivElement>(null)
  const buttonRefs = useRef<Record<UtilityGroup, HTMLButtonElement | null>>({
    analytics: null,
    history: null,
    settings: null
  })
  const menuRef = useRef<HTMLDivElement>(null)
  const menuId = useId()

  const closeWithFocus = useCallback((group: UtilityGroup) => {
    setOpenGroup(null)
    setReturnFocusGroup(group)
  }, [])

  const reposition = useCallback(() => {
    if (!openGroup) return
    const button = buttonRefs.current[openGroup]
    const menu = menuRef.current
    if (!button || !menu) return
    const anchor = button.getBoundingClientRect()
    const width = menu.offsetWidth
    const height = menu.scrollHeight
    setPlace(
      menuPosition(
        { left: anchor.left, top: anchor.top, width: anchor.width, height: anchor.height },
        { width, height },
        { width: window.innerWidth, height: window.innerHeight },
        'left'
      )
    )
  }, [openGroup])

  useLayoutEffect(() => {
    if (!openGroup) {
      setPlace(null)
      return
    }
    reposition()
  }, [openGroup, reposition])

  useEffect(() => {
    if (!openGroup) return
    const onResize = (): void => reposition()
    const onScroll = (event: Event): void => {
      if (event.target instanceof Node && menuRef.current?.contains(event.target)) return
      reposition()
    }
    window.addEventListener('resize', onResize)
    window.addEventListener('scroll', onScroll, true)
    return () => {
      window.removeEventListener('resize', onResize)
      window.removeEventListener('scroll', onScroll, true)
    }
  }, [openGroup, reposition])

  useEffect(() => {
    if (openGroup || !returnFocusGroup) return
    buttonRefs.current[returnFocusGroup]?.focus()
    setReturnFocusGroup(null)
  }, [openGroup, returnFocusGroup])

  useEffect(() => {
    if (!openGroup) return
    const onPointerDown = (e: PointerEvent): void => {
      const target = e.target as Node
      if (footerRef.current?.contains(target)) return
      if (menuRef.current?.contains(target)) return
      setOpenGroup(null)
    }
    const onKeyDown = (e: KeyboardEvent): void => {
      if (e.key === 'Escape') {
        e.stopPropagation()
        closeWithFocus(openGroup)
      }
    }
    window.addEventListener('pointerdown', onPointerDown)
    window.addEventListener('keydown', onKeyDown)
    return () => {
      window.removeEventListener('pointerdown', onPointerDown)
      window.removeEventListener('keydown', onKeyDown)
    }
  }, [openGroup, closeWithFocus])

  const openGroupLabel = openGroup
    ? (UTILITY_GROUPS.find((entry) => entry.id === openGroup)?.label ?? openGroup)
    : ''

  return (
    <div ref={footerRef} className="sidebar-footer" role="group" aria-label="Utility navigation">
      {UTILITY_GROUPS.map((group) => {
        const isActive = route.kind === group.id
        const isOpen = openGroup === group.id
        return (
          <button
            key={group.id}
            ref={(el) => {
              buttonRefs.current[group.id] = el
            }}
            type="button"
            className={`sidebar-footer-btn${isActive ? ' sidebar-footer-btn--active' : ''}${isOpen ? ' sidebar-footer-btn--open' : ''}`}
            data-utility-group={group.id}
            aria-label={group.label}
            aria-haspopup="menu"
            aria-expanded={isOpen}
            aria-controls={isOpen ? menuId : undefined}
            aria-current={isActive ? 'true' : undefined}
            title={buttonTitle(group.id, counts, qualityBatchRunning)}
            onClick={() => setOpenGroup((current) => (current === group.id ? null : group.id))}
          >
            <SidebarFooterIcon group={group.id} />
            {group.id === 'analytics' && qualityBatchRunning && (
              <span className="sidebar-footer-indicator" aria-hidden="true" />
            )}
          </button>
        )
      })}
      {openGroup &&
        createPortal(
          <div
            ref={menuRef}
            id={menuId}
            role="menu"
            aria-label={openGroupLabel}
            className={`pill-menu sidebar-footer-menu${place ? ` pill-menu--${place.placement}` : ' pill-menu--measuring'}`}
            style={
              place
                ? { left: place.left, top: place.top, maxHeight: place.maxHeight }
                : { left: 0, top: 0, visibility: 'hidden' }
            }
          >
            <SidebarFooterMenu
              group={openGroup}
              activeKind={route.kind}
              activePage={route.page}
              counts={counts}
              qualityBatchRunning={qualityBatchRunning}
              onSelect={(next) => {
                setOpenGroup(null)
                onNavigate(next)
              }}
            />
          </div>,
          document.body
        )}
    </div>
  )
}
