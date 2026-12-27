import { availableParallelism } from 'node:os'
import { resolve } from 'node:path'
import { configDefaults, defineConfig } from 'vitest/config'
import { BaseSequencer, type TestSpecification } from 'vitest/node'
import { resolveVersion } from './scripts/version.mjs'

const ISOLATED_RENDERER_FILES = [
  'src/renderer/src/App.routing.test.tsx',
  'src/renderer/src/components/FleetStrip.test.tsx',
  'src/renderer/src/components/ProjectMenus.test.ts',
  'src/renderer/src/components/Questions.test.tsx',
  'src/renderer/src/components/Tasks.columns.test.tsx',
  'src/renderer/src/components/thread/Reassign.test.tsx',
  'src/renderer/src/lib/taskview.test.ts',
  'src/renderer/src/lib/zoom.test.ts',
  'src/renderer/src/main.test.tsx'
]

const SLOW_TIERS: RegExp[] = [
  /worktrees-branches\.test\.ts$|worktrees-resume\.test\.ts$|landing\.test\.ts$|landing-jj\.test\.ts$|conversationland\.test\.ts$|worktrees-landed\.test\.ts$|landingcorners-branches\.test\.ts$|forkhome\.test\.ts$|vcsmigration\.test\.ts$|landing-concurrent\.test\.ts$|trunkmode\.test\.ts$|landing-empty\.test\.ts$|jj-workflows\.test\.ts$|taskdiff\.test\.ts$/,
  /mergebranch\.test\.ts$|commitlanding\.test\.ts$|landing-pr\.test\.ts$|basesync\.test\.ts$|projectsetup\.test\.ts$|worktrees\.test\.ts$|landingcorners\.test\.ts$|trunkonly\.test\.ts$|adapters\.test\.ts$|conversationkind\.test\.ts$|reviewdiff\.test\.ts$|vcs[\\/]git\.test\.ts$|vcs[\\/]jj\.test\.ts$/
]

function slowRank(moduleId: string): number {
  for (let i = 0; i < SLOW_TIERS.length; i++) {
    if (SLOW_TIERS[i]!.test(moduleId)) return i
  }
  return SLOW_TIERS.length
}

class SlowFirstSequencer extends BaseSequencer {
  override async sort(files: TestSpecification[]): Promise<TestSpecification[]> {
    const sorted = await super.sort(files)
    return [...sorted].sort((a, b) => slowRank(a.moduleId) - slowRank(b.moduleId))
  }
}

const SHARED_DEFINE = { __APP_VERSION__: JSON.stringify(resolveVersion()) }
const SHARED_ALIAS = {
  '@shared': resolve('src/shared'),
  '@renderer': resolve('src/renderer/src'),
  /**
   * ⛔ **L1 gets a PTY that refuses to spawn**, so `no L1 test starts a process` fails loudly and
   * by name rather than as whatever a stubbed `PATH` entry happens to do when executed.
   *
   * ⚠️ **Belt to the `PATH` shim's braces, and honestly second.** This was written first on the
   * theory that `pty.spawn` was the leak's spawn site; it is not, and aliasing it changed nothing
   * — the clones kept coming. `test/l1-temproot.ts` names the real route (`codex doctor --json`
   * via `probeIdentity`, an `execFile`) and the shim that closes it. Kept because it is the only
   * thing that gives a clear message for the PTY route, which `sessions.ts` still has.
   */
  '@lydell/node-pty': resolve('test/stubs/node-pty.ts')
}
const MAX_WORKERS = Math.min(14, availableParallelism())
const SETUP_FILES = ['./test/l1-define.ts']

/**
 * Tests run against the source, so they need the same `@shared` alias the three bundles get from
 * `electron.vite.config.ts`. Without it, only modules that import from `@shared` as *types* resolve -
 * which passes for a while and then fails the moment a test touches a real exported value.
 */
export default defineConfig({
  define: SHARED_DEFINE,
  resolve: { alias: SHARED_ALIAS },
  test: {
    environment: 'node',
    testTimeout: 60_000,
    hookTimeout: 30_000,
    // Tuned empirically on Windows 11 (20 logical CPUs) after splitting the slowest git/jj suites
    // and caching which()/template repos; keep smaller CI hosts bounded to availableParallelism().
    maxWorkers: MAX_WORKERS,
    sequence: { sequencer: SlowFirstSequencer },
    // Do NOT use `extends: true` on child projects in Vitest 3: it re-runs `globalSetup` per
    // project (nesting temp roots) and merges root `include` globs (running files twice).
    projects: [
      {
        define: SHARED_DEFINE,
        resolve: { alias: SHARED_ALIAS },
        test: {
          name: 'unit',
          pool: 'threads',
          isolate: false,
          environment: 'node',
          testTimeout: 60_000,
          hookTimeout: 30_000,
          setupFiles: SETUP_FILES,
          include: [
            'src/shared/**/*.test.ts',
            'src/mobile/**/*.test.ts',
            'src/mobile/**/*.test.tsx',
            'src/renderer/**/*.test.ts',
            'src/renderer/**/*.test.tsx'
          ],
          exclude: [...configDefaults.exclude, ...ISOLATED_RENDERER_FILES]
        }
      },
      {
        define: SHARED_DEFINE,
        resolve: { alias: SHARED_ALIAS },
        test: {
          name: 'isolated',
          pool: 'forks',
          isolate: true,
          environment: 'node',
          testTimeout: 60_000,
          hookTimeout: 30_000,
          setupFiles: SETUP_FILES,
          sequence: { sequencer: SlowFirstSequencer },
          include: [
            'src/!(shared|mobile|renderer)/**/*.test.ts',
            'src/!(shared|mobile|renderer)/**/*.test.tsx',
            ...ISOLATED_RENDERER_FILES
          ],
          exclude: configDefaults.exclude
        }
      }
    ],
    /**
     * ⛔ **One temp root per run, removed when the run ends, and a `PATH` no vendor CLI can be
     * launched from.** Both live in this file because both are answers to the same measurement: 24,322
     * orphaned fixture directories, ~161 GB. It says which mechanism addresses which half, and what
     * was ruled out first.
     */
    globalSetup: ['./test/l1-temproot.ts'],
    /**
     * ⚠️ **Reported, not enforced.** There are no thresholds here on purpose. A coverage gate makes
     * the cheapest way to a green build *writing a test that executes a line without asserting
     * anything about it*, and this repository's own `testing.md` §3 is a list of the times a suite
     * here reported a confident false pass. The number is a map of where to look next, and the
     * judgement about what is worth covering stays with the person reading it.
     *
     * ⛔ **L1 only, and the number must be read that way.** `npm test` is the pure-logic tier; the
     * daemon's HTTP surface is L2, the renderer is L3 and neither is instrumented here. A file that
     * reads 0% may be thoroughly exercised by `test:daemon` or `test:ui` — see `docs/testing.md` §1.
     */
    coverage: {
      provider: 'v8',
      reporter: ['text-summary', 'text', 'html'],
      reportsDirectory: 'coverage',
      include: ['src/**/*.ts', 'src/**/*.tsx'],
      exclude: [
        'src/**/*.test.ts',
        'src/**/*.test.tsx',
        'src/**/*.d.ts',
        // ⚠️ Process entry points and the Electron shell. Every one of them is wiring whose whole
        // behaviour is starting something; counting them as uncovered logic buries the files where
        // the number means something.
        'src/daemon/index.ts',
        'src/main/**',
        'src/preload/**',
        'src/mcp/index.ts'
      ]
    }
  }
})
