import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { ModelEffortMenu, ModelEffortPicker, type ModelEffortOption } from './ModelEffortPicker'

const options = [
  { value: 'new-model', label: 'New model', effortLevels: ['medium', 'persistent'] },
  { value: 'plain', label: 'Plain model' },
  { value: 'unavailable', label: 'Not on this account', effortLevels: ['high'], disabled: true }
]

interface TreeEl {
  type?: unknown
  props?: {
    children?: unknown
    onClick?: () => void
    role?: string
    'data-tier-row'?: string
    'data-feature-row'?: string
  }
}

function collectButtons(node: unknown, out: TreeEl[] = []): TreeEl[] {
  if (!node || typeof node !== 'object') return out
  if (Array.isArray(node)) {
    for (const item of node) collectButtons(item, out)
    return out
  }
  const el = node as TreeEl
  if (el.type === 'button' && el.props) out.push(el)
  if (el.props?.children) collectButtons(el.props.children, out)
  return out
}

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

  it('renders Auto Model and selected tier/feature tags in one trigger button', () => {
    const makeAutoOptions = (selected: string[]): ModelEffortOption[] => [
      {
        value: '__auto__',
        label: 'Auto Model',
        autoTags: {
          available: ['Low', 'Tier:Ultra', 'High', 'Med', 'ZDR'],
          selected,
          onChange: () => {}
        }
      },
      { value: 'plain', label: 'Plain model' }
    ]

    const plain = renderToStaticMarkup(<ModelEffortPicker options={makeAutoOptions([])} value="__auto__"
      ariaLabel="Model" onChange={() => {}} />)
    expect(plain).toContain('Auto Model')
    expect(plain).not.toContain('Auto Model ·')
    expect(plain.match(/<button/g)).toHaveLength(1)

    const high = renderToStaticMarkup(<ModelEffortPicker options={makeAutoOptions(['High'])} value="__auto__"
      ariaLabel="Model" onChange={() => {}} />)
    expect(high).toContain('Auto Model · High')
    expect(high.match(/<button/g)).toHaveLength(1)

    const medZdr = renderToStaticMarkup(<ModelEffortPicker options={makeAutoOptions(['Med', 'ZDR'])} value="__auto__"
      ariaLabel="Model" onChange={() => {}} />)
    expect(medZdr).toContain('Auto Model · Med + ZDR')
    expect(medZdr.match(/<button/g)).toHaveLength(1)
  })

  it('renders the Auto Model tier and feature submenu even when no model declares efforts', () => {
    const autoOnly: ModelEffortOption[] = [
      {
        value: '__auto__',
        label: 'Auto Model',
        autoTags: {
          available: ['Low', 'Tier:Ultra', 'High', 'Med', 'ZDR'],
          selected: ['High', 'ZDR'],
          onChange: () => {}
        }
      },
      { value: 'plain', label: 'Plain model' }
    ]

    const html = renderToStaticMarkup(<ModelEffortMenu options={autoOnly} value="__auto__"
      ariaLabel="Models" onPick={() => {}} />)
    expect(html).toContain('model-effort-menu--split')
    expect(html).toMatch(/data-model-row="__auto__"[^>]*aria-haspopup="menu"/)
    expect(html).toContain('aria-label="Tiers for Auto Model"')
    expect(html).toContain('Any tier')
    expect(html).toContain('High')
    expect(html).toContain('Med')
    expect(html).toContain('Low')
    expect(html).toContain('Ultra')
    expect(html).toContain('Feature tags')
    expect(html).toContain('ZDR')
    expect(html).toMatch(/role="menuitemradio"[^>]*aria-checked="true"[^>]*data-tier-row="High"/)
    expect(html).toMatch(/role="menuitemcheckbox"[^>]*aria-checked="true"[^>]*data-feature-row="ZDR"/)
    expect(html.indexOf('>High<')).toBeLessThan(html.indexOf('>Med<'))
    expect(html.indexOf('>Med<')).toBeLessThan(html.indexOf('>Low<'))
    expect(html.indexOf('>Low<')).toBeLessThan(html.indexOf('>Ultra<'))
  })

  it('switches tiers exclusively, clears tier on Any tier, and toggles features without closing', () => {
    const onChange = vi.fn()
    const onClose = vi.fn()
    const autoOptions: ModelEffortOption[] = [
      {
        value: '__auto__',
        label: 'Auto Model',
        autoTags: {
          available: ['High', 'Med', 'Low', 'ZDR'],
          selected: ['High', 'ZDR'],
          onChange
        }
      }
    ]

    let tree: React.ReactElement | null = null
    function Probe(): React.JSX.Element {
      tree = ModelEffortMenu({
        options: autoOptions,
        value: '__auto__',
        ariaLabel: 'Models',
        onPick: () => {},
        onClose
      })
      return tree
    }
    renderToStaticMarkup(<Probe />)

    const buttons = collectButtons(tree)
    const medBtn = buttons.find((b) => b.props?.['data-tier-row'] === 'Med')
    const anyBtn = buttons.find((b) => b.props?.['data-tier-row'] === '')
    const zdrBtn = buttons.find((b) => b.props?.['data-feature-row'] === 'ZDR')
    expect(medBtn).toBeTruthy()
    expect(anyBtn).toBeTruthy()
    expect(zdrBtn).toBeTruthy()

    medBtn!.props!.onClick!()
    expect(onChange).toHaveBeenNthCalledWith(1, ['Med', 'ZDR'], { kind: 'tier', tier: 'Med' })
    expect(onClose).toHaveBeenCalledTimes(1)

    anyBtn!.props!.onClick!()
    expect(onChange).toHaveBeenNthCalledWith(2, ['ZDR'], { kind: 'tier', tier: null })
    expect(onClose).toHaveBeenCalledTimes(2)

    zdrBtn!.props!.onClick!()
    expect(onChange).toHaveBeenNthCalledWith(3, ['High'], { kind: 'feature', tag: 'ZDR' })
    expect(onClose).toHaveBeenCalledTimes(2)
  })
})
