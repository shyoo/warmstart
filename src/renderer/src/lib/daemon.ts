import { sessionEnded } from '@shared/protocol'
import { useCallback, useEffect, useRef, useState } from 'react'
import type { AppInfo, AppUpdateState, DaemonUiStatus } from '@shared/ipc'
import type {
  DaemonEvent,
  QuotaSnapshot,
  RpcMethod,
  RpcParams,
  RpcResult,
  Session,
  Worker
} from '@shared/protocol'
import { errorMessage } from '@shared/errors.js'
import type { WorkerStatusFacts } from '@shared/workerstatus'
import { currentTargetId } from './target'
import { uiTimings } from './performance'
import { syncOrchestratorPresetLabels } from './modelname'

/**
 * The renderer's view of the fleet.
 *
 * Everything arrives through the preload bridge; there is no port, no token and no socket here.
 * State is kept deliberately small and derived from daemon events, so a UI reload never disagrees
 * with the daemon about what is running.
 */

export async function rpc<M extends RpcMethod>(method: M, params?: RpcParams<M>): Promise<RpcResult<M>> {
  // ⛔ Names the computer this window believes it is showing; see `lib/target.ts`.
  const finish = uiTimings().begin(`UI RPC ${method}`)
  try {
    const result = await window.agentyard.rpc(method, params, currentTargetId())
    finish()
    return result
  } catch (err) { finish(true); throw err }
}

export interface FleetEntry {
  worker: Worker
  quota: (QuotaSnapshot & { ageMs?: number; stale?: boolean }) | null
  sessions: Session[]
  /**
   * Why the daemon would not hand this account a turn right now, or `null` if it would.
   *
   * ⛔ Computed by the daemon from `eligibility.ts` and never re-derived here — see the note on
   * `fleet.list` in protocol.ts. ⚠️ Optional on the type because a renderer bundle can outlive the
   * daemon build it is talking to during development; `undefined` means *not answered*, which is
   * why the fleet counts treat it as neither ready nor unavailable rather than assuming ready.
   */
  unavailable?: string | null
  /** Whether every slot `maxConcurrent` allows is already busy. Daemon-computed; see `unavailable`. */
  atCapacity?: boolean
  /** Slots held by a task with no live process. Daemon-computed; optional for the same reason. */
  reservedSlots?: number
  /** What the adapter declares that changes what the status means (t961). See `workerStatus`. */
  statusFacts?: WorkerStatusFacts
}

/** A worker event already carries its new row. Only these changes invalidate fleet.list's
 * daemon-computed availability, capacity, or ordering; model settings do none of those. */
export function workerChangeNeedsFleetRefresh(before: Worker, after: Worker): boolean {
  return before.sortOrder !== after.sortOrder ||
    before.retiredAt !== after.retiredAt ||
    before.label !== after.label ||
    before.enabled !== after.enabled ||
    before.humanOccupied !== after.humanOccupied ||
    before.maxConcurrent !== after.maxConcurrent ||
    JSON.stringify(before.identity) !== JSON.stringify(after.identity) ||
    JSON.stringify(before.health) !== JSON.stringify(after.health)
}

/**
 * How the fleet is doing, in the three numbers the sidebar and status bar show:
 * running / active / total workers.
 *
 * ⚠️ `running` counts **workers, not sessions**, so it is comparable to `total`: a worker with
 * `maxConcurrent: 3` running three tasks is one busy account. Only `work` sessions count — a login
 * terminal or a 30-second quota probe is not the fleet doing work.
 *
 * ⚠️ `active` counts enabled workers (`worker.enabled === true`).
 *
 * ⚠️ `total` counts all configured workers in the fleet (`fleet.length`).
 */
export function fleetCounts(fleet: FleetEntry[]): {
  running: number
  active: number
  total: number
} {
  let running = 0
  let active = 0
  for (const entry of fleet) {
    if (
      entry.sessions?.some(
        (s) => s.purpose === 'work' && !sessionEnded(s.state)
      )
    ) {
      running++
    }
    if (entry.worker?.enabled) active++
  }
  return { running, active, total: fleet.length }
}

