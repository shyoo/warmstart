import { describe, expect, it } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import { FleetSettings } from './FleetSettings'

interface DivFrame {
  classes: string[]
  start: number
}

/**
 * Walks `<div>` open/close tags in static SSR markup so layout nesting invariants can be tested
 * without a browser DOM.
 */
function findDivNestingViolations(html: string): {
  nestedSettingRows: number
  settingRowsInsideExtra: number
  instructionsInsideExtra: number
  inlineThresholdsInsideExtra: number
  topLevelSettingListRows: string[]
} {
  const tagRe = /<\/?div\b([^>]*)>/g
  const stack: DivFrame[] = []
  let nestedSettingRows = 0
  let settingRowsInsideExtra = 0
  let instructionsInsideExtra = 0
  let inlineThresholdsInsideExtra = 0
  const topLevelSettingListRows: string[] = []

  let match: RegExpExecArray | null
  while ((match = tagRe.exec(html)) !== null) {
    const raw = match[0]
    if (raw.startsWith('</')) {
      stack.pop()
      continue
    }
    const attrs = match[1] ?? ''
    const classMatch = attrs.match(/\bclass="([^"]*)"/)
    const classes = classMatch?.[1] ? classMatch[1].split(/\s+/).filter(Boolean) : []
    const parent = stack[stack.length - 1]
    const inSettingRow = stack.some((frame) => frame.classes.includes('setting-row'))
    const inSettingRowExtra = stack.some((frame) => frame.classes.includes('setting-row-extra'))
    const inSettingList = parent?.classes.includes('setting-list') ?? false

    if (classes.includes('setting-row')) {
      if (inSettingRow) nestedSettingRows++
      if (inSettingRowExtra) settingRowsInsideExtra++
    }
    if (classes.includes('epoch-settings-instructions') && inSettingRowExtra) {
      instructionsInsideExtra++
    }
    if (classes.includes('epoch-settings-inline') && inSettingRowExtra) {
      inlineThresholdsInsideExtra++
    }
    if (inSettingList) {
      topLevelSettingListRows.push(classes.join(' '))
    }

    stack.push({ classes, start: match.index })
  }

  return {
    nestedSettingRows,
    settingRowsInsideExtra,
    instructionsInsideExtra,
    inlineThresholdsInsideExtra,
    topLevelSettingListRows
  }
}

describe('FleetSettings layout structure', () => {
  it('renders epoch sub-rows and rollout instructions as flat setting-list siblings, not inside setting-row-extra', () => {
    const html = renderToStaticMarkup(<FleetSettings />)

    expect(html).toContain('Auto rollout (Epochs)')
    expect(html).toContain('Threshold (k tokens)')
    expect(html).toContain('Max % of model window')
    expect(html).toContain('Epoch brief generation')
    expect(html).toContain('Roll out after vendor auto-compact')
    expect(html).toContain('Default epoch rollout instructions')

    const result = findDivNestingViolations(html)
    expect(result.nestedSettingRows).toBe(0)
    expect(result.settingRowsInsideExtra).toBe(0)
    expect(result.instructionsInsideExtra).toBe(0)
    expect(result.inlineThresholdsInsideExtra).toBe(1)
    expect(result.topLevelSettingListRows).toContain('epoch-settings-instructions')
  })

  it('keeps the rollout instructions textarea associated with its label', () => {
    const html = renderToStaticMarkup(<FleetSettings />)

    expect(html).toContain('for="fleet-epoch-instructions"')
    expect(html).toContain('id="fleet-epoch-instructions"')
  })
})
