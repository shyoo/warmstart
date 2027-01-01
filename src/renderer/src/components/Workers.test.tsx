import { describe, expect, it, vi } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'

vi.mock('@xterm/xterm', () => ({ Terminal: class {} }))
vi.mock('@xterm/addon-fit', () => ({ FitAddon: class {} }))

import { Workers, formatMissingCliText } from './Workers'
import type { FleetEntry } from '../lib/daemon'

describe('Workers view', () => {
  it('renders empty state cleanly when no accounts are configured', () => {
    const html = renderToStaticMarkup(
      <Workers
        fleet={[]}
        refresh={async () => {}}
        applyWorker={() => {}}
      />
    )
    expect(html.length).toBeGreaterThan(0)
  })

  it('renders worker label, disabled status, and quota age without crashing on missing quota', () => {
    const fleet = [
      {
        worker: {
          id: 'w1',
          adapterId: 'claude-code',
          label: 'Test Claude Seat',
          isolationRoot: '/tmp/iso',
          enabled: false,
          humanOccupied: false,
          maxConcurrent: 2,
          sortOrder: 0,
          retiredAt: null,
          role: 'both',
          identity: { loggedIn: true, setupComplete: true },
          health: { state: 'ok', reason: '' },
          defaultModel: 'claude-sonnet-5',
          defaultEffort: 'medium',
          modelRoutes: []
        },
        quota: null,
        sessions: [],
        unavailable: 'disabled'
      }
    ] as unknown as FleetEntry[]
    const html = renderToStaticMarkup(
      <Workers
        fleet={fleet}
        refresh={async () => {}}
        applyWorker={() => {}}
      />
    )
    expect(html).toContain('Test Claude Seat')
  })

  it('omits Sign in for external-login workers while keeping Probe and Retire', () => {
    const fleet = [
      {
        worker: {
          id: 'w-ext',
          adapterId: 'antigravity-cli',
          label: 'Antigravity',
          isolationRoot: '/tmp/iso-ext',
          enabled: true,
          humanOccupied: false,
          maxConcurrent: 1,
          sortOrder: 0,
          retiredAt: null,
          role: 'both',
          identity: { loggedIn: true, setupComplete: null },
          health: null,
          defaultModel: null,
          defaultEffort: null,
          modelRoutes: []
        },
        quota: null,
        sessions: [],
        unavailable: null,
        statusFacts: { loginKind: 'external', quotaProbe: 'cli' }
      }
    ] as unknown as FleetEntry[]
    const html = renderToStaticMarkup(
      <Workers fleet={fleet} refresh={async () => {}} applyWorker={() => {}} />
    )
    expect(html).not.toContain('>Sign in</button>')
    expect(html).toContain('>Probe</button>')
    expect(html).toContain('>Retire</button>')
  })

  it('renders Sign in for CLI-login workers', () => {
    const fleet = [
      {
        worker: {
          id: 'w-cli',
          adapterId: 'claude-code',
          label: 'Claude',
          isolationRoot: '/tmp/iso-cli',
          enabled: true,
          humanOccupied: false,
          maxConcurrent: 1,
          sortOrder: 0,
          retiredAt: null,
          role: 'both',
          identity: { loggedIn: false, setupComplete: null },
          health: null,
          defaultModel: null,
          defaultEffort: null,
          modelRoutes: []
        },
        quota: null,
        sessions: [],
        unavailable: null,
        statusFacts: { loginKind: 'cli', quotaProbe: 'cli' }
      }
    ] as unknown as FleetEntry[]
    const html = renderToStaticMarkup(
      <Workers fleet={fleet} refresh={async () => {}} applyWorker={() => {}} />
    )
    expect(html).toContain('>Sign in</button>')
  })

  it('renders External sign-in note when an external-login worker is signed out', () => {
    const fleet = [
      {
        worker: {
          id: 'w-ext-out',
          adapterId: 'antigravity-cli',
          label: 'Antigravity',
          isolationRoot: '/tmp/iso-ext-out',
          enabled: true,
          humanOccupied: false,
          maxConcurrent: 1,
          sortOrder: 0,
          retiredAt: null,
          role: 'both',
          identity: { loggedIn: false, setupComplete: null },
          health: null,
          defaultModel: null,
          defaultEffort: null,
          modelRoutes: []
        },
        quota: null,
        sessions: [],
        unavailable: null,
        statusFacts: { loginKind: 'external', quotaProbe: 'cli' }
      }
    ] as unknown as FleetEntry[]
    const html = renderToStaticMarkup(
      <Workers fleet={fleet} refresh={async () => {}} applyWorker={() => {}} />
    )
    expect(html).toContain('External sign-in')
  })

  it('renders CLI not installed note when daemon reports the adapter binary is missing', () => {
    const fleet = [
      {
        worker: {
          id: 'w-missing',
          adapterId: 'antigravity-cli',
          label: 'Antigravity',
          isolationRoot: '/tmp/iso-missing',
          enabled: true,
          humanOccupied: false,
          maxConcurrent: 1,
          sortOrder: 0,
          retiredAt: null,
          role: 'both',
          identity: { loggedIn: true, setupComplete: null },
          health: null,
          defaultModel: null,
          defaultEffort: null,
          modelRoutes: []
        },
        quota: null,
        sessions: [],
        unavailable: 'Antigravity CLI is not installed',
        statusFacts: { loginKind: 'external', quotaProbe: 'cli' }
      }
    ] as unknown as FleetEntry[]
    const html = renderToStaticMarkup(
      <Workers fleet={fleet} refresh={async () => {}} applyWorker={() => {}} />
    )
    expect(html).toContain('CLI not installed')
    expect(html).toContain('Antigravity CLI is not installed')
  })
})

describe('formatMissingCliText', () => {
  it('includes the adapter install hint when provided', () => {
    const text = formatMissingCliText(
      "'agy' is not on PATH",
      'agy',
      'Run in PowerShell: irm https://antigravity.google/cli/install.ps1 | iex'
    )
    expect(text).toBe(
      "'agy' is not on PATH. Run in PowerShell: irm https://antigravity.google/cli/install.ps1 | iex. Then re-check."
    )
  })

  it('falls back to a generic install instruction when no hint is provided', () => {
    expect(formatMissingCliText("'custom' is not on PATH", 'custom', null)).toBe(
      "'custom' is not on PATH. Install 'custom' on this machine so Warmstart can probe quota and run tasks, then re-check."
    )
  })
})
