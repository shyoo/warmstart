import type { MessageRole, Run, TaskMessage } from '@shared/tasks'
import type { ActivityLine } from './daemon'

/** Whether a thread message is currently queued behind an active turn and awaiting delivery. */
export function isPendingQueuedMessage(m: Pick<TaskMessage, 'queued' | 'deliveredAt'>): boolean {
  return Boolean(m.queued) && m.deliveredAt === null
}

/** Which edge a chat entry occupies. Kept pure so the thread's reading order stays testable. */
export function bubbleSide(role: MessageRole): 'left' | 'right' {
  return role === 'human' ? 'right' : 'left'
}

/**
 * Which message each run's prompt chip hangs under: **the request that caused the run**, not the
 * answer it produced.
 *
 * ⛔ The chip used to sit under the run's last agent message, which read as though the agent had
 * been handed its own reply — a person who typed `/push` saw `📋 49` under the *answer* two bubbles
 * down. A prompt is what the sender sent, so it belongs on the sender's side: the last thing a
 * person said before the run started (or, on a task an agent filed, its opening message), whichever
 * no earlier run has already claimed.
 *
 * ⚠️ A run with nothing to hang under — a retry with no new note between it and the previous run,
 * a note typed into a live session after its run began — falls back to the old anchor, so the
 * prompt is never simply dropped.
 *
 * Returns message id → run id; a run absent from the values has no anchor at all and the caller
 * draws its chip wherever it draws unanchored runs (the live tail).
 */
export function promptAnchors(messages: TaskMessage[], runs: Run[]): Map<number, string> {
  const anchors = new Map<number, string>()
  const taken = new Set<number>()
  const candidates: Array<{ id: number; ts: number }> = []
  const byRun = new Map<string, { lastAgentId?: number; firstSystemId?: number }>()

  for (let i = 0; i < messages.length; i++) {
    const m = messages[i]!
    if (!isPendingQueuedMessage(m) && m.runId === null && (m.role === 'human' || i === 0)) {
      candidates.push({ id: m.id, ts: m.ts })
    }
    if (m.runId !== null) {
      let entry = byRun.get(m.runId)
      if (!entry) {
        entry = {}
        byRun.set(m.runId, entry)
      }
      if (m.role === 'agent') entry.lastAgentId = m.id
      else if (m.role === 'system' && entry.firstSystemId === undefined) entry.firstSystemId = m.id
    }
  }

  for (const run of [...runs].sort((a, b) => a.startedAt - b.startedAt)) {
    // ⚠️ `runId === null` is what makes a message a *request*: everything a run writes carries its
    // run's id, so what is left is the opening prompt and whatever a person typed since.
    let id: number | null = null
    for (let i = candidates.length - 1; i >= 0; i--) {
      const c = candidates[i]!
      if (c.ts <= run.startedAt && !taken.has(c.id)) {
        id = c.id
        break
      }
    }
    if (id === null) {
      const entry = byRun.get(run.id)
      id = entry?.lastAgentId ?? entry?.firstSystemId ?? null
    }
    if (id === null) continue
    anchors.set(id, run.id)
    taken.add(id)
  }
  return anchors
}

const DUPLICATE_PREFIX_MIN_CHARS = 64

/**
 * Whether `later` is a duplicate echo of `earlier` written for the same run (e.g. an 8 KB-truncated
 * closing reply or an unstripped `TASK COMPLETE:` / `NEEDS DECISION:` echo emitted on session exit).
 */