export function useAppInfo(): AppInfo | null {
  const [info, setInfo] = useState<AppInfo | null>(null)
  useEffect(() => {
    void window.agentyard.getAppInfo().then(setInfo)
  }, [])
  return info
}

export function useUpdateStatus(): AppUpdateState | null {
  const [status, setStatus] = useState<AppUpdateState | null>(null)
  useEffect(() => {
    void window.agentyard.getUpdateStatus().then(setStatus)
    return window.agentyard.onUpdateStatus(setStatus)
  }, [])
  return status
}

export function useDaemonStatus(): DaemonUiStatus {
  const [status, setStatus] = useState<DaemonUiStatus>({ state: 'starting' })
  useEffect(() => {
    void window.agentyard.daemonStatus().then(setStatus)
    return window.agentyard.onDaemonStatus(setStatus)
  }, [])
  return status
}

/** Subscribe to daemon pushes. The handler is kept in a ref so callers need not memoise it. */
export function useDaemonEvents(handler: (event: DaemonEvent) => void): void {
  const ref = useRef(handler)
  useEffect(() => {
    ref.current = handler
  })
  useEffect(() => window.agentyard.onDaemonEvent((event) => ref.current(event)), [])
}

export function useFleet(connected: boolean): {
  fleet: FleetEntry[]
  error: string | null
  refresh: () => Promise<void>
  applyWorker: (worker: Worker) => void
} {
  const [fleet, setFleet] = useState<FleetEntry[]>([])
  const [error, setError] = useState<string | null>(null)

  // ⚠️ A ref, not the state, for the event handler to read. Deciding patch-or-refetch inside a
  // `setFleet` updater would put a network call in a function React is free to run twice.
  const fleetRef = useRef<FleetEntry[]>(fleet)
  useEffect(() => {
    fleetRef.current = fleet
    syncOrchestratorPresetLabels(fleet.map((e) => e.worker))
  }, [fleet])

  const refresh = useCallback(async () => {
    if (!connected) return
    try {
      const next = await rpc('fleet.list')
      syncOrchestratorPresetLabels(next.map((e) => e.worker))
      setFleet(next)
      setError(null)
    } catch (err) {
      setError(errorMessage(err))
    }
  }, [connected])

  const applyWorker = useCallback((worker: Worker) => {
    setFleet((prev) => {
      const next = prev.map((e) => (e.worker.id === worker.id ? { ...e, worker } : e))
      syncOrchestratorPresetLabels(next.map((e) => e.worker))
      return next
    })
  }, [])

  useEffect(() => {
    void refresh()
  }, [refresh])

  useDaemonEvents((event) => {
    // Quota and session changes are frequent; a targeted patch avoids a round-trip per event.
    if (event.type === 'quota.changed') {
      setFleet((prev) =>
        prev.map((e) => (e.worker.id === event.quota.workerId ? { ...e, quota: event.quota } : e))
      )
    } else if (event.type === 'session.changed') {
      // ⚠️ Patched in place, because this now arrives once per metered turn. A session already on a
      // card is replaced where it stands; only a session this list has never seen — a new one, or
      // one that just closed and must drop off — is worth a round-trip.
      const known = fleetRef.current.some((e) => e.sessions.some((s) => s.id === event.session.id))
      if (!known || event.session.state !== 'live') void refresh()
      else
        setFleet((prev) =>
          prev.map((e) => ({
            ...e,
            sessions: e.sessions.map((s) => (s.id === event.session.id ? event.session : s))
          }))
        )
    } else if (event.type === 'session.exit') {
      void refresh()
    } else if (event.type === 'worker.changed') {
      const previous = fleetRef.current.find((e) => e.worker.id === event.worker.id)
      if (!previous || workerChangeNeedsFleetRefresh(previous.worker, event.worker)) void refresh()
      else applyWorker(event.worker)
    }
  })

  return { fleet, error, refresh, applyWorker }
}

