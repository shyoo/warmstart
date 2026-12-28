import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import type { FleetEntry } from '../lib/daemon'
import { readFleetDensity } from '../lib/prefs'
import { FleetStrip } from './FleetStrip'

vi.mock('../lib/prefs', async (original) => ({
  ...await original<typeof import('../lib/prefs')>(),
  readFleetDensity: vi.fn(() => 'wide')
}))

describe('fleet quota rows', () => {
  it.each(['wide', 'narrow', 'single'] as const)('keeps the Argon weekly gauge in %s density', (density) => {
    vi.mocked(readFleetDensity).mockReturnValue(density)
    const labels = ['Gemini 5h', 'Gemini 7d', 'Argon 4 7d', 'Claude/GPT 5h', 'Claude/GPT 7d']
    const now = Date.UTC(2026, 9, 24)
    const entry: FleetEntry = {
      worker: {
        id: 'agy', label: 'Antigravity', adapterId: 'antigravity-cli',
        enabled: true, maxConcurrent: 1
      } as FleetEntry['worker'],
      sessions: [],
      quota: {
        workerId: 'agy', sampledAt: now, ageMs: 0, stale: false, source: 'cli',
        windows: labels.map((label, i) => ({
          id: String(i), label, group: ['gemini', 'gemini', 'argon', 'claude', 'claude'][i],
          percent: 10 + i, resetsAt: now + 86_400_000
        }))
      }
    }
    const html = renderToStaticMarkup(<FleetStrip fleet={[entry]} now={now} onProbe={async () => {}} />)
    const gauges = [...html.matchAll(/class="gauge"[^>]*title="([^"]+)"/g)].map((m) => m[1]!.split('\n')[0])
    expect(gauges).toEqual(labels)
    const pools = [...html.matchAll(/class="wcard-window-pool">([\s\S]*?)<\/div><\/div>/g)]
      .map((m) => [...m[1]!.matchAll(/title="([^"]+)"/g)].map((g) => g[1]!.split('\n')[0]))
    expect(pools).toEqual([labels.slice(0, 2), [labels[2]], labels.slice(3)])
    expect(html).toContain('14%')
    expect(html).toContain('12%')
    expect(html).toContain('1d 0h')
  })

  it('renders pace ticks and colors bars by pace rather than fixed 90% red', () => {
    const now = Date.UTC(2026, 11, 25, 19, 0, 0)
    const day = 86_400_000
    const entry: FleetEntry = {
      worker: {
        id: 'w1', label: 'CodexFirst', adapterId: 'openai-compatible',
        enabled: true, maxConcurrent: 1
      } as FleetEntry['worker'],
      sessions: [],
      quota: {
        workerId: 'w1', sampledAt: now, ageMs: 0, stale: false, source: 'cli',
        windows: [
          // 95% used with 96% elapsed -> on pace (green / ok, no fixed 90% red)
          { id: '7d', label: 'GPT 7d', percent: 95, resetsAt: now + 0.04 * 7 * day },
          // 24% used with 14% elapsed -> hot (-10pp -> orange / warn)
          { id: '30d', label: 'GPT 30d', percent: 24, resetsAt: now + (1 - 0.14) * 30 * day },
          // 50% used with 20% elapsed -> very hot (-30pp -> red / danger)
          { id: '5h', label: 'GPT 5h', percent: 50, resetsAt: now + 0.8 * 5 * 3_600_000 },
          // No reset time -> no pace tick, falls back to 95% -> red / danger
          { id: '12h', label: 'NoReset 12h', percent: 95, resetsAt: null }
        ]
      }
    }
    const html = renderToStaticMarkup(<FleetStrip fleet={[entry]} now={now} onProbe={async () => {}} />)
    const paceTicks = [...html.matchAll(/class="bar-pace" style="left:([^"]+)"/g)].map((m) => m[1])
    expect(paceTicks).toHaveLength(3)
    expect(Number.parseFloat(paceTicks[0]!)).toBeCloseTo(96, 0)
    expect(Number.parseFloat(paceTicks[1]!)).toBeCloseTo(14, 0)
    expect(Number.parseFloat(paceTicks[2]!)).toBeCloseTo(20, 0)

    const fillClasses = [...html.matchAll(/class="bar-fill bar-fill--([^"]+)"/g)].map((m) => m[1])
    expect(fillClasses).toEqual(['ok', 'warn', 'danger', 'danger'])
    expect(html).toContain('95% used · 96% elapsed (+1% on pace)')
    expect(html).toContain('24% used · 14% elapsed (−10% hot)')
    expect(html).toContain('50% used · 20% elapsed (−30% very hot)')
  })

  it('places front-loaded 7d pace tick at targetPct while keeping 5h linear', () => {
    const now = Date.UTC(2026, 11, 25, 19, 0, 0)
    const day = 86_400_000
    const hour = 3_600_000
    const entry: FleetEntry = {
      worker: {
        id: 'w-codex',
        label: 'CodexFirst',
        adapterId: 'openai-compatible',
        enabled: true,
        maxConcurrent: 1,
        quotaPacing: { mode: 'front_loaded' }
      } as FleetEntry['worker'],
      sessions: [],
      quota: {
        workerId: 'w-codex',
        sampledAt: now,
        ageMs: 0,
        stale: false,
        source: 'cli',
        windows: [
          // Day 1.5 of 7d -> 21% elapsed, 46% sqrt target, 25% used -> +21% spare (ok)
          { id: '7d', label: 'GPT 7d', percent: 25, resetsAt: now + 5.5 * day },
          // 5h window stays linear: 20% elapsed, 40% used -> -20% very hot (danger)
          { id: '5h', label: 'GPT 5h', percent: 40, resetsAt: now + 4 * hour }
        ]
      }
    }
    const html = renderToStaticMarkup(<FleetStrip fleet={[entry]} now={now} onProbe={async () => {}} />)
    const paceTicks = [...html.matchAll(/class="bar-pace" style="left:([^"]+)"/g)].map((m) =>
      Number.parseFloat(m[1]!)
    )
    expect(paceTicks).toHaveLength(2)
    expect(paceTicks[0]!).toBeCloseTo(Math.sqrt(1.5 / 7) * 100, 1)
    expect(paceTicks[1]!).toBeCloseTo(20, 1)

    const fillClasses = [...html.matchAll(/class="bar-fill bar-fill--([^"]+)"/g)].map((m) => m[1])
    expect(fillClasses).toEqual(['ok', 'danger'])
    expect(html).toContain('25% used · 46% early target (21% elapsed, +21% spare)')
    expect(html).toContain('40% used · 20% elapsed (−20% very hot)')
  })

  it('renders blinking live working dot when a work session is active', () => {
    const now = Date.UTC(2026, 11, 26, 12, 0, 0)
    const entry: FleetEntry = {
      worker: {
        id: 'agy', label: 'Antigravity', adapterId: 'antigravity-cli',
        enabled: true, maxConcurrent: 1
      } as FleetEntry['worker'],
      sessions: [
        {
          id: 'sess-1',
          workerId: 'agy',
          adapterId: 'antigravity-cli',
          transport: 'stream',
          purpose: 'work',
          cwd: 'C:/Dev/warmstart_workspaces/ws1',
          state: 'live',
          pid: 1234,
          startedAt: now - 5_000,
          closedAt: null
        } as unknown as FleetEntry['sessions'][number]
      ],
      quota: {
        workerId: 'agy', sampledAt: now, ageMs: 0, stale: false, source: 'cli',
        windows: [{ id: '5h', label: 'Gemini 5h', percent: 10, resetsAt: now + 3_600_000 }]
      }
    }
    const html = renderToStaticMarkup(<FleetStrip fleet={[entry]} now={now} onProbe={async () => {}} />)
    expect(html).toContain('wstatus--live wstatus--working')
  })
})