export function isDuplicateRunAgentMessage(earlier: TaskMessage, later: TaskMessage): boolean {
  if (earlier.role !== 'agent' || later.role !== 'agent') return false
  if (earlier.runId === null || earlier.runId !== later.runId) return false
  if (earlier.event || later.event) return false
  if (later.attachments.length > 0) return false
  const a = earlier.text.trim()
  const b = later.text.trim()
  if (!a || !b) return false
  if (a === b) return true
  if (b.length >= DUPLICATE_PREFIX_MIN_CHARS && a.startsWith(b)) return true
  if (b.startsWith(a)) {
    const rest = b.slice(a.length).trim()
    if (/^[ \t>#*_`-]*\b(?:TASK COMPLETE|NEEDS DECISION)[*_`]*[ \t]*[:：]/i.test(rest)) return true
  }
  return false
}

/**
 * Removes duplicate agent closing-reply echoes within the same run while preserving order and
 * leaving distinct multi-message agent turns, events, and messages with attachments intact.
 */
export function dedupeThreadMessages(messages: TaskMessage[]): TaskMessage[] {
  const kept: TaskMessage[] = []
  const agentByRun = new Map<string, TaskMessage[]>()
  for (const m of messages) {
    if (m.role === 'agent' && m.runId !== null && !m.event) {
      const peers = agentByRun.get(m.runId)
      if (peers && m.attachments.length === 0 && peers.some((prev) => isDuplicateRunAgentMessage(prev, m))) {
        continue
      }
      if (peers) peers.push(m)
      else agentByRun.set(m.runId, [m])
    }
    kept.push(m)
  }
  return kept
}

const LANDING_SETTLE_EVENTS = new Set(['landing.landed', 'landing.failed', 'landing.kept'])

/**
 * Returns ids of active `landing.started` messages suppressed while the live landing bubble is shown.
 * Historical `landing.started` rows preceding a settled landing event remain visible.
 */
export function suppressedLandingMessageIds(messages: TaskMessage[], landing: boolean): Set<number> {
  const suppressed = new Set<number>()
  if (!landing) return suppressed
  for (let i = messages.length - 1; i >= 0; i--) {
    const m = messages[i]
    if (!m) continue
    if (m.event && LANDING_SETTLE_EVENTS.has(m.event)) break
    if (m.event === 'landing.started') suppressed.add(m.id)
  }
  return suppressed
}

/**
 * Picks at most one message id per run to carry that run's folded step-activity disclosure:
 * 1. first `agent` message without `event`, else
 * 2. first `agent` message, else
 * 3. last `system` message.
 */
export function runActivityAnchors(messages: TaskMessage[], runs: Run[]): Map<number, Run> {
  const anchors = new Map<number, Run>()
  const targetsByRun = new Map<string, { firstProse?: number; firstAgent?: number; lastSystem?: number }>()
  for (const m of messages) {
    if (m.runId === null) continue
    let entry = targetsByRun.get(m.runId)
    if (!entry) {
      entry = {}
      targetsByRun.set(m.runId, entry)
    }
    if (m.role === 'agent') {
      if (!m.event && entry.firstProse === undefined) entry.firstProse = m.id
      if (entry.firstAgent === undefined) entry.firstAgent = m.id
    } else if (m.role === 'system') {
      entry.lastSystem = m.id
    }
  }
  for (const run of runs) {
    if (!run.activity || run.activity.length === 0) continue
    const entry = targetsByRun.get(run.id)
    const targetId = entry?.firstProse ?? entry?.firstAgent ?? entry?.lastSystem
    if (targetId !== undefined) anchors.set(targetId, run)
  }
  return anchors
}

export type ThreadItem =
  | { kind: 'message'; message: TaskMessage }
  | {
      kind: 'activity'
      id: string
      lines: ActivityLine[]
      isLiveTail: boolean
    }

/**
 * Interleaves durable thread messages with in-progress agent thinking activity.
 *
 * ⛔ **A consecutive activity blob must break around human responses.** When an agent is
 * actively thinking/streaming lines and the user responds mid-flight, putting the user's
 * message above the entire activity blob makes earlier lines appear to have happened *after*
 * the user's reply.
 *
 * This function preserves the causal order:
 * 1. Activity lines that arrived before a message are grouped and placed before that message.
 * 2. The message is placed next (e.g. human prompt).
 * 3. Activity lines arriving after that message continue in subsequent chunks or the live tail.
 */
export function buildThreadItems(
  messages: TaskMessage[],
  activity: ActivityLine[],
  showLive: boolean,
  landing = false,
  liveRunStartedAt?: number
): ThreadItem[] {
  const deduped = dedupeThreadMessages(messages)
  const hiddenLandingIds = suppressedLandingMessageIds(deduped, landing)
  const visibleMessages =
    hiddenLandingIds.size > 0 ? deduped.filter((m) => !hiddenLandingIds.has(m.id)) : deduped

  // ⛔ Keep still-queued follow-up prompts (`queued && deliveredAt === null`) at the very bottom —
  // below any completed messages and below the active turn's live activity tail — never interleaved
  // into or ahead of the turn they are waiting to follow (t1464).
  const activeMessages: TaskMessage[] = []
  const queuedMessages: TaskMessage[] = []
  for (const m of visibleMessages) {
    if (isPendingQueuedMessage(m)) queuedMessages.push(m)
    else activeMessages.push(m)
  }
  const tailQueuedItems: ThreadItem[] = queuedMessages.map((m) => ({ kind: 'message', message: m }))

  if (!showLive) {
    return [...activeMessages.map((m): ThreadItem => ({ kind: 'message', message: m })), ...tailQueuedItems]
  }

  if (activity.length === 0) {
    const items: ThreadItem[] = activeMessages.map((m) => ({ kind: 'message', message: m }))
    items.push({ kind: 'activity', id: 'activity-live-tail', lines: [], isLiveTail: true })
    return [...items, ...tailQueuedItems]
  }

  const items: ThreadItem[] = []
  let activityIdx = 0
  let chunkIdx = 0
  let maxIdSoFar = 0

  for (let i = 0; i < activeMessages.length; i++) {
    const m = activeMessages[i]
    if (!m) continue
    maxIdSoFar = Math.max(maxIdSoFar, m.id)
    // ⛔ Do not emit activity before the first message of the thread — a task cannot have
    // activity before its opening prompt. For subsequent messages, emit any activity that
    // began before the message was saved ONLY when breaking around mid-flight human replies.
    // Narration before an agent or system message belongs to that completed turn and is
    // already captured in its run activity disclosure; emitting it as a live bubble resurrects
    // past activity above the message.
    if (i > 0) {
      const boundaryId = maxIdSoFar
      const chunkLines: ActivityLine[] = []
      while (activityIdx < activity.length) {
        const line = activity[activityIdx]
        // The daemon records which saved message preceded the line. Wall clocks can move, and
        // Date.now has only millisecond resolution; an equal or shifted timestamp must not put
        // the agent's newest words above the reply it is answering.
        if (!line || (line.afterMessageId !== undefined
          ? line.afterMessageId >= boundaryId
          : line.ts >= m.ts)) break
        chunkLines.push(line)
        activityIdx++
      }
      const prev = activeMessages[i - 1]
      const isMidFlightHumanReply =
        m.role === 'human' &&
        (prev?.role === 'human' || liveRunStartedAt === undefined || m.ts >= liveRunStartedAt)
      if (isMidFlightHumanReply && chunkLines.length > 0) {
        items.push({
          kind: 'activity',
          id: `activity-chunk-${chunkIdx++}`,
          lines: chunkLines,
          isLiveTail: false
        })
      }
    }
    items.push({ kind: 'message', message: m })
  }

  // Any activity arriving after the last non-queued message forms the live tail
  const remainingLines = activity.slice(activityIdx)
  items.push({
    kind: 'activity',
    id: `activity-live-${chunkIdx}`,
    lines: remainingLines,
    isLiveTail: true
  })

  return [...items, ...tailQueuedItems]
}
