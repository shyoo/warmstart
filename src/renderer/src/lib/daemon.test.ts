import { describe, expect, it } from 'vitest'
import type { Session, Worker } from '@shared/protocol'
import {
  applyActivityEvent,
  fleetCounts,
  mergeSeededActivity,
  workerChangeNeedsFleetRefresh,
  type FleetEntry
} from './daemon'

function worker(over: Partial<Worker> = {}): Worker {
  return {
    id: 'w1',
    adapterId: 'claude-code',
    label: 'Claude',
    isolationRoot: '/tmp/iso',
    enabled: true,
    humanOccupied: false,
    maxConcurrent: 2,
    sortOrder: 0,
    retiredAt: null,
    identity: { loggedIn: true },
    health: { state: 'ok', reason: '' },
    ...over
  } as Worker
}

function session(over: Partial<Session> = {}): Session {
  return {
    id: 's1',
    workerId: 'w1',
    purpose: 'work',
    state: 'live',
    ...over
  } as Session
}

describe('daemon client helpers', () => {
  it('fleetCounts counts workers (not sessions) and ignores non-work/ended sessions', () => {
    const fleet: FleetEntry[] = [
      {
        worker: worker({ id: 'w1', enabled: true }),
        quota: null,
        sessions: [session({ id: 's1' }), session({ id: 's2' })]
      },
      {
        worker: worker({ id: 'w2', enabled: true }),
        quota: null,
        sessions: [session({ id: 's3', purpose: 'login' }), session({ id: 's4', state: 'closed' })]
      },
      {
        worker: worker({ id: 'w3', enabled: false }),
        quota: null,
        sessions: []
      }
    ]
    expect(fleetCounts(fleet)).toEqual({ running: 1, active: 2, total: 3 })
  })

  it('workerChangeNeedsFleetRefresh ignores model-only patches and triggers on availability fields', () => {
    const base = worker()
    expect(workerChangeNeedsFleetRefresh(base, worker({ defaultModel: 'claude-opus-5-5' }))).toBe(false)
    expect(workerChangeNeedsFleetRefresh(base, worker({ label: 'Renamed' }))).toBe(true)
    expect(workerChangeNeedsFleetRefresh(base, worker({ enabled: false }))).toBe(true)
    expect(workerChangeNeedsFleetRefresh(base, worker({ maxConcurrent: 4 }))).toBe(true)
    expect(workerChangeNeedsFleetRefresh(base, worker({ retiredAt: 1234 }))).toBe(true)
    expect(workerChangeNeedsFleetRefresh(base, worker({ sortOrder: 2 }))).toBe(true)
  })

  it('applyActivityEvent appends, replaces in-place on append, resets, and caps', () => {
    let state = applyActivityEvent({}, { taskId: 't1', text: 'first', ts: 1 })
    state = applyActivityEvent(state, { taskId: 't1', text: 'first grown', ts: 2, append: true })
    expect(state.t1).toEqual([{ text: 'first grown', ts: 2 }])

    state = applyActivityEvent(state, { taskId: 't1', text: 'second', ts: 3 }, 2)
    state = applyActivityEvent(state, { taskId: 't1', text: 'third', ts: 4 }, 2)
    expect(state.t1).toEqual([
      { text: 'second', ts: 3 },
      { text: 'third', ts: 4 }
    ])

    state = applyActivityEvent(state, { taskId: 't1', text: '', ts: 5, reset: true })
    expect(state.t1).toEqual([])
  })

  it('mergeSeededActivity deduplicates overlapping seed tail and keeps newer live events', () => {
    const seeded = [
      { text: 'a', ts: 1 },
      { text: 'b', ts: 2 }
    ]
    const existing = [
      { text: 'b', ts: 2 },
      { text: 'c', ts: 3 }
    ]
    expect(mergeSeededActivity(existing, seeded)).toEqual([
      { text: 'a', ts: 1 },
      { text: 'b', ts: 2 },
      { text: 'c', ts: 3 }
    ])

    // Without exact overlap, preserve strictly newer live lines.
    expect(mergeSeededActivity([{ text: 'd', ts: 10 }, { text: 'old', ts: 1 }], seeded)).toEqual([
      { text: 'a', ts: 1 },
      { text: 'b', ts: 2 },
      { text: 'd', ts: 10 }
    ])
  })
})
