import type { JSX } from 'react'
import type { RoutingTab } from './RoutingModel'
import type { StatisticsTab } from './Statistics'
import type { SettingsTab } from './UtilityPages'

export type UtilityGroup = 'analytics' | 'history' | 'settings'

export type UtilityRoute =
  | { kind: 'analytics'; page: 'statistics'; tab: StatisticsTab }
  | { kind: 'analytics'; page: 'routing-model'; tab: RoutingTab }
  | { kind: 'analytics'; page: 'quality-review'; taskId?: string }
  | { kind: 'history'; page: 'conversations' | 'logs'; taskId?: string }
  | { kind: 'settings'; tab: SettingsTab }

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

export function defaultUtilityRoute(group: UtilityGroup): UtilityRoute {
  if (group === 'analytics') return { kind: 'analytics', page: 'statistics', tab: 'price' }
  if (group === 'history') return { kind: 'history', page: 'conversations' }
  return { kind: 'settings', tab: 'workers' }
}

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
  onSelect
}: {
  route: { kind: string; page?: string }
  counts: WorkerCounts
  qualityBatchRunning: boolean
  onSelect: (group: UtilityGroup) => void
}): JSX.Element {
  return (
    <div className="sidebar-footer" role="group" aria-label="Utility navigation">
      {UTILITY_GROUPS.map((group) => {
        const isActive = route.kind === group.id
        return (
          <button
            key={group.id}
            type="button"
            className={`sidebar-footer-btn${isActive ? ' sidebar-footer-btn--active' : ''}`}
            data-utility-group={group.id}
            aria-label={group.label}
            aria-current={isActive ? 'page' : undefined}
            title={buttonTitle(group.id, counts, qualityBatchRunning)}
            onClick={() => onSelect(group.id)}
          >
            <SidebarFooterIcon group={group.id} />
            {group.id === 'analytics' && qualityBatchRunning && (
              <span className="sidebar-footer-indicator" aria-hidden="true" />
            )}
          </button>
        )
      })}
    </div>
  )
}
