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
  for (const run of [...runs].sort((a, b) => a.startedAt - b.startedAt)) {
    const id = anchorFor(messages, run, taken)
    if (id === null) continue
    anchors.set(id, run.id)
    taken.add(id)
  }
  return anchors
}

function anchorFor(messages: TaskMessage[], run: Run, taken: Set<number>): number | null {
  // ⚠️ `runId === null` is what makes a message a *request*: everything a run writes carries its
  // run's id, so what is left is the opening prompt and whatever a person typed since.
  const request = messages
    .filter(
      (m, i) =>
        !isPendingQueuedMessage(m) &&
        m.runId === null &&
        (m.role === 'human' || i === 0) &&
        m.ts <= run.startedAt &&
        !taken.has(m.id)
    )
    .at(-1)
  if (request) return request.id
  const forRun = messages.filter((m) => m.runId === run.id)
  return (
    forRun.filter((m) => m.role === 'agent').at(-1)?.id ??
    forRun.find((m) => m.role === 'system')?.id ??
    null
  )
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
  showLive: boolean
): ThreadItem[] {
  // ⛔ Keep still-queued follow-up prompts (`queued && deliveredAt === null`) at the very bottom —
  // below any completed messages and below the active turn's live activity tail — never interleaved
  // into or ahead of the turn they are waiting to follow (t1464).
  const activeMessages: TaskMessage[] = []
  const queuedMessages: TaskMessage[] = []
  for (const m of messages) {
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
      const isMidFlightHumanReply = m.role === 'human' && prev?.role === 'human'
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
