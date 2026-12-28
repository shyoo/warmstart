import { availableParallelism } from 'node:os'
import { resolve } from 'node:path'
import { defineConfig } from 'vitest/config'
import { resolveVersion } from './scripts/version.mjs'
import { SlowTestWarningReporter } from './test/l1-perf-warning.js'

export default defineConfig({
  define: { __APP_VERSION__: JSON.stringify(resolveVersion()) },
  resolve: {
    alias: {
      '@shared': resolve('src/shared'),
      '@renderer': resolve('src/renderer/src')
    }
  },
  test: {
    include: ['src/**/*.test.{ts,tsx}', 'test/tooling/*.test.ts'],
    maxWorkers: Math.min(4, availableParallelism()),
    reporters: ['default', new SlowTestWarningReporter()],
    coverage: {
      provider: 'v8',
      reporter: ['text-summary', 'text', 'html'],
      include: ['src/**/*.{ts,tsx}'],
      exclude: ['src/**/*.test.{ts,tsx}', 'src/**/*.d.ts']
    }
  }
})
