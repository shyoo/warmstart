import type { SessionStreamLine } from '@shared/protocol'

/**
 * How many rows a live session view holds.
 *
 * ⚠️ Bounded on the watcher's side as well as the daemon's, and for a different reason: the daemon
 * bounds its own memory, this bounds a React array that is re-rendered on every line. The daemon
 * keeps more than this, so a backfill can be trimmed here without the two disagreeing about what
 * happened — the older rows simply are not drawn.
 */
export const STREAM_VIEW_LINES = 400

/**
 * Validate that a wire payload matches the minimum shape needed to render and key a row.
 *
 * ⛔ Prevents malformed or legacy `session.stream` payloads (e.g. missing `line`) from entering
 * React state and crashing on `line.seq`.
 */
export function isSessionStreamLine(value: unknown): value is SessionStreamLine {
  if (!value || typeof value !== 'object') return false
  const rec = value as Record<string, unknown>
  return (
    typeof rec.seq === 'number' &&
    Number.isFinite(rec.seq) &&
    typeof rec.kind === 'string' &&
    typeof rec.text === 'string'
  )
}

/**
 * Fold one `session.stream` event into the rows a pane is drawing.
 *
 * ⛔ **Keyed on `seq`, because the backfill and the live feed overlap.** A pane opens, asks for the
 * log, and starts receiving events in the same breath: every line published between the request and
 * the answer arrives twice. `seq` is monotonic per daemon, so a line already held is the same line —
 * appending it again would draw the agent saying everything twice at exactly the moment somebody
 * opened the pane to read it.
 *
 * ⚠️ Out-of-order arrival is possible in principle and cheap to be right about, so rows are kept
 * sorted rather than assumed sorted.
 */
export function mergeStreamLines(
  prev: SessionStreamLine[],
  line: SessionStreamLine
): SessionStreamLine[] {
  if (!isSessionStreamLine(line)) return prev
  if (prev.some((l) => l.seq === line.seq)) return prev
  const last = prev[prev.length - 1]
  const next = last && last.seq < line.seq ? [...prev, line] : [...prev, line].sort((a, b) => a.seq - b.seq)
  return next.length > STREAM_VIEW_LINES ? next.slice(-STREAM_VIEW_LINES) : next
}

/**
 * Merge a `session.streamlog` backfill response into rows already received from live events.
 *
 * Deduplicates by `seq`, drops malformed entries, keeps ascending `seq` order, and bounds to
 * `STREAM_VIEW_LINES` so live events that arrived while the backfill RPC was in flight are kept.
 */
export function mergeStreamBackfill(
  prev: SessionStreamLine[],
  incoming: unknown
): SessionStreamLine[] {
  if (!Array.isArray(incoming)) return prev
  const bySeq = new Map<number, SessionStreamLine>()
  for (const row of prev) {
    if (isSessionStreamLine(row)) bySeq.set(row.seq, row)
  }
  for (const row of incoming) {
    if (isSessionStreamLine(row) && !bySeq.has(row.seq)) bySeq.set(row.seq, row)
  }
  const merged = [...bySeq.values()].sort((a, b) => a.seq - b.seq)
  return merged.length > STREAM_VIEW_LINES ? merged.slice(-STREAM_VIEW_LINES) : merged
}
