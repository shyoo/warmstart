import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { ModelEffortMenu, ModelEffortPicker } from './ModelEffortPicker'

const options = [
  { value: 'new-model', label: 'New model', effortLevels: ['medium', 'persistent'] },
  { value: 'plain', label: 'Plain model' },
  { value: 'unavailable', label: 'Not on this account', effortLevels: ['high'], disabled: true }
]

describe('combined model and effort control', () => {
  it('names both selections in one compact trigger, with no separate effort control', () => {
    const html = renderToStaticMarkup(<ModelEffortPicker options={options} value="new-model"
      effort="persistent" ariaLabel="Model" onChange={() => {}} />)
    expect(html).toContain('New model · Persistent')
    expect(html.match(/<button/g)).toHaveLength(1)
    expect(html).toContain('model-effort-picker')
    expect(html).toMatch(/<svg[^>]*class="model-picker-caret"/)
    expect(html).toContain('fill="currentColor"')
    expect(html).toContain('aria-hidden="true"')
    expect(html).not.toMatch(/#[0-9a-f]{3,8}\b|rgb\(|hsl\(/i)
    expect(html).not.toContain('model-picker-chevron')
    expect(html).not.toContain('⌄')
  })

  it('offers submenus only for models with efforts and keeps unavailable options disabled', () => {
    const html = renderToStaticMarkup(<ModelEffortMenu options={options} value="plain"
      ariaLabel="Models" onPick={() => {}} />)
    expect(html).toMatch(/data-model-row="new-model"[^>]*aria-haspopup="menu"/)
    expect(html).toMatch(/data-model-row="plain"[^>]*class="pill-option pill-option--on"/)
    expect(html).not.toMatch(/data-model-row="plain"[^>]*aria-haspopup/)
    expect(html).toMatch(/data-model-row="unavailable"[^>]*disabled/)
  })

  it('keeps unknown saved selections visible and renders empty catalogues explicitly', () => {
    expect(renderToStaticMarkup(<ModelEffortPicker options={[]} value="saved-model"
      effort="high" ariaLabel="Model" onChange={() => {}} />)).toContain('saved-model · High')
    expect(renderToStaticMarkup(<ModelEffortMenu options={[]} value=""
      ariaLabel="Models" onPick={() => {}} />)).toContain('No models available')
  })

  it('uses a split submenu layout only when at least one option exposes effort levels', () => {
    const withEfforts = renderToStaticMarkup(<ModelEffortMenu options={options} value="new-model"
      ariaLabel="Models" onPick={() => {}} />)
    expect(withEfforts).toContain('model-effort-menu--split')
    const withoutEfforts = renderToStaticMarkup(<ModelEffortMenu options={[{ value: 'plain', label: 'Plain model' }]}
      value="plain" ariaLabel="Models" onPick={() => {}} />)
    expect(withoutEfforts).not.toContain('model-effort-menu--split')
  })
})
