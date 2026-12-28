import { describe, expect, it } from 'vitest'
import type { QuotaWindow } from './protocol.js'
import {
  formatWindowPaceTooltip,
  poolPace,
  quotaPaceUrgency,
  windowDurationMs,
  windowPace
} from './quotapace.js'

const HOUR = 3_600_000
const DAY = 24 * HOUR

const fallbackUrgency = (percentUsed: number): 'ok' | 'warn' | 'danger' => {
  if (percentUsed >= 90) return 'danger'
  if (percentUsed >= 70) return 'warn'
  return 'ok'
}

describe('windowDurationMs', () => {
  it('prefers explicit durationMs over id and label heuristics', () => {
    expect(windowDurationMs({ id: '5h', label: 'GPT 5h', durationMs: 6 * HOUR })).toBe(6 * HOUR)
  })

  it('derives standard 5h, 7d, generic Nd/Nh, and returns null for unknown windows', () => {
    expect(windowDurationMs({ id: 'session', label: 'Claude 5h' })).toBe(5 * HOUR)
    expect(windowDurationMs({ id: '5h', label: 'Muse 5h' })).toBe(5 * HOUR)
    expect(windowDurationMs({ id: '5h:gemini', label: 'Gemini 5h' })).toBe(5 * HOUR)
    expect(windowDurationMs({ id: 'weekly_all', label: 'Claude 7d' })).toBe(7 * DAY)
    expect(windowDurationMs({ id: 'weekly:claude-gpt', label: 'Claude/GPT 7d' })).toBe(7 * DAY)
    expect(windowDurationMs({ id: 'weekly', label: 'Weekly limit' })).toBe(7 * DAY)
    expect(windowDurationMs({ id: '7d', label: 'GPT 7d' })).toBe(7 * DAY)
    expect(windowDurationMs({ id: '30d', label: '30d' })).toBe(30 * DAY)
    expect(windowDurationMs({ id: '12h', label: '12h' })).toBe(12 * HOUR)
    expect(windowDurationMs({ id: 'context', label: 'Context · 1M' })).toBeNull()
  })
})

describe('windowPace', () => {
  const now = Date.UTC(2026, 11, 25, 19, 0, 0)

  it('matches screenshot examples for spare and hot windows', () => {
    // Antigravity Gemini 7d: 20% used, 1d 3h (27h) left -> ~84% elapsed -> +64% spare
    const gemini7d = windowPace(
      { id: 'weekly:gemini', label: 'Gemini 7d', percent: 20, resetsAt: now + 27 * HOUR },
      now
    )
    expect(gemini7d).not.toBeNull()
    expect(gemini7d!.elapsedPct).toBeCloseTo(83.93, 1)
    expect(gemini7d!.deltaPct).toBeCloseTo(63.93, 1)
    expect(gemini7d!.status).toBe('spare')

    // Antigravity Claude/GPT 7d: 49% used, 5d 13h (133h) left -> ~21% elapsed -> -28% very hot
    const claude7d = windowPace(
      { id: 'weekly:claude-gpt', label: 'Claude/GPT 7d', percent: 49, resetsAt: now + 133 * HOUR },
      now
    )
    expect(claude7d).not.toBeNull()
    expect(claude7d!.elapsedPct).toBeCloseTo(20.83, 1)
    expect(claude7d!.deltaPct).toBeCloseTo(-28.17, 1)
    expect(claude7d!.status).toBe('very_hot')

    // CodexFirst GPT 5h: 20% used, 2h 28m left -> ~51% elapsed -> +31% spare
    const codex5h = windowPace(
      { id: '5h', label: 'GPT 5h', percent: 20, resetsAt: now + (2 * 60 + 28) * 60_000 },
      now
    )
    expect(codex5h).not.toBeNull()
    expect(codex5h!.elapsedPct).toBeCloseTo(50.67, 1)
    expect(codex5h!.deltaPct).toBeCloseTo(30.67, 1)
    expect(codex5h!.status).toBe('spare')

    // CodexFirst GPT 7d: 24% used, 6d 0h left -> ~14% elapsed -> -10% hot
    const codex7d = windowPace(
      { id: '7d', label: 'GPT 7d', percent: 24, resetsAt: now + 6 * DAY },
      now
    )
    expect(codex7d).not.toBeNull()
    expect(codex7d!.elapsedPct).toBeCloseTo(14.29, 1)
    expect(codex7d!.deltaPct).toBeCloseTo(-9.71, 1)
    expect(codex7d!.status).toBe('hot')
  })

  it('returns on_pace within (-5, +5) delta', () => {
    const p = windowPace(
      { id: '5h', label: 'GPT 5h', percent: 52, resetsAt: now + 2.5 * HOUR },
      now
    )
    expect(p?.status).toBe('on_pace')
    expect(p?.deltaPct).toBeCloseTo(-2, 5)
  })

  it('returns null when reset is missing, expired, unknown duration, or exceeds window length', () => {
    expect(windowPace({ id: '5h:claude-gpt', label: 'Claude/GPT 5h', percent: 0, resetsAt: null }, now)).toBeNull()
    expect(windowPace({ id: '5h', label: 'GPT 5h', percent: 50, resetsAt: now }, now)).toBeNull()
    expect(windowPace({ id: '5h', label: 'GPT 5h', percent: 50, resetsAt: now - 1000 }, now)).toBeNull()
    expect(windowPace({ id: 'context', label: 'Context · 1M', percent: 30, resetsAt: now + HOUR }, now)).toBeNull()
    // Antigravity weekly-disabled 5h window borrows weekly resetsAt (> 5h + 5m)
    expect(windowPace({ id: '5h:claude-gpt', label: 'Claude/GPT 5h', percent: 100, resetsAt: now + 4 * DAY }, now)).toBeNull()
  })
})

