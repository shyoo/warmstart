import { describe, expect, it } from 'vitest'
import { renderToStaticMarkup } from 'react-dom/server'
import type { QuotaHistoryReport } from '@shared/protocol'
import {
  buildAreaPath,
  buildSawtoothPath,
  formatEarlyLead,
  formatResetSummary,
  pickTimeTicks,
  quotaRangeBounds,
  QuotaHistoryView
} from './QuotaHistory'

const HOUR = 3_600_000
const DAY = 24 * HOUR
const NOW = 1_798_500_000_000

describe('quotaRangeBounds', () => {
  it('computes exact lookback bounds for fixed ranges and omits since for all', () => {
    expect(quotaRangeBounds('6h', NOW)).toEqual({ since: NOW - 6 * HOUR, until: NOW })
    expect(quotaRangeBounds('24h', NOW)).toEqual({ since: NOW - 24 * HOUR, until: NOW })
    expect(quotaRangeBounds('7d', NOW)).toEqual({ since: NOW - 7 * DAY, until: NOW })
    expect(quotaRangeBounds('30d', NOW)).toEqual({ since: NOW - 30 * DAY, until: NOW })
    expect(quotaRangeBounds('all', NOW)).toEqual({ until: NOW })
  })
})

describe('saw-tooth path and formatting helpers', () => {
  const scaleX = (ts: number) => (ts - NOW) / HOUR
  const scaleY = (pct: number) => 100 - pct

  it('builds line and closed area paths clamped to 0..100', () => {
    expect(buildSawtoothPath([], scaleX, scaleY)).toBe('')
    expect(buildAreaPath([{ sampledAt: NOW, percent: 10, resetsAt: null }], scaleX, scaleY, 100)).toBe('')

    const pts = [
      { sampledAt: NOW, percent: 10, resetsAt: null },
      { sampledAt: NOW + HOUR, percent: 120, resetsAt: null },
      { sampledAt: NOW + 2 * HOUR, percent: -5, resetsAt: null }
    ]
    expect(buildSawtoothPath(pts, scaleX, scaleY)).toBe('M0.00,90.00 L1.00,0.00 L2.00,100.00')
    expect(buildAreaPath(pts, scaleX, scaleY, 100)).toBe(
      'M0.00,90.00 L1.00,0.00 L2.00,100.00 L2.00,100.00 L0.00,100.00 Z'
    )
  })

  it('picks evenly spaced ticks and summarizes reset kinds and early lead', () => {
    expect(pickTimeTicks(0, 100, 4)).toEqual([0, 25, 50, 75, 100])
    expect(formatResetSummary([])).toBe('no resets detected')
    expect(
      formatResetSummary([
        { sampledAt: 1, kind: 'scheduled', fromPercent: 80, toPercent: 0, prevResetsAt: null, nextResetsAt: null },
        { sampledAt: 2, kind: 'early', fromPercent: 45, toPercent: 0, prevResetsAt: null, nextResetsAt: null },
        { sampledAt: 3, kind: 'drop', fromPercent: 30, toPercent: 0, prevResetsAt: null, nextResetsAt: null }
      ])
    ).toBe('3 resets (1 scheduled, 1 early, 1 drop)')
    expect(formatEarlyLead(NOW + 2.5 * DAY, NOW)).toBe('2.5d early')
    expect(formatEarlyLead(NOW + 5 * HOUR, NOW)).toBe('5.0h early')
    expect(formatEarlyLead(NOW - HOUR, NOW)).toBeNull()
  })
})

describe('QuotaHistoryView rendering', () => {
  const sampleReport: QuotaHistoryReport = {
    generatedAt: NOW,
    since: NOW - 14 * DAY,
    until: NOW,
    workers: [
      {
        workerId: 'w1',
        workerLabel: 'ClaudeFirst',
        adapterId: 'claude-code',
        series: [
          {
            seriesId: 'weekly_all',
            windowId: 'weekly_all',
            label: 'Claude 7d',
            group: null,
            durationMs: 7 * DAY,
            totalSamples: 4,
            downsampled: false,
            points: [
              { sampledAt: NOW - 10 * DAY, percent: 15, resetsAt: NOW - 5 * DAY },
              { sampledAt: NOW - 6 * DAY, percent: 62, resetsAt: NOW - 5 * DAY },
              { sampledAt: NOW - 5 * DAY, percent: 0, resetsAt: NOW + 2 * DAY },
              { sampledAt: NOW - HOUR, percent: 28, resetsAt: NOW + 2 * DAY }
            ],
            resets: [
              {
                sampledAt: NOW - 5 * DAY,
                kind: 'scheduled',
                fromPercent: 62,
                toPercent: 0,
                prevResetsAt: NOW - 5 * DAY,
                nextResetsAt: NOW + 2 * DAY
              }
            ]
          }
        ]
      },
      {
        workerId: 'w2',
        workerLabel: 'Antigravity',
        adapterId: 'antigravity-cli',
        series: []
      }
    ]
  }

  it('renders worker saw-tooth card, reset marker, latest reading age, and missing-worker note', () => {
    const html = renderToStaticMarkup(<QuotaHistoryView report={sampleReport} now={NOW} />)
    expect(html).toContain('ClaudeFirst')
    expect(html).toContain('quota-chart-svg')
    expect(html).toContain('quota-chart-reset')
    expect(html).toContain('1 reset (1 scheduled)')
    expect(html).toContain('28%')
    expect(html).toContain('1h ago')
    expect(html).toContain('No 7d usage readings in this range for: Antigravity')
  })

  it('renders an honest empty notice when no workers have 7d readings', () => {
    const empty: QuotaHistoryReport = {
      generatedAt: NOW,
      since: NOW - 6 * HOUR,
      until: NOW,
      workers: [{ workerId: 'w1', workerLabel: 'FreshWorker', adapterId: 'claude-code', series: [] }]
    }
    const html = renderToStaticMarkup(<QuotaHistoryView report={empty} now={NOW} />)
    expect(html).toContain('No 7-day quota readings were recorded in this time range')
  })
})
