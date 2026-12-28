import { describe, expect, it } from 'vitest'
import { ACTIVITY_TAIL_CAP, applyActivityEvent, mergeSeededActivity, type ActivityLine } from './daemon.js'

/**
 * The thread renders one row per tail entry, so how events fold into the tail *is* how the
 * streamed output reads. Reported 2026-09-07: a muse turn arrived as one fragment per few tokens
 * and each pushed its own row, reading one word per line.
 */
describe('applyActivityEvent', () => {
  it('replaces the open row on append, so streamed prose grows in place', () => {
    let state: Record<string, ActivityLine[]> = {}
    state = applyActivityEvent(state, { taskId: 't', text: 'landing', ts: 1 })
    state = applyActivityEvent(state, { taskId: 't', text: 'landing corners', ts: 2, append: true })
    state = applyActivityEvent(state, {
      taskId: 't',
      text: 'landing corners pass. The',
      ts: 3,
      append: true
    })
    expect(state['t']?.map((l) => l.text)).toEqual(['landing corners pass. The'])
  })

  it('carries a reply boundary through both new lines and streaming replacements', () => {
    let state: Record<string, ActivityLine[]> = {}
    state = applyActivityEvent(state, { taskId: 't', text: 'Before reply', ts: 100, afterMessageId: 1 })
    state = applyActivityEvent(state, { taskId: 't', text: 'After', ts: 99, afterMessageId: 2 })
    state = applyActivityEvent(state, { taskId: 't', text: 'After reply', ts: 98, afterMessageId: 2, append: true })
    expect(state.t).toEqual([
      { text: 'Before reply', ts: 100, afterMessageId: 1 },
      { text: 'After reply', ts: 98, afterMessageId: 2 }
    ])
  })

  it('pushes a settled row beside the streaming one', () => {
    let state: Record<string, ActivityLine[]> = {}
    state = applyActivityEvent(state, { taskId: 't', text: 'landing', ts: 1 })
    state = applyActivityEvent(state, { taskId: 't', text: '· bash', ts: 2 })
    expect(state['t']?.map((l) => l.text)).toEqual(['landing', '· bash'])
  })

  it('pushes when an append arrives with no row to replace', () => {
    // A watcher that missed the fragment that opened the line still shows the line.
    const state = applyActivityEvent({}, { taskId: 't', text: 'landing corners', ts: 1, append: true })
    expect(state['t']?.map((l) => l.text)).toEqual(['landing corners'])
  })

  it('starts a new attempt with an empty pane', () => {
    const filled = { t: [{ text: 'from the run before', ts: 1 }] }
    expect(applyActivityEvent(filled, { taskId: 't', text: '', ts: 2, reset: true })).toEqual({
      t: []
    })
  })

  it('retains more than 40 lines and bounds the tail at ACTIVITY_TAIL_CAP (and custom cap)', () => {
    let state: Record<string, ActivityLine[]> = {}
    for (let i = 0; i < ACTIVITY_TAIL_CAP + 50; i++) {
      state = applyActivityEvent(state, { taskId: 't', text: `line ${i}`, ts: i })
    }
    expect(state['t']).toHaveLength(ACTIVITY_TAIL_CAP)
    expect(state['t']?.[0]?.text).toBe('line 50')
    expect(state['t']?.[ACTIVITY_TAIL_CAP - 1]?.text).toBe(`line ${ACTIVITY_TAIL_CAP + 49}`)

    let single: Record<string, ActivityLine[]> = {}
    for (let i = 0; i < 5; i++) {
      single = applyActivityEvent(single, { taskId: 't', text: `s${i}`, ts: i }, 1)
    }
    expect(single['t']).toEqual([{ text: 's4', ts: 4 }])
  })
})

describe('mergeSeededActivity', () => {
  it('returns seeded lines when nothing arrived in flight', () => {
    const seeded: ActivityLine[] = [
      { text: 'a', ts: 1 },
      { text: 'b', ts: 2 }
    ]
    expect(mergeSeededActivity([], seeded)).toEqual(seeded)
  })

  it('keeps in-flight events strictly after the overlapping last seeded line without duplicating', () => {
    const seeded: ActivityLine[] = [
      { text: 'a', ts: 1, afterMessageId: 10 },
      { text: 'b', ts: 2, afterMessageId: 10 }
    ]
    const existing: ActivityLine[] = [
      { text: 'b', ts: 2, afterMessageId: 10 },
      { text: 'c', ts: 3, afterMessageId: 10 },
      { text: 'd', ts: 4, afterMessageId: 10 }
    ]
    expect(mergeSeededActivity(existing, seeded)).toEqual([
      { text: 'a', ts: 1, afterMessageId: 10 },
      { text: 'b', ts: 2, afterMessageId: 10 },
      { text: 'c', ts: 3, afterMessageId: 10 },
      { text: 'd', ts: 4, afterMessageId: 10 }
    ])
  })

  it('appends strictly newer in-flight events when there is no overlap and respects cap', () => {
    const seeded: ActivityLine[] = [
      { text: 'a', ts: 1 },
      { text: 'b', ts: 2 }
    ]
    const existing: ActivityLine[] = [
      { text: 'old', ts: 1 },
      { text: 'c', ts: 3 },
      { text: 'd', ts: 4 }
    ]
    expect(mergeSeededActivity(existing, seeded)).toEqual([
      { text: 'a', ts: 1 },
      { text: 'b', ts: 2 },
      { text: 'c', ts: 3 },
      { text: 'd', ts: 4 }
    ])
    expect(mergeSeededActivity(existing, seeded, 3)).toEqual([
      { text: 'b', ts: 2 },
      { text: 'c', ts: 3 },
      { text: 'd', ts: 4 }
    ])
  })
})
