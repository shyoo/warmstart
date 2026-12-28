import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import type { FleetEntry } from '../lib/daemon'
import { AutoModelSettings } from './AutoModelSettings'

vi.mock('../lib/daemon', async (original) => ({
  ...(await original<typeof import('../lib/daemon')>()),
  rpc: vi.fn()
}))

describe('AutoModelSettings Smart Route controls (t1736)', () => {
  it('renders Smart Route switch, quota policy, fallback/delegation controls, general rules, and per-tier rule inputs', () => {
    const html = renderToStaticMarkup(<AutoModelSettings fleet={[] as FleetEntry[]} refresh={async () => {}} />)
    expect(html).toContain('Smart Route')
    expect(html).toContain('Enable Smart Route')
    expect(html).toContain('Quota pressure behavior')
    expect(html).toContain('Fallback tier')
    expect(html).toContain('Default delegation tier')
    expect(html).toContain('Hourly cap')
    expect(html).toContain('Timeout (s)')
    expect(html).toContain('General Smart Route rules')
    expect(html).toContain('Reset to defaults')
    expect(html).toContain('Smart Route rule for High tier')
    expect(html).toContain('Smart Route rule for Med tier')
    expect(html).toContain('Smart Route rule for Low tier')
  })
})
