import { useCallback, useEffect, useMemo, useState, type MouseEvent } from 'react'
import type {
  QuotaHistoryPoint,
  QuotaHistoryRange,
  QuotaHistoryReport,
  QuotaHistoryReset,
  QuotaHistorySeries,
  QuotaResetKind,
  WorkerQuotaHistory
} from '@shared/protocol'
import { errorMessage } from '@shared/errors.js'
import { rpc, useDaemonEvents } from '../lib/daemon'
import { age, countdown, percent, when } from '../lib/format'
import {
  readStatisticsQuotaLayout,
  writeStatisticsQuotaLayout,
  type QuotaHistoryLayout
} from '../lib/prefs'
import { AgentIcon } from './AgentIcon'

const HOUR_MS = 3_600_000
const DAY_MS = 24 * HOUR_MS

export interface QuotaRangeOption {
  id: QuotaHistoryRange
  label: string
  shortLabel: string
  durationMs: number | null
}

export const QUOTA_RANGE_OPTIONS: readonly QuotaRangeOption[] = [
  { id: '6h', label: 'Last 6 hours', shortLabel: '6h', durationMs: 6 * HOUR_MS },
  { id: '24h', label: 'Last 24 hours', shortLabel: '24h', durationMs: 24 * HOUR_MS },
  { id: '7d', label: 'Last 7 days', shortLabel: '7d', durationMs: 7 * DAY_MS },
  { id: '14d', label: 'Last 14 days', shortLabel: '14d', durationMs: 14 * DAY_MS },
  { id: '30d', label: 'Last 1 month', shortLabel: '30d', durationMs: 30 * DAY_MS },
  { id: '90d', label: 'Last 3 months', shortLabel: '90d', durationMs: 90 * DAY_MS },
  { id: 'all', label: 'All time', shortLabel: 'All', durationMs: null }
]

/** Palette chosen for clear separation against both dark (#181b23) and light (#f6f7fa) surfaces. */
const SERIES_COLORS = [
  '#3b82f6',
  '#10b981',
  '#d97706',
  '#a855f7',
  '#ec4899',
  '#06b6d4',
  '#e11d48',
  '#65a30d'
]

const RESET_COLOR: Record<QuotaResetKind, string> = {
  scheduled: 'var(--state-ok)',
  early: 'var(--state-warn)',
  drop: 'var(--color-text-faint)'
}

const RESET_LABEL: Record<QuotaResetKind, string> = {
  scheduled: 'scheduled reset',
  early: 'early reset',
  drop: 'usage drop'
}

export function quotaRangeBounds(
  range: QuotaHistoryRange,
  now = Date.now()
): { since?: number; until: number } {
  const opt = QUOTA_RANGE_OPTIONS.find((o) => o.id === range)
  if (!opt || opt.durationMs === null) {
    return { until: now }
  }
  return { since: now - opt.durationMs, until: now }
}

export function buildSawtoothPath(
  points: QuotaHistoryPoint[],
  scaleX: (ts: number) => number,
  scaleY: (pct: number) => number
): string {
  if (points.length === 0) return ''
  return points
    .map((p, i) => {
      const cmd = i === 0 ? 'M' : 'L'
      return `${cmd}${scaleX(p.sampledAt).toFixed(2)},${scaleY(clampPct(p.percent)).toFixed(2)}`
    })
    .join(' ')
}

export function buildAreaPath(
  points: QuotaHistoryPoint[],
  scaleX: (ts: number) => number,
  scaleY: (pct: number) => number,
  baselineY: number
): string {
  if (points.length < 2) return ''
  const line = buildSawtoothPath(points, scaleX, scaleY)
  const firstX = scaleX(points[0]!.sampledAt).toFixed(2)
  const lastX = scaleX(points[points.length - 1]!.sampledAt).toFixed(2)
  const base = baselineY.toFixed(2)
  return `${line} L${lastX},${base} L${firstX},${base} Z`
}

function clampPct(value: number): number {
  if (!Number.isFinite(value)) return 0
  return Math.max(0, Math.min(100, value))
}

