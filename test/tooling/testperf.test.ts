import { describe, expect, it } from 'vitest'
import {
  DEFAULT_SLOW_TEST_WARN_MS,
  formatSlowTestWarning,
  parseSlowTestWarnMs
} from '../../test/l1-perf-warning.js'

describe('slow test warning reporter', () => {
  it('parses WARMSTART_TEST_WARN_MS with safe fallbacks', () => {
    expect(parseSlowTestWarnMs({})).toBe(DEFAULT_SLOW_TEST_WARN_MS)
    expect(parseSlowTestWarnMs({ WARMSTART_TEST_WARN_MS: '' })).toBe(DEFAULT_SLOW_TEST_WARN_MS)
    expect(parseSlowTestWarnMs({ WARMSTART_TEST_WARN_MS: 'not-a-number' })).toBe(DEFAULT_SLOW_TEST_WARN_MS)
    expect(parseSlowTestWarnMs({ WARMSTART_TEST_WARN_MS: '-5' })).toBe(DEFAULT_SLOW_TEST_WARN_MS)
    expect(parseSlowTestWarnMs({ WARMSTART_TEST_WARN_MS: '0' })).toBe(0)
    expect(parseSlowTestWarnMs({ WARMSTART_TEST_WARN_MS: '45000' })).toBe(45_000)
  })

  it('returns null below threshold or when disabled', () => {
    expect(
      formatSlowTestWarning({
        elapsedMs: 59_999,
        files: [{ file: 'src/a.test.ts', durationMs: 10_000 }],
        warnMs: 60_000
      })
    ).toBeNull()
    expect(
      formatSlowTestWarning({
        elapsedMs: 90_000,
        files: [{ file: 'src/a.test.ts', durationMs: 10_000 }],
        warnMs: 0
      })
    ).toBeNull()
  })

  it('formats sorted top-N slowest files and action item at or above threshold', () => {
    const msg = formatSlowTestWarning({
      elapsedMs: 64_500,
      warnMs: 60_000,
      budgetMs: 120_000,
      topN: 2,
      files: [
        { file: 'src/fast.test.ts', durationMs: 1_000 },
        { file: 'src/slowest.test.ts', durationMs: 22_000 },
        { file: 'src/second.test.ts', durationMs: 15_500 },
        { file: 'src/zero.test.ts', durationMs: 0 }
      ]
    })
    expect(msg).not.toBeNull()
    expect(msg).toContain('64.5s')
    expect(msg).toContain('target <60s')
    expect(msg).toContain('worst-case <120s')
    expect(msg).toContain('Action item:')
    expect(msg!.indexOf('src/slowest.test.ts')).toBeGreaterThan(-1)
    expect(msg!.indexOf('src/slowest.test.ts')).toBeLessThan(msg!.indexOf('src/second.test.ts'))
    expect(msg).not.toContain('src/fast.test.ts')
    expect(msg).not.toContain('src/zero.test.ts')
  })

  it('flags runs exceeding the worst-case 120s budget', () => {
    const msg = formatSlowTestWarning({
      elapsedMs: 125_000,
      warnMs: 60_000,
      budgetMs: 120_000,
      files: []
    })
    expect(msg).toContain('EXCEEDS worst-case budget!')
  })
})