describe('quotaPaceUrgency', () => {
  const now = Date.UTC(2026, 11, 25, 19, 0, 0)

  it('drops the fixed 90% red threshold when pace is known', () => {
    // 95% used with 96% elapsed is on pace -> green (ok), NOT red!
    const onPaceHigh = windowPace({ id: '7d', label: 'GPT 7d', percent: 95, resetsAt: now + 0.04 * 7 * DAY }, now)
    expect(onPaceHigh?.status).toBe('on_pace')
    expect(quotaPaceUrgency(95, onPaceHigh, fallbackUrgency)).toBe('ok')

    // 90% used with 99% elapsed is spare -> green (ok)
    const spareHigh = windowPace({ id: '7d', label: 'GPT 7d', percent: 90, resetsAt: now + 0.01 * 7 * DAY }, now)
    expect(spareHigh?.status).toBe('spare')
    expect(quotaPaceUrgency(90, spareHigh, fallbackUrgency)).toBe('ok')
  })

  it('uses warn for hot and danger for very hot', () => {
    const hot = windowPace({ id: '7d', label: 'GPT 7d', percent: 24, resetsAt: now + 6 * DAY }, now)
    expect(quotaPaceUrgency(24, hot, fallbackUrgency)).toBe('warn')

    const veryHot = windowPace({ id: '7d', label: 'Claude/GPT 7d', percent: 49, resetsAt: now + 133 * HOUR }, now)
    expect(quotaPaceUrgency(49, veryHot, fallbackUrgency)).toBe('danger')
  })

  it('falls back to percentage thresholds when pace is unknown', () => {
    expect(quotaPaceUrgency(95, null, fallbackUrgency)).toBe('danger')
    expect(quotaPaceUrgency(75, null, fallbackUrgency)).toBe('warn')
    expect(quotaPaceUrgency(40, null, fallbackUrgency)).toBe('ok')
  })
})

describe('formatWindowPaceTooltip', () => {
  const now = Date.UTC(2026, 11, 25, 19, 0, 0)

  it('returns plain label without pace and includes pace line when measurable', () => {
    expect(formatWindowPaceTooltip({ label: 'Claude/GPT 5h' }, null)).toBe('Claude/GPT 5h')
    const pace = windowPace({ id: 'weekly:gemini', label: 'Gemini 7d', percent: 20, resetsAt: now + 27 * HOUR }, now)
    expect(formatWindowPaceTooltip({ label: 'Gemini 7d' }, pace)).toBe('Gemini 7d\n20% used · 84% elapsed (+64% spare)')
  })
})