export function pickTimeTicks(since: number, until: number, count = 6): number[] {
  if (!Number.isFinite(since) || !Number.isFinite(until) || until <= since) {
    return [until]
  }
  const ticks: number[] = []
  const steps = Math.max(2, count)
  for (let i = 0; i <= steps; i += 1) {
    ticks.push(since + ((until - since) * i) / steps)
  }
  return ticks
}

export function formatAxisTick(ts: number, spanMs: number): string {
  const date = new Date(ts)
  if (spanMs <= 36 * HOUR_MS) {
    return date.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' })
  }
  if (spanMs <= 4 * DAY_MS) {
    const day = date.toLocaleDateString(undefined, { month: 'short', day: 'numeric' })
    const time = date.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' })
    return `${day} ${time}`
  }
  return date.toLocaleDateString(undefined, { month: 'short', day: 'numeric' })
}

export function formatResetSummary(resets: QuotaHistoryReset[]): string {
  if (resets.length === 0) return 'no resets detected'
  const early = resets.filter((r) => r.kind === 'early').length
  const scheduled = resets.filter((r) => r.kind === 'scheduled').length
  const drops = resets.filter((r) => r.kind === 'drop').length
  const parts: string[] = []
  if (scheduled > 0) parts.push(`${scheduled} scheduled`)
  if (early > 0) parts.push(`${early} early`)
  if (drops > 0) parts.push(`${drops} drop${drops === 1 ? '' : 's'}`)
  return `${resets.length} reset${resets.length === 1 ? '' : 's'} (${parts.join(', ')})`
}

export function formatEarlyLead(prevResetsAt: number | null, sampledAt: number): string | null {
  if (prevResetsAt === null || prevResetsAt <= sampledAt) return null
  const deltaMs = prevResetsAt - sampledAt
  if (deltaMs >= DAY_MS) {
    return `${(deltaMs / DAY_MS).toFixed(1)}d early`
  }
  const hours = deltaMs / HOUR_MS
  if (hours >= 1) {
    return `${hours.toFixed(1)}h early`
  }
  return `${Math.max(1, Math.round(deltaMs / 60_000))}m early`
}

interface PlottedSeries {
  key: string
  workerId: string
  workerLabel: string
  adapterId: string
  displayLabel: string
  color: string
  series: QuotaHistorySeries
}

function findNearestPoint(points: QuotaHistoryPoint[], targetTs: number): QuotaHistoryPoint | null {
  if (points.length === 0) return null
  let lo = 0
  let hi = points.length - 1
  while (lo < hi) {
    const mid = (lo + hi) >> 1
    if (points[mid]!.sampledAt < targetTs) lo = mid + 1
    else hi = mid
  }
  const candidate = points[lo]!
  if (lo > 0) {
    const prev = points[lo - 1]!
    if (Math.abs(prev.sampledAt - targetTs) <= Math.abs(candidate.sampledAt - targetTs)) {
      return prev
    }
  }
  return candidate
}

function chartWindow(series: PlottedSeries[], report: QuotaHistoryReport): { since: number; until: number } {
  const until = report.until
  if (report.since !== null && Number.isFinite(report.since) && report.since < until) {
    return { since: report.since, until }
  }
  let earliest = until - 7 * DAY_MS
  for (const s of series) {
    const first = s.series.points[0]
    if (first && first.sampledAt < earliest) earliest = first.sampledAt
  }
  if (earliest >= until) {
    earliest = until - HOUR_MS
  }
  return { since: earliest, until }
}

const RESET_PILL_LIMIT = 8

