import { isPendingQueuedMessage, type ThreadItem } from './threadbubble'

/** Threads at or below this message count render completely expanded with no fold bars. */
export const FOLD_AFTER_MESSAGES = 40
/** Number of opening items kept visible so the task objective stays in view. */
export const HEAD_KEEP_ITEMS = 1
/** Minimum number of recent non-queued messages kept visible at the bottom of the thread. */
export const TAIL_KEEP_MESSAGES = 24
/** Minimum number of hidden items required to justify inserting a fold bar. */
export const MIN_FOLD_ITEMS = 4
/** Chunk size when stepping back through a long middle-turn fold. */
export const EXPAND_STEP_MESSAGES = 25

export type ThreadFoldSegment =
  | { kind: 'items'; key: string; items: ThreadItem[] }
  | {
      kind: 'fold'
      key: string
      label: string
      messageCount: number
      epochNum?: number
      startTs?: number
      endTs?: number
      items: ThreadItem[]
      /** Total hidden messages in this segment (equals `messageCount`). */
      partial: boolean
    }

export interface FoldThreadOptions {
  foldAfter?: number
  headKeep?: number
  tailKeep?: number
  minFold?: number
  /** Fold keys that the reader has expanded in full. */
  expandedKeys?: ReadonlySet<string>
  /** Extra trailing messages revealed per fold key (via "Show N earlier"). */
  revealedCounts?: ReadonlyMap<string, number>
}

interface EpochBucket {
  key: string
  epochNum: number
  items: ThreadItem[]
}

const EPOCH_HEADING = /^Epoch\s+(\d+)\b/i

function epochNumberOf(item: ThreadItem, fallback: number): number {
  if (item.kind !== 'message' || item.message.event !== 'epoch.rolled_over') return fallback
  const match = EPOCH_HEADING.exec(item.message.text.trim())
  if (!match) return fallback
  const parsed = Number.parseInt(match[1]!, 10)
  return Number.isFinite(parsed) && parsed > 0 ? parsed : fallback
}

function countMessages(items: ThreadItem[]): number {
  let count = 0
  for (const item of items) {
    if (item.kind === 'message') count++
  }
  return count
}

function tsBounds(items: ThreadItem[]): { startTs?: number; endTs?: number } {
  let startTs: number | undefined
  let endTs: number | undefined
  for (const item of items) {
    const ts = item.kind === 'message' ? item.message.ts : item.lines[0]?.ts
    if (ts === undefined) continue
    if (startTs === undefined || ts < startTs) startTs = ts
    const lastTs = item.kind === 'message' ? item.message.ts : (item.lines[item.lines.length - 1]?.ts ?? ts)
    if (endTs === undefined || lastTs > endTs) endTs = lastTs
  }
  return { startTs, endTs }
}

function foldLabel(
  epochNum: number | undefined,
  messageCount: number,
  partial: boolean,
  hasEpochs: boolean
): string {
  const unit = messageCount === 1 ? 'message' : 'messages'
  if (hasEpochs && epochNum !== undefined) {
    return partial
      ? `Epoch ${epochNum} · ${messageCount} earlier ${unit}`
      : `Epoch ${epochNum} · ${messageCount} ${unit}`
  }
  return `${messageCount} earlier ${unit}`
}

function splitTailByMessageCount(items: ThreadItem[], keepMessages: number): number {
  if (keepMessages <= 0) return items.length
  let seen = 0
  for (let i = items.length - 1; i >= 0; i--) {
    if (items[i]!.kind === 'message') {
      seen++
      if (seen >= keepMessages) return i
    }
  }
  return 0
}

/**
 * Splits a rendered thread into visible runs of items and click-to-expand folded sections.
 *
 * - Threads with `<= foldAfter` messages stay completely unfolded.
 * - Multi-epoch threads fold earlier epochs (keeping the opening prompt and the most recent
 *   `tailKeep` messages visible, so a freshly rolled-over epoch never looks empty).
 * - Long single-epoch threads (or a long current epoch) fold middle turns between the opening
 *   prompt and the recent tail.
 * - Live activity tails and pending queued follow-up messages are never folded.
 */
