import { describe, expect, it } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import {
  SidebarFooter,
  SidebarFooterIcon,
  SidebarFooterMenu,
  UTILITY_GROUPS
} from './SidebarFooter'

const defaultCounts = { running: 1, active: 2, total: 3 }

describe('SidebarFooter', () => {
  it('renders three distinct monochrome pictogram buttons with menu semantics', () => {
    const html = renderToStaticMarkup(
      <SidebarFooter
        route={{ kind: 'overview', page: 'dashboard' }}
        counts={defaultCounts}
        qualityBatchRunning={false}
        onNavigate={() => {}}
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
    expect(html.match(/aria-haspopup="menu"/g)?.length).toBe(3)
    expect(html).not.toContain('sidebar-footer-btn--active')
    expect(html).not.toContain('aria-current="true"')
  })

  it('highlights only the button matching the active utility route group', () => {
    for (const group of UTILITY_GROUPS) {
      const html = renderToStaticMarkup(
        <SidebarFooter
          route={{ kind: group.id }}
          counts={defaultCounts}
          qualityBatchRunning={false}
          onNavigate={() => {}}
        />
      )
      expect(html.match(/sidebar-footer-btn--active/g)?.length).toBe(1)
      expect(html).toMatch(
        new RegExp(`data-utility-group="${group.id}"[^>]*aria-current="true"`)
      )
    }
  })

  it('shows the running indicator on Analytics when a quality review batch is running', () => {
    const idle = renderToStaticMarkup(
      <SidebarFooter
        route={{ kind: 'overview', page: 'dashboard' }}
        counts={defaultCounts}
        qualityBatchRunning={false}
        onNavigate={() => {}}
      />
    )
    expect(idle).not.toContain('sidebar-footer-indicator')
    expect(idle).toContain('title="Analytics"')

    const running = renderToStaticMarkup(
      <SidebarFooter
        route={{ kind: 'overview', page: 'dashboard' }}
        counts={defaultCounts}
        qualityBatchRunning={true}
        onNavigate={() => {}}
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
        onNavigate={() => {}}
      />
    )
    expect(html).toContain('title="Settings · Workers 1/2/3"')
  })
})

describe('SidebarFooterMenu', () => {
  it('lists Analytics destinations, active state, and running marker on Quality Review', () => {
    const html = renderToStaticMarkup(
      <SidebarFooterMenu
        group="analytics"
        activeKind="analytics"
        activePage="statistics"
        counts={defaultCounts}
        qualityBatchRunning={true}
        onSelect={() => {}}
      />
    )
    expect(html).toContain('Routing Model')
    expect(html).toContain('Statistics')
    expect(html).toContain('Quality Review')
    expect(html).toMatch(/nav-item--active[^>]*aria-current="page"[^>]*><span>Statistics<\/span>/)
    expect(html).toMatch(/Quality Review<\/span><span[^>]*class="[^"]*working/)
  })

  it('lists History destinations and marks Conversations active', () => {
    const html = renderToStaticMarkup(
      <SidebarFooterMenu
        group="history"
        activeKind="history"
        activePage="conversations"
        counts={defaultCounts}
        qualityBatchRunning={false}
        onSelect={() => {}}
      />
    )
    expect(html).toContain('Conversations')
    expect(html).toContain('Logs')
    expect(html).toMatch(
      /nav-item--active[^>]*aria-current="page"[^>]*><span>Conversations<\/span>/
    )
  })

  it('lists Settings destinations with the Workers running/active/total count and tooltip', () => {
    const html = renderToStaticMarkup(
      <SidebarFooterMenu
        group="settings"
        activeKind="settings"
        activePage="workers"
        counts={defaultCounts}
        qualityBatchRunning={false}
        onSelect={() => {}}
      />
    )
    expect(html).toContain('Workers')
    expect(html).toContain('Auto model')
    expect(html).toContain('Global')
    expect(html).toContain('1/2/3')
    expect(html).toContain('title="1 running · 2 active · 3 total workers"')
    expect(html).toMatch(/nav-item--active[^>]*aria-current="page"[^>]*><span>Workers<\/span>/)
  })
})