function ResetMarkerPills({
  resets,
  showSeriesLabel
}: {
  resets: Array<QuotaHistoryReset & { seriesLabel: string; color: string }>
  showSeriesLabel: boolean
}): React.JSX.Element | null {
  if (resets.length === 0) return null
  const ordered = [...resets].sort((a, b) => b.sampledAt - a.sampledAt)
  const renderPill = (r: (typeof ordered)[number], idx: number) => {
    const lead = r.kind === 'early' ? formatEarlyLead(r.prevResetsAt, r.sampledAt) : null
    const tip = [
      `${RESET_LABEL[r.kind]} at ${when(r.sampledAt)}`,
      `${percent(r.fromPercent)} → ${percent(r.toPercent)}`,
      lead ? `(${lead} vs scheduled ${when(r.prevResetsAt)})` : null,
      r.nextResetsAt ? `next reset ${when(r.nextResetsAt)}` : null
    ]
      .filter(Boolean)
      .join(' · ')
    return (
      <span
        key={`${r.seriesLabel}-${r.sampledAt}-${idx}`}
        className={`quota-reset-pill quota-reset-pill--${r.kind}`}
        title={tip}
      >
        <span
          className="quota-reset-pill-dot"
          style={{ background: showSeriesLabel ? r.color : RESET_COLOR[r.kind] }}
          aria-hidden
        />
        {showSeriesLabel && <span className="quota-reset-pill-series">{r.seriesLabel}</span>}
        <span className="num">{when(r.sampledAt)}</span>
        <span className="dim">
          {r.kind} · {percent(r.fromPercent)}→{percent(r.toPercent)}
          {lead ? ` · ${lead}` : ''}
        </span>
      </span>
    )
  }

  const head = ordered.slice(0, RESET_PILL_LIMIT)
  const rest = ordered.slice(RESET_PILL_LIMIT)
  return (
    <div className="quota-reset-list">
      <div className="quota-reset-pills">{head.map(renderPill)}</div>
      {rest.length > 0 && (
        <details className="quota-reset-more">
          <summary className="dim">Show {rest.length} earlier reset{rest.length === 1 ? '' : 's'}</summary>
          <div className="quota-reset-pills">{rest.map((r, i) => renderPill(r, i + RESET_PILL_LIMIT))}</div>
        </details>
      )}
    </div>
  )
}