describe('poolPace', () => {
  const now = Date.UTC(2026, 11, 25, 19, 0, 0)

  it('returns 0 with unknown basis when no window has a measurable pace', () => {
    const term = poolPace([{ id: '5h', label: '5h', percent: 20, resetsAt: null }], now)
    expect(term.measurable).toBe(false)
    expect(term.value).toBe(0)
    expect(term.basis).toContain('unknown scores 0')
  })

  it('uses a single measurable window directly', () => {
    const term = poolPace(
      [{ id: 'weekly', label: 'Claude 7d', percent: 20, resetsAt: now + 1.4 * DAY }], // 80% elapsed -> +60%
      now
    )
    expect(term.measurable).toBe(true)
    expect(term.value).toBeCloseTo(0.6, 4)
    expect(term.basis).toContain('Claude 7d 20% used vs 80% elapsed (+60% spare)')
  })

  it('blends long and short windows at 65% / 35% so a freshly reset 5h window does not clamp a spare 7d window', () => {
    const windows: QuotaWindow[] = [
      { id: '7d', label: 'GPT 7d', percent: 16, resetsAt: now + 1.4 * DAY }, // 80% elapsed -> +0.64
      { id: '5h', label: 'GPT 5h', percent: 0, resetsAt: now + 4.95 * HOUR } // 1% elapsed -> +0.01
    ]
    const term = poolPace(windows, now)
    expect(term.measurable).toBe(true)
    expect(term.value).toBeCloseTo(0.65 * 0.64 + 0.35 * 0.01, 4)
    expect(term.basis).toContain('65% long / 35% short')
  })

  it('picks the tightest window within the same duration tier', () => {
    const windows: QuotaWindow[] = [
      { id: 'weekly_all', label: 'Claude 7d', percent: 20, resetsAt: now + 3.5 * DAY }, // 50% elapsed -> +0.30
      { id: 'weekly_opus', label: 'Claude 7d Opus', percent: 60, resetsAt: now + 3.5 * DAY } // 50% elapsed -> -0.10
    ]
    const term = poolPace(windows, now)
    expect(term.value).toBeCloseTo(-0.1, 4)
    expect(term.basis).toContain('Claude 7d Opus')
  })

  it('applies front_loaded and aggressive curves to long windows only and keeps 5h linear', () => {
    const w7 = { id: '7d', label: 'GPT 7d', percent: 25, resetsAt: now + 5.5 * DAY } // 21.43% elapsed, 46.29% sqrt
    const w5 = { id: '5h', label: 'GPT 5h', percent: 40, resetsAt: now + 4 * HOUR } // 20% elapsed

    const front7 = windowPace(w7, now, { mode: 'front_loaded' })
    expect(front7?.frontLoaded).toBe(true)
    expect(front7?.targetPct).toBeCloseTo(Math.sqrt(1.5 / 7) * 100, 6)
    expect(front7?.status).toBe('spare')
    expect(formatWindowPaceTooltip(w7, front7)).toBe(
      'GPT 7d\n25% used · 46% early target (21% elapsed, +21% spare)'
    )

    const agg7 = windowPace({ id: '7d', label: 'GPT 7d', percent: 30, resetsAt: now + 6 * DAY }, now, { mode: 'aggressive' })
    expect(agg7?.frontLoaded).toBe(true)
    expect(agg7?.targetPct).toBeCloseTo(Math.pow(1 / 7, 0.35) * 100, 6)
    expect(agg7?.status).toBe('spare')

    const agg5 = windowPace(w5, now, { mode: 'aggressive' })
    expect(agg5?.frontLoaded).toBe(false)
    expect(agg5?.targetPct).toBeCloseTo(20, 6)
    expect(agg5?.status).toBe('very_hot')
    expect(formatWindowPaceTooltip(w5, agg5)).toBe('GPT 5h\n40% used · 20% elapsed (−20% very hot)')

    const blended = poolPace([w7, w5], now, { mode: 'front_loaded' })
    expect(blended.measurable).toBe(true)
    expect(blended.basis).toContain('GPT 7d 25% used vs 46% early target (21% elapsed, +21% spare)')
    expect(blended.basis).toContain('GPT 5h 40% used vs 20% elapsed')
  })
})
