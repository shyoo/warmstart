import { describe, expect, it, vi } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'

vi.mock('@xterm/xterm', () => ({ Terminal: class {} }))
vi.mock('@xterm/addon-fit', () => ({ FitAddon: class {} }))

import { Workers } from './Workers'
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
})
