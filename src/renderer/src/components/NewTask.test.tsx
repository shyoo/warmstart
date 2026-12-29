import { describe, expect, it } from 'vitest'
import { plannedStart, resizeRoster } from './NewTask'

describe('NewTask pure composer helpers', () => {
  it('resizeRoster grows and shrinks debate seats while preserving existing assignments', () => {
    const initial = [
      { workerId: 'w1', model: 'claude-sonnet-5', effort: 'high' as const, lens: 'durability' },
      { workerId: 'w2', model: 'gpt-5.6-terra' }
    ]
    const grown = resizeRoster(initial, 4)
    expect(grown).toHaveLength(4)
    expect(grown[0]).toEqual(initial[0])
    expect(grown[1]).toEqual(initial[1])
    expect(grown[2]?.workerId).toBe('')
    expect(grown[3]?.workerId).toBe('')

    const shrunk = resizeRoster(grown, 2)
    expect(shrunk).toEqual(initial)
  })

  it('plannedStart handles now, invalid/empty custom, valid custom, and preset delays', () => {
    const now = 1_700_000_000_000
    expect(plannedStart('now', '', now)).toBeNull()
    expect(plannedStart('custom', '', now)).toBe('invalid')
    expect(plannedStart('custom', 'not-a-date', now)).toBe('invalid')
    expect(plannedStart('custom', '2026-12-28T10:30:00Z', now)).toBe(
      new Date('2026-12-28T10:30:00Z').getTime()
    )
    expect(plannedStart('1h', '', now)).toBe(now + 3_600_000)
  })
})