/**
 * Whether a quality-review batch is currently grading, for the sidebar's own indicator.
 *
 * ⚠️ A poll, for the same reason `QualityReview.tsx` polls: the batch lives in the daemon's memory,
 * not the database, so nothing emits when an entry starts or finishes grading. This is the one place
 * that needs to know it *without* the Quality Review page being open, so it keeps its own low-rate
 * timer rather than reading state that only exists while that page is mounted.
 */
export function useQualityBatchRunning(connected: boolean): boolean {
  const [running, setRunning] = useState(false)
  useEffect(() => {
    if (!connected) {
      setRunning(false)
      return
    }
    let cancelled = false
    const poll = async () => {
      try {
        const batch = await rpc('quality.batch')
        if (!cancelled) setRunning(batch?.state === 'running')
      } catch {
        // Transient failure; the next tick corrects it.
      }
    }
    void poll()
    const timer = setInterval(() => void poll(), 3000)
    return () => {
      cancelled = true
      clearInterval(timer)
    }
  }, [connected])
  return running
}

/** A ticking clock for countdowns, shared by every component that needs one. */
export function useNow(intervalMs = 1000): number {
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), intervalMs)
    return () => clearInterval(timer)
  }, [intervalMs])
  return now
}

export interface ActivityLine {
  text: string
  ts: number
  afterMessageId?: number
}

export const ACTIVITY_TAIL_CAP = 2000

/**
 * One `task.activity` event folded into a watcher's per-task tails. Pure so the L1 suite can pin
 * the framing without spawning a pane.
 *
 * ⛔ **`append` replaces the last row, it never pushes.** The daemon sends the whole open line with
 * each fragment, so a streamed sentence (`landing`, ` corners`, ` pass. The`, …) occupies one row
 * that grows — pushing each fragment would render the sentence one word per line, which is the
 * defect this exists to prevent. A watcher that missed a fragment still lands on the right text,
 * because what arrives is the line, not the delta.
 */
export function applyActivityEvent(
  prev: Record<string, ActivityLine[]>,
  event: { taskId: string; text: string; ts: number; afterMessageId?: number; reset?: true; append?: true },
  cap = ACTIVITY_TAIL_CAP
): Record<string, ActivityLine[]> {
  // A new attempt starts with an empty pane. See clearActivity.
  if (event.reset) return { ...prev, [event.taskId]: [] }
  const cur = prev[event.taskId] ?? []
  if (event.append && cur.length > 0) {
    return { ...prev, [event.taskId]: [...cur.slice(0, -1), activityLine(event)].slice(-cap) }
  }
  // ⚠️ Bounded here as well as in the daemon. This is agent output arriving as fast as a model
  // can produce it, and an unbounded array in a React state is a memory leak with a pretty UI.
  const tail = [...cur, activityLine(event)].slice(-cap)
  return { ...prev, [event.taskId]: tail }
}

/**
 * Merge a one-shot `task.get` snapshot (`seeded`) with live `task.activity` events (`existing`)
 * that arrived while the snapshot was in flight, without dropping earlier steps or duplicating
 * overlapping lines.
 */
export function mergeSeededActivity(
  existing: ActivityLine[],
  seeded: ActivityLine[],
  cap = ACTIVITY_TAIL_CAP
): ActivityLine[] {
  if (existing.length === 0) return seeded.slice(-cap)
  if (seeded.length === 0) return existing.slice(-cap)
  const lastSeed = seeded[seeded.length - 1]
  if (!lastSeed) return existing.slice(-cap)
  let matchIdx = -1
  for (let i = existing.length - 1; i >= 0; i--) {
    const line = existing[i]
    if (
      line &&
      line.ts === lastSeed.ts &&
      line.text === lastSeed.text &&
      line.afterMessageId === lastSeed.afterMessageId
    ) {
      matchIdx = i
      break
    }
  }
  const extras =
    matchIdx >= 0 ? existing.slice(matchIdx + 1) : existing.filter((l) => l.ts > lastSeed.ts)
  return [...seeded, ...extras].slice(-cap)
}

