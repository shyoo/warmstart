import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { renderToStaticMarkup } from 'react-dom/server'
import {
  SidebarThemeIcon,
  SidebarThemeSwitcher,
  THEME_OPTIONS
} from './SidebarThemeSwitcher'

describe('SidebarThemeSwitcher', () => {
  it('renders three distinct monochrome SVG buttons for Light, Dark, and System', () => {
    const html = renderToStaticMarkup(
      <SidebarThemeSwitcher theme="dark" onSelect={() => {}} />
    )
    expect(THEME_OPTIONS.map((o) => o.value)).toEqual(['light', 'dark', 'system'])
    expect(THEME_OPTIONS.map((o) => o.label)).toEqual(['Light', 'Dark', 'System'])

    const icons = THEME_OPTIONS.map(({ value }) =>
      renderToStaticMarkup(<SidebarThemeIcon theme={value} />)
    )
    expect(new Set(icons).size).toBe(THEME_OPTIONS.length)
    for (const icon of icons) {
      expect(icon).toContain('aria-hidden="true"')
      expect(icon).toContain('stroke="currentColor"')
      expect(icon).not.toMatch(/#[0-9a-f]{3,8}\b|rgb\(|hsl\(/i)
    }

    for (const opt of THEME_OPTIONS) {
      expect(html).toContain(`data-theme-option="${opt.value}"`)
      expect(html).toContain(`aria-label="${opt.label} theme"`)
      expect(html).toContain(`title="${opt.title}"`)
      expect(html).not.toContain(`>${opt.label}<`)
    }
  })

  it('marks only the active theme button pressed and highlighted', () => {
    for (const opt of THEME_OPTIONS) {
      const html = renderToStaticMarkup(
        <SidebarThemeSwitcher theme={opt.value} onSelect={() => {}} />
      )
      expect(html.match(/sidebar-theme-btn--active/g)?.length).toBe(1)
      expect(html.match(/aria-pressed="true"/g)?.length).toBe(1)
      expect(html).toMatch(
        new RegExp(`data-theme-option="${opt.value}"[^>]*aria-pressed="true"`)
      )
    }
  })

  it('defines two-tone light tokens keeping .sidebar dark for both explicit light and system light', () => {
    const tokens = readFileSync(
      resolve(process.cwd(), 'src/renderer/src/styles/tokens.css'),
      'utf8'
    )

    // Light root palette includes required semantic tokens.
    expect(tokens).toMatch(/:root\[data-theme="light"\]\s*\{[^}]*color-scheme:\s*light;/)
    expect(tokens).toMatch(/:root\[data-theme="light"\]\s*\{[^}]*--color-bg:\s*#ffffff;/)
    expect(tokens).toMatch(/:root\[data-theme="light"\]\s*\{[^}]*--color-accent-dim:\s*#cfe0ff;/)
    expect(tokens).toMatch(/:root\[data-theme="light"\]\s*\{[^}]*--color-on-accent:\s*#ffffff;/)

    // Two-tone dark sidebar rules for both explicit light and OS-light system modes.
    for (const selector of [
      /:root:not\(\[data-theme="dark"\]\)\s+\.sidebar\s*\{[^}]*\}/,
      /:root\[data-theme="light"\]\s+\.sidebar\s*\{[^}]*\}/
    ]) {
      const match = tokens.match(selector)
      expect(match, `missing sidebar rule for ${selector}`).not.toBeNull()
      const block = match![0]
      expect(block).toContain('color-scheme: dark;')
      expect(block).toContain('--color-surface: #181b23;')
      expect(block).toContain('--color-text: #eceff6;')
    }
  })

  it('wires .sidebar color inheritance, switcher styles, and valid action-menu shadow in app.css', () => {
    const css = readFileSync(
      resolve(process.cwd(), 'src/renderer/src/styles/app.css'),
      'utf8'
    )
    expect(css).toMatch(/\.sidebar\s*\{[^}]*color:\s*var\(--color-text\);/)
    expect(css).toContain('.sidebar-theme-btn--active')
    expect(css).not.toMatch(/:root\[data-theme="light"\]\s+\.action-menu,\s*@media/)
  })

  it('renders SidebarThemeSwitcher inside .sidebar-bottom in App.tsx wired to updateUiSettings', () => {
    const appSrc = readFileSync(
      resolve(process.cwd(), 'src/renderer/src/App.tsx'),
      'utf8'
    )
    expect(appSrc).toContain('useUiSettings()')
    expect(appSrc).toContain('updateUiSettings')
    expect(appSrc).toMatch(/className="sidebar-bottom"[\s\S]*<SidebarFooter[\s\S]*<SidebarThemeSwitcher/)
  })
})
