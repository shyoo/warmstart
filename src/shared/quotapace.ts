import type { QuotaPacing, QuotaPacingMode, QuotaWindow } from './protocol.js'

export type { QuotaPacing, QuotaPacingMode }

/**
 * Shared quota pace calculations for the fleet strip, mobile gauges, and router.
 *
 * Keeps the visual pace tick, bar urgency color, and Routing Model v1.3 `quotaPace` term
 * derived from one formula so they never drift apart.
 */

export type PaceStatus = 'spare' | 'on_pace' | 'hot' | 'very_hot'

/** Exponent α in `target(t) = t^α` for long windows (`>= 24h`). */
export const QUOTA_PACING_ALPHA: Record<QuotaPacingMode, number> = {
  steady: 1.0,
  front_loaded: 0.5,
  aggressive: 0.35
}

export function resolveQuotaPacingMode(pacing?: QuotaPacing | null): QuotaPacingMode {
  const mode = pacing?.mode
  if (mode === 'front_loaded' || mode === 'aggressive') return mode
  return 'steady'
}

export interface WindowPace {
  durationMs: number
  elapsedPct: number
  /** Equal to `elapsedPct` when linear, or `100 * (elapsedPct / 100)^α` on long windows when front-loaded. */
  targetPct: number
  /** True only when a non-steady pacing curve actually applied to this window (`>= 24h`). */
  frontLoaded: boolean
  usedPct: number
  /** `targetPct - usedPct`: positive is spare (under pace), negative is hot (ahead of pace). */
  deltaPct: number
  status: PaceStatus
}

export interface PoolPaceTerm {
  /** Signed routing value in `[-1, +1]`: positive is spare, negative is hot, `0` is neutral/unknown. */
  value: number
  measurable: boolean
  basis: string
}

export const PACE_SPARE_THRESHOLD = 5
export const PACE_HOT_THRESHOLD = -5
export const PACE_VERY_HOT_THRESHOLD = -20
export const PACE_LONG_WEIGHT = 0.65
export const PACE_SHORT_WEIGHT = 0.35
export const PACE_SKEW_TOLERANCE_MS = 5 * 60_000

const HOUR_MS = 3_600_000
const DAY_MS = 24 * HOUR_MS
const LONG_WINDOW_THRESHOLD_MS = 24 * HOUR_MS

const DAYS_PATTERN = /\b(\d+)d\b/i
const HOURS_PATTERN = /\b(\d+)h\b/i

function parseDurationFromText(text: string): number | null {
  const daysMatch = DAYS_PATTERN.exec(text)
  if (daysMatch?.[1]) {
    const days = Number.parseInt(daysMatch[1], 10)
    if (Number.isFinite(days) && days > 0) return days * DAY_MS
  }
  const hoursMatch = HOURS_PATTERN.exec(text)
  if (hoursMatch?.[1]) {
    const hours = Number.parseInt(hoursMatch[1], 10)
    if (Number.isFinite(hours) && hours > 0) return hours * HOUR_MS
  }
  return null
}

/** Resolve a quota window's period in ms, or `null` when unknown (never guessed). */
export function windowDurationMs(
  window: Pick<QuotaWindow, 'id' | 'label' | 'durationMs'>
): number | null {
  if (
    typeof window.durationMs === 'number' &&
    Number.isFinite(window.durationMs) &&
    window.durationMs > 0
  ) {
    return window.durationMs
  }
  const fromId = parseDurationFromText(window.id)
  if (fromId !== null) return fromId
  const fromLabel = parseDurationFromText(window.label)
  if (fromLabel !== null) return fromLabel

  const id = window.id.toLowerCase()
  if (id === 'session' || id === '5h' || id.startsWith('5h:')) {
    return 5 * HOUR_MS
  }
  if (
    id === 'weekly' ||
    id.startsWith('weekly:') ||
    id.startsWith('weekly_') ||
    /\bweekly\b/i.test(window.label)
  ) {
    return 7 * DAY_MS
  }
  return null
}

/**
 * Compute how far a quota window is ahead or behind the configured burn pace curve.
 * Short windows (`< 24h`) always remain strictly linear even under front-loaded pacing.
 *
 * Returns `null` when the reset time is missing/expired, the duration is unknown, or the reset
 * sits further out than the window length (e.g. a weekly-disabled 5h row borrowing the 7d reset).
 */
export function windowPace(
  window: Pick<QuotaWindow, 'id' | 'label' | 'percent' | 'resetsAt' | 'durationMs'>,
  now = Date.now(),
  pacing?: QuotaPacing | null
): WindowPace | null {
  if (
    window.resetsAt === null ||
    window.resetsAt === undefined ||
    !Number.isFinite(window.resetsAt)
  ) {
    return null
  }
  const remainingMs = window.resetsAt - now
  if (remainingMs <= 0) return null

  const durationMs = windowDurationMs(window)
  if (durationMs === null) return null

  if (remainingMs > durationMs + PACE_SKEW_TOLERANCE_MS) return null

  const elapsedPct = Math.max(0, Math.min(100, (1 - remainingMs / durationMs) * 100))
  const mode = resolveQuotaPacingMode(pacing)
  const frontLoaded = mode !== 'steady' && durationMs >= LONG_WINDOW_THRESHOLD_MS
  const targetPct = frontLoaded
    ? Math.max(0, Math.min(100, Math.pow(elapsedPct / 100, QUOTA_PACING_ALPHA[mode]) * 100))
    : elapsedPct
  const usedPct = Math.max(0, Math.min(100, window.percent))
  const deltaPct = targetPct - usedPct

  const status: PaceStatus =
    deltaPct <= PACE_VERY_HOT_THRESHOLD
      ? 'very_hot'
      : deltaPct <= PACE_HOT_THRESHOLD
        ? 'hot'
        : deltaPct >= PACE_SPARE_THRESHOLD
          ? 'spare'
          : 'on_pace'

  return { durationMs, elapsedPct, targetPct, frontLoaded, usedPct, deltaPct, status }
}