function activityLine(event: { text: string; ts: number; afterMessageId?: number }): ActivityLine {
  return {
    text: event.text,
    ts: event.ts,
    ...(event.afterMessageId !== undefined ? { afterMessageId: event.afterMessageId } : {})
  }
}

/**
 * What agents are saying right now, per task.
 *
 * ⛔ **Appended from the event stream, never re-fetched.** The daemon holds a tail of its own and
 * `task.get` returns it, but a pane that rebuilt from each fetch would flicker back to whatever the
 * daemon happened to hold at that instant — and a task's data is re-fetched on every `task.changed`
 * the fleet emits, which is often. `seed` fills the pane once when a task is opened mid-run so it
 * does not start blank (merging any events that arrived while `task.get` was in flight); events
 * take over from there.
 *
 * ⚠️ Two screens need this now — the table draws the latest line on a running row, the thread draws
 * the whole tail — so it is a hook rather than state in whichever component happened to own both.
 * Each caller keeps its own copy; they are fed by the same broadcast and cannot disagree.
 */
export function useActivity(options?: { taskId?: string; cap?: number }): {
  activity: Record<string, ActivityLine[]>
  activityCounts: Record<string, number>
  seed: (taskId: string, lines: ActivityLine[], totalCount?: number) => void
} {
  const taskId = options?.taskId
  const cap = options?.cap ?? ACTIVITY_TAIL_CAP
  const [activity, setActivity] = useState<Record<string, ActivityLine[]>>({})
  const [activityCounts, setActivityCounts] = useState<Record<string, number>>({})
  const seededRef = useRef<Set<string>>(new Set())
  const taskIdRef = useRef<string | undefined>(taskId)

  useEffect(() => {
    taskIdRef.current = taskId
    if (taskId === undefined) return
    seededRef.current.clear()
    setActivity((prev) => {
      const keep = prev[taskId]
      const keys = Object.keys(prev)
      if (keys.length === 0 || (keys.length === 1 && keys[0] === taskId)) return prev
      return keep !== undefined ? { [taskId]: keep } : {}
    })
    setActivityCounts((prev) => {
      const keep = prev[taskId]
      const keys = Object.keys(prev)
      if (keys.length === 0 || (keys.length === 1 && keys[0] === taskId)) return prev
      return keep !== undefined ? { [taskId]: keep } : {}
    })
  }, [taskId])

  const seed = useCallback(
    (id: string, lines: ActivityLine[], totalCount?: number) => {
      if (taskIdRef.current !== undefined && id !== taskIdRef.current) return
      if (seededRef.current.has(id)) return
      seededRef.current.add(id)
      if (lines.length === 0 && !totalCount) return
      setActivity((prev) => ({
        ...prev,
        [id]: mergeSeededActivity(prev[id] ?? [], lines, cap)
      }))
      setActivityCounts((prev) => ({
        ...prev,
        [id]: Math.max(prev[id] ?? 0, totalCount ?? lines.length, lines.length)
      }))
    },
    [cap]
  )

  useDaemonEvents((event) => {
    if (event.type !== 'task.activity') return
    if (taskIdRef.current !== undefined && event.taskId !== taskIdRef.current) return
    setActivity((prev) => applyActivityEvent(prev, event, cap))
    if (event.reset) {
      seededRef.current.add(event.taskId)
      setActivityCounts((prev) => ({ ...prev, [event.taskId]: 0 }))
    } else if (event.totalCount !== undefined) {
      setActivityCounts((prev) => ({ ...prev, [event.taskId]: event.totalCount! }))
    } else if (!event.append) {
      setActivityCounts((prev) => ({ ...prev, [event.taskId]: (prev[event.taskId] ?? 0) + 1 }))
    } else {
      setActivityCounts((prev) => ({ ...prev, [event.taskId]: Math.max(prev[event.taskId] ?? 0, 1) }))
    }
  })

  return { activity, activityCounts, seed }
}
