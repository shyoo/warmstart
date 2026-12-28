import { describe, expect, it } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import {
  SidebarFooter,
  SidebarFooterIcon,
  UTILITY_GROUPS,
  defaultUtilityRoute
} from './SidebarFooter'

const defaultCounts = { running: 1, active: 2, total: 3 }

describe('SidebarFooter', () => {
  it('renders three distinct monochrome pictogram buttons for direct navigation', () => {
    const html = renderToStaticMarkup(
      <SidebarFooter
        route={{ kind: 'overview', page: 'dashboard' }}
        counts={defaultCounts}
        qualityBatchRunning={false}
        onSelect={() => {}}
      />
    )
    expect(UTILITY_GROUPS.map((g) => g.label)).toEqual(['Analytics', 'History', 'Settings'])

    const icons = UTILITY_GROUPS.map(({ id }) =>
      renderToStaticMarkup(<SidebarFooterIcon group={id} />)
    )
    expect(new Set(icons).size).toBe(UTILITY_GROUPS.length)
    for (const icon of icons) {
      expect(icon).toContain('aria-hidden="true"')
      expect(icon).toContain('stroke="currentColor"')
      expect(icon).not.toMatch(/#[0-9a-f]{3,8}\b|rgb\(|hsl\(/i)
    }

    for (const label of ['Analytics', 'History', 'Settings']) {
      expect(html).toContain(`aria-label="${label}"`)
    }
    expect(html).not.toContain('aria-haspopup="menu"')
    expect(html).not.toContain('aria-expanded=')
    expect(html).not.toContain('sidebar-footer-btn--active')
    expect(html).not.toContain('aria-current="page"')
  })

  it('highlights only the button matching the active utility route group', () => {
    for (const group of UTILITY_GROUPS) {
      const html = renderToStaticMarkup(
        <SidebarFooter
          route={{ kind: group.id }}
          counts={defaultCounts}
          qualityBatchRunning={false}
          onSelect={() => {}}
        />
      )
      expect(html.match(/sidebar-footer-btn--active/g)?.length).toBe(1)
      expect(html).toMatch(
        new RegExp(`data-utility-group="${group.id}"[^>]*aria-current="page"`)
      )
    }
  })

  it('shows the running indicator on Analytics when a quality review batch is running', () => {
    const idle = renderToStaticMarkup(
      <SidebarFooter
        route={{ kind: 'overview', page: 'dashboard' }}
        counts={defaultCounts}
        qualityBatchRunning={false}
        onSelect={() => {}}
      />
    )
    expect(idle).not.toContain('sidebar-footer-indicator')
    expect(idle).toContain('title="Analytics"')

    const running = renderToStaticMarkup(
      <SidebarFooter
        route={{ kind: 'overview', page: 'dashboard' }}
        counts={defaultCounts}
        qualityBatchRunning={true}
        onSelect={() => {}}
      />
    )
    expect(running).toContain('sidebar-footer-indicator')
    expect(running).toContain('title="Analytics (quality review running)"')
  })

  it('summarizes worker counts in the Settings button tooltip', () => {
    const html = renderToStaticMarkup(
      <SidebarFooter
        route={{ kind: 'overview', page: 'dashboard' }}
        counts={defaultCounts}
        qualityBatchRunning={false}
        onSelect={() => {}}
      />
    )
    expect(html).toContain('title="Settings · Workers 1/2/3"')
  })

  it('maps each utility group to its default tabbed destination', () => {
    expect(defaultUtilityRoute('analytics')).toEqual({
      kind: 'analytics',
      page: 'statistics',
      tab: 'price'
    })
    expect(defaultUtilityRoute('history')).toEqual({
      kind: 'history',
      page: 'conversations'
    })
    expect(defaultUtilityRoute('settings')).toEqual({
      kind: 'settings',
      tab: 'workers'
    })
  })
})
