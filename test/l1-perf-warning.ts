import { relative } from 'node:path'
import type { Reporter, TestModule } from 'vitest/node'

export const DEFAULT_SLOW_TEST_WARN_MS = 60_000
export const WORST_CASE_TEST_BUDGET_MS = 120_000

/**
 * Parse `WARMSTART_TEST_WARN_MS` from `env`.
 * `'0'` disables the warning; absent or invalid values fall back to `DEFAULT_SLOW_TEST_WARN_MS`.
 */
export function parseSlowTestWarnMs(env: Record<string, string | undefined> = process.env): number {
  const raw = env.WARMSTART_TEST_WARN_MS
  if (raw === undefined || raw.trim() === '') return DEFAULT_SLOW_TEST_WARN_MS
  const parsed = Number(raw)
  if (!Number.isFinite(parsed) || parsed < 0) return DEFAULT_SLOW_TEST_WARN_MS
  return parsed
}

export function formatSlowTestWarning(opts: {
  elapsedMs: number
  files: Array<{ file: string; durationMs: number }>
  warnMs?: number
  budgetMs?: number
  topN?: number
}): string | null {
  const warnMs = opts.warnMs ?? DEFAULT_SLOW_TEST_WARN_MS
  if (warnMs <= 0 || opts.elapsedMs < warnMs) return null
  const budgetMs = opts.budgetMs ?? WORST_CASE_TEST_BUDGET_MS
  const topN = opts.topN ?? 8
  const elapsedSec = (opts.elapsedMs / 1000).toFixed(1)
  const warnSec = Math.round(warnMs / 1000)
  const budgetSec = Math.round(budgetMs / 1000)
  const overBudget = opts.elapsedMs >= budgetMs ? ' (EXCEEDS worst-case budget!)' : ''
  const slowest = [...opts.files]
    .filter((f) => f.durationMs > 0)
    .sort((a, b) => b.durationMs - a.durationMs)
    .slice(0, topN)
  const lines = [
    `[test-perf] WARNING: npm test took ${elapsedSec}s (target <${warnSec}s, worst-case <${budgetSec}s)${overBudget}.`
  ]
  if (slowest.length > 0) {
    lines.push('  Slowest files:')
    for (const entry of slowest) {
      lines.push(`    ${(entry.durationMs / 1000).toFixed(2).padStart(6)}s  ${entry.file}`)
    }
  }
  lines.push(
    `  Action item: profile and optimize the slowest suites (or file a follow-up task) to bring \`npm test\` back under ${warnSec}s.`
  )
  return lines.join('\n')
}

export class SlowTestWarningReporter implements Reporter {
  private startedAt = 0
  private root = process.cwd()

  onInit(): void {
    this.startedAt = performance.now()
    this.root = process.cwd()
  }

  onTestRunStart(): void {
    this.startedAt = performance.now()
  }

  onTestRunEnd(testModules: ReadonlyArray<TestModule>): void {
    const elapsedMs = performance.now() - this.startedAt
    const warnMs = parseSlowTestWarnMs(process.env)
    const files = testModules.map((mod) => ({
      file: relative(this.root, mod.moduleId).replaceAll('\\', '/'),
      durationMs: mod.diagnostic().duration
    }))
    const warning = formatSlowTestWarning({ elapsedMs, files, warnMs })
    if (warning) {
      console.warn(`\n${warning}\n`)
    }
  }
}