export function QuotaHistoryChart({
  series,
  since,
  until,
  now,
  height = 190,
  showResets = true,
  ariaLabel
}: {
  series: PlottedSeries[]
  since: number
  until: number
  now: number
  height?: number
  showResets?: boolean
  ariaLabel: string
}): React.JSX.Element {
  const [hoverTs, setHoverTs] = useState<number | null>(null)
  const width = 760
  const marginLeft = 42
  const marginRight = 16
  const marginTop = 18
  const marginBottom = 26
  const plotW = width - marginLeft - marginRight
  const plotH = height - marginTop - marginBottom
  const baselineY = height - marginBottom
  const spanMs = Math.max(1, until - since)

  const scaleX = (ts: number): number => {
    const clamped = Math.max(since, Math.min(until, ts))
    return marginLeft + ((clamped - since) / spanMs) * plotW
  }
  const scaleY = (pct: number): number => baselineY - (clampPct(pct) / 100) * plotH

  const yTicks = [0, 25, 50, 75, 100]
  const xTicks = pickTimeTicks(since, until, 6)

  const handleMouseMove = (event: MouseEvent<SVGSVGElement>): void => {
    const rect = event.currentTarget.getBoundingClientRect()
    if (rect.width <= 0) return
    const svgX = ((event.clientX - rect.left) / rect.width) * width
    if (svgX < marginLeft || svgX > width - marginRight) {
      setHoverTs(null)
      return
    }
    const ts = since + ((svgX - marginLeft) / plotW) * spanMs
    setHoverTs(ts)
  }

  const hoveredEntries = useMemo(() => {
    if (hoverTs === null) return null
    const maxSnapMs = Math.max(10 * 60_000, spanMs * 0.04)
    const entries = series
      .map((s) => {
        const pt = findNearestPoint(s.series.points, hoverTs)
        if (!pt || Math.abs(pt.sampledAt - hoverTs) > maxSnapMs) return null
        const nearReset = s.series.resets.find((r) => Math.abs(r.sampledAt - pt.sampledAt) <= 60_000) ?? null
        return { series: s, point: pt, reset: nearReset }
      })
      .filter((item): item is NonNullable<typeof item> => item !== null)
    return entries.length > 0 ? entries : null
  }, [hoverTs, series, spanMs])

  const crosshairTs = hoveredEntries?.[0]?.point.sampledAt ?? null
  const allResets = series.flatMap((s) =>
    s.series.resets.map((r) => ({ ...r, seriesLabel: s.displayLabel, color: s.color }))
  )

  return (
    <div className="quota-chart-wrap">
      <div className="quota-chart-scroll">
        <svg
          className="quota-chart-svg"
          viewBox={`0 0 ${width} ${height}`}
          role="img"
          aria-label={ariaLabel}
          onMouseMove={handleMouseMove}
          onMouseLeave={() => setHoverTs(null)}
        >
          {/* Horizontal percentage gridlines */}
          {yTicks.map((t) => {
            const y = scaleY(t)
            return (
              <g key={`y-${t}`}>
                <line
                  x1={marginLeft}
                  y1={y}
                  x2={width - marginRight}
                  y2={y}
                  className={t === 0 ? 'quota-chart-axis' : 'quota-chart-grid'}
                />
                <text x={marginLeft - 8} y={y + 3} textAnchor="end" className="quota-chart-tick">
                  {t}%
                </text>
              </g>
            )
          })}

          {/* Vertical time gridlines */}
          {xTicks.map((ts, idx) => {
            const x = scaleX(ts)
            const anchor = idx === 0 ? 'start' : idx === xTicks.length - 1 ? 'end' : 'middle'
            return (
              <g key={`x-${idx}`}>
                <line
                  x1={x}
                  y1={marginTop}
                  x2={x}
                  y2={baselineY}
                  className={idx === 0 ? 'quota-chart-axis' : 'quota-chart-grid'}
                />
                <text x={x} y={baselineY + 15} textAnchor={anchor} className="quota-chart-tick">
                  {formatAxisTick(ts, spanMs)}
                </text>
              </g>
            )
          })}

          {/* Reset markers behind the curves */}
          {showResets &&
            allResets.map((r, idx) => {
              const x = scaleX(r.sampledAt)
              const lead = r.kind === 'early' ? formatEarlyLead(r.prevResetsAt, r.sampledAt) : null
              const stroke = RESET_COLOR[r.kind]
              return (
                <g key={`reset-${r.seriesLabel}-${r.sampledAt}-${idx}`} className="quota-chart-reset">
                  <line
                    x1={x}
                    y1={marginTop}
                    x2={x}
                    y2={baselineY}
                    stroke={stroke}
                    strokeWidth={1.25}
                    strokeDasharray={r.kind === 'early' ? '4,2' : '2,3'}
                    opacity={0.75}
                  />
                  <polygon
                    points={`${x - 3.5},${marginTop - 5} ${x + 3.5},${marginTop - 5} ${x},${marginTop}`}
                    fill={stroke}
                  />
                  <title>
                    {`${r.seriesLabel} · ${RESET_LABEL[r.kind]} · ${when(r.sampledAt)} · ${percent(r.fromPercent)} → ${percent(r.toPercent)}${lead ? ` (${lead})` : ''}`}
                  </title>
                </g>
              )
            })}

          {/* Area fills + saw-tooth polylines */}
          {series.map((s) => {
            const area = buildAreaPath(s.series.points, scaleX, scaleY, baselineY)
            const line = buildSawtoothPath(s.series.points, scaleX, scaleY)
            return (
              <g key={`series-${s.key}`} className="quota-chart-series">
                {area && (
                  <path
                    d={area}
                    fill={s.color}
                    fillOpacity={series.length === 1 ? 0.12 : 0.05}
                    stroke="none"
                  />
                )}
                {line && (
                  <path
                    d={line}
                    fill="none"
                    stroke={s.color}
                    strokeWidth={1.8}
                    strokeLinejoin="round"
                    strokeLinecap="round"
                  />
                )}
                {s.series.points.length <= 45 &&
                  s.series.points.map((pt) => (
                    <circle
                      key={`pt-${pt.sampledAt}`}
                      cx={scaleX(pt.sampledAt)}
                      cy={scaleY(pt.percent)}
                      r={2}
                      fill={s.color}
                    >
                      <title>
                        {`${s.displayLabel} · ${percent(pt.percent)} at ${when(pt.sampledAt)}${pt.resetsAt ? ` · resets ${when(pt.resetsAt)}` : ''}`}
                      </title>
                    </circle>
                  ))}
              </g>
            )
          })}

          {/* Hover crosshair & active dots */}
          {crosshairTs !== null && hoveredEntries && (
            <g pointerEvents="none">
              <line
                x1={scaleX(crosshairTs)}
                y1={marginTop}
                x2={scaleX(crosshairTs)}
                y2={baselineY}
                className="quota-chart-crosshair"
              />
              {hoveredEntries.map((item) => (
                <circle
                  key={`hover-${item.series.key}`}
                  cx={scaleX(item.point.sampledAt)}
                  cy={scaleY(item.point.percent)}
                  r={4}
                  fill={item.series.color}
                  stroke="var(--color-surface)"
                  strokeWidth={1.5}
                />
              ))}
            </g>
          )}
        </svg>
      </div>

      <div className="quota-chart-readout" aria-live="polite">
        {hoveredEntries && crosshairTs !== null ? (
          <>
            <strong className="num">{when(crosshairTs)}</strong>
            {hoveredEntries.map(({ series: s, point, reset }) => (
              <span key={s.key} className="quota-readout-item">
                <span className="quota-swatch" style={{ background: s.color }} aria-hidden />
                <span>{s.displayLabel}</span>
                <strong className="num">{percent(point.percent)}</strong>
                {point.resetsAt && (
                  <span className="dim">
                    (resets {when(point.resetsAt)}
                    {point.resetsAt > now ? ` · in ${countdown(point.resetsAt, now)}` : ''})
                  </span>
                )}
                {reset && (
                  <span className={`quota-readout-reset quota-readout-reset--${reset.kind}`}>
                    {RESET_LABEL[reset.kind]} {percent(reset.fromPercent)}→{percent(reset.toPercent)}
                  </span>
                )}
              </span>
            ))}
          </>
        ) : (
          <span className="dim">Hover the chart to inspect exact readings and reset timestamps.</span>
        )}
      </div>
    </div>
  )
}