/**
 * Map a quota reading to its visual bar tone.
 *
 * When pace is known, color follows pace alone (no fixed 90% red cliff): spare/on-pace stays green,
 * hot turns orange (`warn`), and very hot turns red (`danger`). When pace is unknown, falls back
 * to the caller's percentage-based helper.
 */
export function quotaPaceUrgency(
  percentUsed: number,
  pace: WindowPace | null,
  fallback: (percentUsed: number) => 'ok' | 'warn' | 'danger'
): 'ok' | 'warn' | 'danger' {
  if (!pace) return fallback(percentUsed)
  if (pace.status === 'very_hot') return 'danger'
  if (pace.status === 'hot') return 'warn'
  return 'ok'
}

export function paceStatusLabel(status: PaceStatus): string {
  switch (status) {
    case 'spare':
      return 'spare'
    case 'on_pace':
      return 'on pace'
    case 'hot':
      return 'hot'
    case 'very_hot':
      return 'very hot'
  }
}

function formatSignedDelta(deltaPct: number): string {
  const rounded = Math.round(deltaPct)
  if (rounded > 0) return `+${rounded}%`
  if (rounded < 0) return `−${Math.abs(rounded)}%`
  return '0%'
}

export function formatWindowPaceTooltip(
  window: Pick<QuotaWindow, 'label'>,
  pace: WindowPace | null
): string {
  if (!pace) return window.label
  if (pace.frontLoaded) {
    return (
      `${window.label}\n` +
      `${Math.round(pace.usedPct)}% used · ${Math.round(pace.targetPct)}% early target ` +
      `(${Math.round(pace.elapsedPct)}% elapsed, ${formatSignedDelta(pace.deltaPct)} ${paceStatusLabel(pace.status)})`
    )
  }
  return (
    `${window.label}\n` +
    `${Math.round(pace.usedPct)}% used · ${Math.round(pace.elapsedPct)}% elapsed ` +
    `(${formatSignedDelta(pace.deltaPct)} ${paceStatusLabel(pace.status)})`
  )
}

function describeWindowPace(window: QuotaWindow, pace: WindowPace): string {
  const label = window.label || window.id
  if (pace.frontLoaded) {
    return (
      `${label} ${Math.round(pace.usedPct)}% used vs ${Math.round(pace.targetPct)}% early target ` +
      `(${Math.round(pace.elapsedPct)}% elapsed, ${formatSignedDelta(pace.deltaPct)} ${paceStatusLabel(pace.status)})`
    )
  }
  return (
    `${label} ${Math.round(pace.usedPct)}% used vs ${Math.round(pace.elapsedPct)}% elapsed ` +
    `(${formatSignedDelta(pace.deltaPct)} ${paceStatusLabel(pace.status)})`
  )
}

function pickTightest(
  entries: Array<{ window: QuotaWindow; pace: WindowPace }>
): { window: QuotaWindow; pace: WindowPace } {
  let best = entries[0]!
  for (let i = 1; i < entries.length; i += 1) {
    if (entries[i]!.pace.deltaPct < best.pace.deltaPct) {
      best = entries[i]!
    }
  }
  return best
}

/**
 * Compute the signed `quotaPace` routing term for a candidate's trusted quota windows.
 *
 * Blends the tightest long window (`>= 24h`, e.g. 7d) and tightest short window (`< 24h`, e.g. 5h)
 * at 65% / 35% when both are measurable, or uses whichever tier is present alone.
 */
export function poolPace(
  trustedWindows: QuotaWindow[],
  now = Date.now(),
  pacing?: QuotaPacing | null
): PoolPaceTerm {
  const shortList: Array<{ window: QuotaWindow; pace: WindowPace }> = []
  const longList: Array<{ window: QuotaWindow; pace: WindowPace }> = []

  for (const w of trustedWindows) {
    const pace = windowPace(w, now, pacing)
    if (!pace) continue
    if (pace.durationMs < LONG_WINDOW_THRESHOLD_MS) {
      shortList.push({ window: w, pace })
    } else {
      longList.push({ window: w, pace })
    }
  }

  if (shortList.length === 0 && longList.length === 0) {
    return {
      value: 0,
      measurable: false,
      basis: 'no trusted quota window with a known reset duration — unknown scores 0, never a guess'
    }
  }

  const longPick = longList.length > 0 ? pickTightest(longList) : null
  const shortPick = shortList.length > 0 ? pickTightest(shortList) : null

  let rawValue: number
  let detail: string
  if (longPick && shortPick) {
    rawValue =
      PACE_LONG_WEIGHT * (longPick.pace.deltaPct / 100) +
      PACE_SHORT_WEIGHT * (shortPick.pace.deltaPct / 100)
    detail =
      `${describeWindowPace(longPick.window, longPick.pace)}; ` +
      `${describeWindowPace(shortPick.window, shortPick.pace)} (65% long / 35% short)`
  } else if (longPick) {
    rawValue = longPick.pace.deltaPct / 100
    detail = describeWindowPace(longPick.window, longPick.pace)
  } else {
    rawValue = shortPick!.pace.deltaPct / 100
    detail = describeWindowPace(shortPick!.window, shortPick!.pace)
  }

  const value = Math.max(-1, Math.min(1, rawValue))
  const formatted = value > 0 ? `+${value.toFixed(2)}` : value < 0 ? `−${Math.abs(value).toFixed(2)}` : '0.00'
  return {
    value,
    measurable: true,
    basis: `${detail} → ${formatted}`
  }
}