export function foldThreadItems(
  items: ThreadItem[],
  options: FoldThreadOptions = {}
): ThreadFoldSegment[] {
  const foldAfter = options.foldAfter ?? FOLD_AFTER_MESSAGES
  const headKeep = options.headKeep ?? HEAD_KEEP_ITEMS
  const tailKeep = options.tailKeep ?? TAIL_KEEP_MESSAGES
  const minFold = options.minFold ?? MIN_FOLD_ITEMS
  const expandedKeys = options.expandedKeys
  const revealedCounts = options.revealedCounts

  // Separate trailing live tail / pending queued follow-ups so they are never folded.
  let coreEnd = items.length
  while (coreEnd > 0) {
    const item = items[coreEnd - 1]!
    const keepUnfolded =
      (item.kind === 'activity' && item.isLiveTail) ||
      (item.kind === 'message' && isPendingQueuedMessage(item.message))
    if (!keepUnfolded) break
    coreEnd--
  }
  const core = items.slice(0, coreEnd)
  const trailing = items.slice(coreEnd)

  const totalCoreMessages = countMessages(core)
  if (totalCoreMessages <= foldAfter) {
    return items.length > 0 ? [{ kind: 'items', key: 'all', items }] : []
  }

  // Keep the opening message(s) visible so the task objective is always present.
  let headEnd = 0
  let headMessages = 0
  while (headEnd < core.length && headMessages < headKeep) {
    const item = core[headEnd]!
    if (item.kind === 'message' && item.message.event === 'epoch.rolled_over') break
    headEnd++
    if (item.kind === 'message') headMessages++
  }

  const head = core.slice(0, headEnd)
  const rest = core.slice(headEnd)
  const tailStartInRest = splitTailByMessageCount(rest, tailKeep)

  const segments: ThreadFoldSegment[] = []
  if (head.length > 0) {
    segments.push({ kind: 'items', key: 'head', items: head })
  }

  // Partition `rest` into epoch buckets whenever `epoch.rolled_over` dividers exist.
  const epochs: EpochBucket[] = []
  let hasEpochDividers = false
  let currentEpochNum = 1
  let bucketStart = 0
  for (let i = 0; i < rest.length; i++) {
    const item = rest[i]!
    if (item.kind === 'message' && item.message.event === 'epoch.rolled_over') {
      hasEpochDividers = true
      if (i > bucketStart) {
        const slice = rest.slice(bucketStart, i)
        epochs.push({
          key: `fold-epoch-${currentEpochNum}-${bucketStart}`,
          epochNum: currentEpochNum,
          items: slice
        })
      }
      currentEpochNum = epochNumberOf(item, currentEpochNum + 1)
      bucketStart = i
    }
  }
  if (bucketStart < rest.length) {
    epochs.push({
      key: `fold-epoch-${currentEpochNum}-${bucketStart}`,
      epochNum: currentEpochNum,
      items: rest.slice(bucketStart)
    })
  }

  const pushVisible = (key: string, visibleItems: ThreadItem[]): void => {
    if (visibleItems.length === 0) return
    const prev = segments[segments.length - 1]
    if (prev && prev.kind === 'items') {
      prev.items.push(...visibleItems)
    } else {
      segments.push({ kind: 'items', key, items: [...visibleItems] })
    }
  }

  const pushFoldable = (
    key: string,
    bucketItems: ThreadItem[],
    epochNum: number | undefined,
    partial: boolean
  ): void => {
    const msgCount = countMessages(bucketItems)
    if (msgCount < minFold || expandedKeys?.has(key)) {
      pushVisible(`open-${key}`, bucketItems)
      return
    }
    const revealed = Math.max(0, revealedCounts?.get(key) ?? 0)
    if (revealed > 0) {
      const splitAt = splitTailByMessageCount(bucketItems, revealed)
      const hidden = bucketItems.slice(0, splitAt)
      const shown = bucketItems.slice(splitAt)
      const hiddenCount = countMessages(hidden)
      if (hiddenCount >= minFold) {
        const bounds = tsBounds(hidden)
        segments.push({
          kind: 'fold',
          key,
          label: foldLabel(epochNum, hiddenCount, true, hasEpochDividers),
          messageCount: hiddenCount,
          ...(hasEpochDividers && epochNum !== undefined ? { epochNum } : {}),
          ...bounds,
          items: hidden,
          partial: true
        })
        pushVisible(`revealed-${key}`, shown)
        return
      }
      pushVisible(`revealed-all-${key}`, bucketItems)
      return
    }
    const bounds = tsBounds(bucketItems)
    segments.push({
      kind: 'fold',
      key,
      label: foldLabel(epochNum, msgCount, partial, hasEpochDividers),
      messageCount: msgCount,
      ...(hasEpochDividers && epochNum !== undefined ? { epochNum } : {}),
      ...bounds,
      items: bucketItems,
      partial
    })
  }

  let offset = 0
  for (const bucket of epochs) {
    const bucketEnd = offset + bucket.items.length
    if (bucketEnd <= tailStartInRest) {
      // Entire bucket sits before the recent tail: fold the whole epoch/segment.
      pushFoldable(bucket.key, bucket.items, hasEpochDividers ? bucket.epochNum : undefined, false)
    } else if (offset < tailStartInRest) {
      // Bucket straddles the tail boundary: fold its earlier prefix, keep the recent tail visible.
      const prefixLen = tailStartInRest - offset
      const prefix = bucket.items.slice(0, prefixLen)
      const visible = bucket.items.slice(prefixLen)
      pushFoldable(bucket.key, prefix, hasEpochDividers ? bucket.epochNum : undefined, true)
      pushVisible(`tail-${bucket.key}`, visible)
    } else {
      // Entire bucket sits inside the recent tail.
      pushVisible(`tail-${bucket.key}`, bucket.items)
    }
    offset = bucketEnd
  }

  if (trailing.length > 0) {
    pushVisible('trailing', trailing)
  }
  return segments
}