function WorkerHistoryCard({
  worker,
  report,
  colorOffset,
  showResets,
  now
}: {
  worker: WorkerQuotaHistory
  report: QuotaHistoryReport
  colorOffset: number
  showResets: boolean
  now: number
}): React.JSX.Element {
  const plotted: PlottedSeries[] = worker.series.map((s, idx) => ({
    key: `${worker.workerId}:${s.seriesId}`,
    workerId: worker.workerId,
    workerLabel: worker.workerLabel,
    adapterId: worker.adapterId,
    displayLabel: s.label,
    color: SERIES_COLORS[(colorOffset + idx) % SERIES_COLORS.length]!,
    series: s
  }))
  const { since, until } = chartWindow(plotted, report)
  const resets = plotted.flatMap((p) =>
    p.series.resets.map((r) => ({ ...r, seriesLabel: p.displayLabel, color: p.color }))
  )
  const totalSamples = worker.series.reduce((sum, s) => sum + s.totalSamples, 0)
  const anyDownsampled = worker.series.some((s) => s.downsampled)

  return (
    <article className="quota-worker-card">
      <header className="quota-worker-card-head">
        <div className="quota-worker-title">
          <AgentIcon adapterId={worker.adapterId} size={16} />
          <h3>{worker.workerLabel}</h3>
          <span className="dim quota-worker-resets">{formatResetSummary(resets)}</span>
        </div>
        <div className="quota-worker-latest">
          {plotted.map((p) => {
            const last = p.series.points[p.series.points.length - 1]
            if (!last) return null
            const readAge = age(Math.max(0, now - last.sampledAt))
            return (
              <span
                key={p.key}
                className="quota-latest-chip"
                title={
                  last.resetsAt
                    ? `Latest reading ${percent(last.percent)} taken ${when(last.sampledAt)} · resets ${when(last.resetsAt)}`
                    : `Latest reading ${percent(last.percent)} taken ${when(last.sampledAt)}`
                }
              >
                <span className="quota-swatch" style={{ background: p.color }} aria-hidden />
                {plotted.length > 1 && <span>{p.displayLabel}</span>}
                <strong className="num">{percent(last.percent)}</strong>
                <span className="dim">{readAge}</span>
              </span>
            )
          })}
          <span className="dim quota-sample-count num">
            {anyDownsampled
              ? `${worker.series.reduce((sum, s) => sum + s.points.length, 0)} of ${totalSamples} pts`
              : `${totalSamples} pts`}
          </span>
        </div>
      </header>

      <QuotaHistoryChart
        series={plotted}
        since={since}
        until={until}
        now={now}
        height={185}
        showResets={showResets}
        ariaLabel={`${worker.workerLabel} 7-day quota usage over time`}
      />

      <ResetMarkerPills resets={resets} showSeriesLabel={plotted.length > 1} />
    </article>
  )
}

export function QuotaHistoryView({
  report,
  now
}: {
  report: QuotaHistoryReport
  now: number
}): React.JSX.Element {
  const [layout, setLayout] = useState<QuotaHistoryLayout>(() => readStatisticsQuotaLayout())
  const [showResets, setShowResets] = useState(true)
  const [hiddenKeys, setHiddenKeys] = useState<Set<string>>(() => new Set())

  const chooseLayout = (next: QuotaHistoryLayout): void => {
    writeStatisticsQuotaLayout(next)
    setLayout(next)
  }

  const allSeries = useMemo<PlottedSeries[]>(() => {
    const out: PlottedSeries[] = []
    let colorIdx = 0
    for (const w of report.workers) {
      for (const s of w.series) {
        const label = w.series.length > 1 ? `${w.workerLabel} · ${s.label}` : w.workerLabel
        out.push({
          key: `${w.workerId}:${s.seriesId}`,
          workerId: w.workerId,
          workerLabel: w.workerLabel,
          adapterId: w.adapterId,
          displayLabel: label,
          color: SERIES_COLORS[colorIdx % SERIES_COLORS.length]!,
          series: s
        })
        colorIdx += 1
      }
    }
    return out
  }, [report.workers])

  const withData = useMemo(
    () => report.workers.filter((w) => w.series.length > 0),
    [report.workers]
  )
  const withoutData = useMemo(
    () => report.workers.filter((w) => w.series.length === 0),
    [report.workers]
  )

  const totalSamples = allSeries.reduce((sum, s) => sum + s.series.totalSamples, 0)
  const allResets = allSeries.flatMap((s) =>
    s.series.resets.map((r) => ({ ...r, seriesLabel: s.displayLabel, color: s.color }))
  )

  const visibleCombined = allSeries.filter((s) => !hiddenKeys.has(s.key))
  const combinedBounds = chartWindow(visibleCombined.length > 0 ? visibleCombined : allSeries, report)

  const toggleSeries = (key: string): void => {
    setHiddenKeys((prev) => {
      const next = new Set(prev)
      if (next.has(key)) next.delete(key)
      else next.add(key)
      return next
    })
  }

  return (
    <div className="stack">
      <section className="doc-section">
        <div className="quota-history-toolbar">
          <div className="quota-history-toolbar-left">
            <div className="btn-group quota-layout-toggle" role="group" aria-label="Chart layout">
              <button
                type="button"
                className={`btn btn--xs ${layout === 'by-worker' ? 'btn--primary' : 'btn--secondary'}`}
                onClick={() => chooseLayout('by-worker')}
              >
                By worker
              </button>
              <button
                type="button"
                className={`btn btn--xs ${layout === 'combined' ? 'btn--primary' : 'btn--secondary'}`}
                onClick={() => chooseLayout('combined')}
              >
                Combined
              </button>
            </div>
            <label className="scatter-plots-filter">
              <input
                type="checkbox"
                checked={showResets}
                onChange={(e) => setShowResets(e.target.checked)}
              />
              Show reset lines
            </label>
          </div>
          <div className="quota-history-legend dim">
            <span className="quota-legend-item">
              <span className="quota-legend-dash" style={{ borderColor: RESET_COLOR.scheduled }} aria-hidden />
              scheduled
            </span>
            <span className="quota-legend-item">
              <span className="quota-legend-dash" style={{ borderColor: RESET_COLOR.early }} aria-hidden />
              early
            </span>
            <span className="quota-legend-item">
              <span className="quota-legend-dash" style={{ borderColor: RESET_COLOR.drop }} aria-hidden />
              drop (no reset timestamp)
            </span>
          </div>
        </div>
        <p className="dim">
          {withData.length} of {report.workers.length} worker{report.workers.length === 1 ? '' : 's'}{' '}
          with 7d readings · <span className="num">{totalSamples}</span> samples ·{' '}
          {formatResetSummary(allResets)}. Vertical dashed lines mark detected cycle resets: green
          for scheduled resets, amber for early resets, and gray for sharp percentage drops without
          reset timestamps.
        </p>
      </section>

      {withData.length === 0 ? (
        <div className="notice">
          No 7-day quota readings were recorded in this time range. Try a wider range (for example,
          1 month or All time), or wait for a worker probe to record its weekly window.
        </div>
      ) : layout === 'combined' ? (
        <article className="quota-worker-card">
          <div className="quota-combined-legend" role="group" aria-label="Toggle worker series">
            {allSeries.map((s) => {
              const hidden = hiddenKeys.has(s.key)
              return (
                <button
                  key={s.key}
                  type="button"
                  className={`quota-series-toggle${hidden ? ' is-hidden' : ''}`}
                  aria-pressed={!hidden}
                  onClick={() => toggleSeries(s.key)}
                >
                  <span className="quota-swatch" style={{ background: s.color }} aria-hidden />
                  <span>{s.displayLabel}</span>
                </button>
              )
            })}
          </div>
          <QuotaHistoryChart
            series={visibleCombined}
            since={combinedBounds.since}
            until={combinedBounds.until}
            now={now}
            height={280}
            showResets={showResets}
            ariaLabel="All workers 7-day quota usage over time"
          />
          <ResetMarkerPills
            resets={visibleCombined.flatMap((s) =>
              s.series.resets.map((r) => ({ ...r, seriesLabel: s.displayLabel, color: s.color }))
            )}
            showSeriesLabel
          />
        </article>
      ) : (
        <div className="quota-worker-grid">
          {(() => {
            let offset = 0
            return withData.map((w) => {
              const node = (
                <WorkerHistoryCard
                  key={w.workerId}
                  worker={w}
                  report={report}
                  colorOffset={offset}
                  showResets={showResets}
                  now={now}
                />
              )
              offset += Math.max(1, w.series.length)
              return node
            })
          })()}
        </div>
      )}

      {withoutData.length > 0 && withData.length > 0 && (
        <p className="dim">
          No 7d usage readings in this range for:{' '}
          {withoutData.map((w) => w.workerLabel).join(', ')}.
        </p>
      )}
    </div>
  )
}

export function QuotaHistoryPanel({
  range
}: {
  range: QuotaHistoryRange
}): React.JSX.Element {
  const [report, setReport] = useState<QuotaHistoryReport | null>(null)
  const [error, setError] = useState<string | null>(null)

  const refresh = useCallback(async () => {
    try {
      const bounds = quotaRangeBounds(range)
      const data = await rpc('quota.history', bounds)
      setReport(data)
      setError(null)
    } catch (err) {
      setError(errorMessage(err))
    }
  }, [range])

  useEffect(() => {
    void refresh()
    const timer = setInterval(() => void refresh(), 60_000)
    return () => clearInterval(timer)
  }, [refresh])

  useDaemonEvents((event) => {
    if (event.type === 'quota.changed') void refresh()
  })

  if (error) return <div className="alert">{error}</div>
  if (!report) return <p className="dim">Loading 7-day quota history…</p>
  return <QuotaHistoryView report={report} now={report.generatedAt} />
}
