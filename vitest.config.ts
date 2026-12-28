import { availableParallelism } from 'node:os'
import { resolve } from 'node:path'
import { configDefaults, defineConfig } from 'vitest/config'
import { BaseSequencer, type TestSpecification } from 'vitest/node'
import { resolveVersion } from './scripts/version.mjs'
import { SlowTestWarningReporter } from './test/l1-perf-warning.js'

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

const PURE_DAEMON_AND_MAIN_FILES = [
  'src/agentcli/args.test.ts',
  'src/main/applicationmenu.test.ts',
  'src/main/poweraction.test.ts',
  'src/main/quitconfirmation.test.ts',
  'src/main/showwindow.test.ts',
  'src/main/titlebar.test.ts',
  'src/main/trayicon.test.ts',
  'src/daemon/backgroundtasks.test.ts',
  'src/daemon/blinding.test.ts',
  'src/daemon/closingreply.test.ts',
  'src/daemon/cost.test.ts',
  'src/daemon/costplans.test.ts',
  'src/daemon/deliveries.test.ts',
  'src/daemon/docs.test.ts',
  'src/daemon/landingstate.test.ts',
  'src/daemon/looseendtriage.test.ts',
  'src/daemon/macsigning.test.ts',
  'src/daemon/modelchoice.test.ts',
  'src/daemon/packaging.test.ts',
  'src/daemon/peephole.test.ts',
  'src/daemon/prepaid.test.ts',
  'src/daemon/pricingsweep.test.ts',
  'src/daemon/releaseplan.test.ts',
  'src/daemon/review.test.ts',
  'src/daemon/stats.test.ts',
  'src/daemon/stream.test.ts',
  'src/daemon/streamusage.test.ts',
  'src/daemon/tasks.test.ts',
  'src/daemon/termquery.test.ts',
  'src/daemon/testperf.test.ts',
  'src/mcp/payload.test.ts',
  'src/daemon/adapters/claude-credits.test.ts',
  'src/daemon/api/remote.test.ts',
  'src/daemon/remote/alerts.test.ts',
  'src/daemon/remote/desktoppolicy.test.ts',
  'src/daemon/remote/policy.test.ts',
  'src/daemon/remote/webpush.test.ts'
]

/**
 * Real git/jj/subprocess-spawning tests run in `forks` (`isolate: true`) to avoid Windows
 * `CreateProcessW` handle-inheritance serialization across worker threads. Suites that mutate
 * `process.env.PATH` (or assert raw OS env casing) also stay here because Node `worker_threads`
 * uses a case-sensitive `process.env` store on Windows: writing `process.env.PATH` when the host
 * spells it `Path` creates duplicate `['Path', 'PATH']` keys instead of updating in place.
 */
const FORK_PROCESS_FILES = [
  'src/daemon/adapters.test.ts',
  'src/daemon/adapters/local-llm.test.ts',
  'src/daemon/adapters/muse-code.test.ts',
  'src/daemon/agentcli.test.ts',
  'src/daemon/basesync.test.ts',
  'src/daemon/carried.test.ts',
  'src/daemon/commitlanding.test.ts',
  'src/daemon/completeempty.test.ts',
  'src/daemon/conflict.test.ts',
  'src/daemon/conversationkind.test.ts',
  'src/daemon/conversationland-edges.test.ts',
  'src/daemon/conversationland.test.ts',
  'src/daemon/delegation.test.ts',
  'src/daemon/disktrack.test.ts',
  'src/daemon/disown.test.ts',
  'src/daemon/forkhome-propose.test.ts',
  'src/daemon/forkhome.test.ts',
  'src/daemon/headlesspermission.test.ts',
  'src/daemon/landing-checks.test.ts',
  'src/daemon/landing-concurrent.test.ts',
  'src/daemon/landing-empty-guards.test.ts',
  'src/daemon/landing-empty.test.ts',
  'src/daemon/landing-jj-advanced.test.ts',
  'src/daemon/landing-jj.test.ts',
  'src/daemon/landing-pr.test.ts',
  'src/daemon/landing-queue.test.ts',
  'src/daemon/landing.test.ts',
  'src/daemon/landingcorners-branches.test.ts',
  'src/daemon/landingcorners-merged.test.ts',
  'src/daemon/landingcorners.test.ts',
  'src/daemon/mergebranch.test.ts',
  'src/daemon/orchestrator.test.ts',
  'src/daemon/poolprune.test.ts',
  'src/daemon/projectbrief.test.ts',
  'src/daemon/projectpolicy.test.ts',
  'src/daemon/projectsetup.test.ts',
  'src/daemon/prompt.test.ts',
  'src/daemon/pushreconcile.test.ts',
  'src/daemon/releasebase.test.ts',
  'src/daemon/resume.test.ts',
  'src/daemon/reviewdiff.test.ts',
  'src/daemon/routing.test.ts',
  'src/daemon/spawn.test.ts',
  'src/daemon/straycommits.test.ts',
  'src/daemon/taskcommits.test.ts',
  'src/daemon/taskdiff.test.ts',
  'src/daemon/trunkmode-recovery.test.ts',
  'src/daemon/trunkmode.test.ts',
  'src/daemon/trunkonly.test.ts',
  'src/daemon/vcs/git.test.ts',
  'src/daemon/vcs/jj-workflows-rebase.test.ts',
  'src/daemon/vcs/jj-workflows.test.ts',
  'src/daemon/vcs/jj.test.ts',
  'src/daemon/vcsmigration-roundtrip.test.ts',
  'src/daemon/vcsmigration-windows.test.ts',
  'src/daemon/vcsmigration.test.ts',
  'src/daemon/which.test.ts',
  'src/daemon/worktrees-branches.test.ts',
  'src/daemon/worktrees-landed.test.ts',
  'src/daemon/worktrees-repair.test.ts',
  'src/daemon/worktrees-resume-more.test.ts',
  'src/daemon/worktrees-resume.test.ts',
  'src/daemon/worktrees.test.ts'
]

const SLOW_TIERS: RegExp[] = [
  // Tier 0: >25s measured (must start at t=0)
  /vcsmigration-roundtrip\.test\.ts$|worktrees-branches\.test\.ts$|conversationland\.test\.ts$|landing-checks\.test\.ts$|taskdiff\.test\.ts$|worktrees-landed\.test\.ts$|mergebranch\.test\.ts$|commitlanding\.test\.ts$|landing\.test\.ts$|worktrees\.test\.ts$|landingcorners\.test\.ts$|landing-pr\.test\.ts$|landingcorners-branches\.test\.ts$|landing-empty\.test\.ts$/,
  // Tier 1: 10-25s (must start before any <10s file)
  /vcsmigration-windows\.test\.ts$|landing-empty-guards\.test\.ts$|conversationkind\.test\.ts$|trunkmode-recovery\.test\.ts$|forkhome\.test\.ts$|trunkmode\.test\.ts$|landing-queue\.test\.ts$|jj-workflows-rebase\.test\.ts$|landingcorners-merged\.test\.ts$|basesync\.test\.ts$|landing-jj\.test\.ts$|landing-jj-advanced\.test\.ts$|worktrees-repair\.test\.ts$|landing-concurrent\.test\.ts$|trunkonly\.test\.ts$|vcs[\\/]jj\.test\.ts$|vcs[\\/]git\.test\.ts$|worktrees-resume\.test\.ts$|worktrees-resume-more\.test\.ts$|forkhome-propose\.test\.ts$|conversationland-edges\.test\.ts$|jj-workflows\.test\.ts$|prompt\.test\.ts$|projectsetup\.test\.ts$|disktrack\.test\.ts$/,
  // Tier 2: 3-10s
  /releasebase\.test\.ts$|straycommits\.test\.ts$|disown\.test\.ts$|conflict\.test\.ts$|local-llm\.test\.ts$|carried\.test\.ts$|completeempty\.test\.ts$|projectbrief\.test\.ts$|poolprune\.test\.ts$|agentcli\.test\.ts$|vcsmigration\.test\.ts$|reviewdiff\.test\.ts$|taskcommits\.test\.ts$/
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
const CPUS = availableParallelism()
const DB_WORKERS = Math.max(1, Math.min(3, CPUS))
const PROC_WORKERS = Math.max(1, Math.min(16, CPUS))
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
    // In Vitest 3, `maxThreads`/`maxForks` are root-only (child projects only accept
    // `singleThread`/`singleFork` and `isolate`). Both thread projects share `DB_WORKERS`, keeping
    // total peak concurrency at DB_WORKERS + PROC_WORKERS <= CPUS.
    poolOptions: {
      threads: { minThreads: 1, maxThreads: DB_WORKERS },
      forks: { minForks: 1, maxForks: PROC_WORKERS }
    },
    reporters: ['default', new SlowTestWarningReporter()],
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
            'src/renderer/**/*.test.tsx',
            ...PURE_DAEMON_AND_MAIN_FILES
          ],
          exclude: [...configDefaults.exclude, ...ISOLATED_RENDERER_FILES]
        }
      },
      {
        define: SHARED_DEFINE,
        resolve: { alias: SHARED_ALIAS },
        test: {
          name: 'isolated-proc',
          pool: 'forks',
          isolate: true,
          environment: 'node',
          testTimeout: 60_000,
          hookTimeout: 30_000,
          setupFiles: SETUP_FILES,
          sequence: { sequencer: SlowFirstSequencer },
          include: FORK_PROCESS_FILES,
          exclude: configDefaults.exclude
        }
      },
      {
        define: SHARED_DEFINE,
        resolve: { alias: SHARED_ALIAS },
        test: {
          name: 'isolated-db',
          pool: 'threads',
          isolate: true,
          environment: 'node',
          testTimeout: 60_000,
          hookTimeout: 30_000,
          setupFiles: SETUP_FILES,
          include: [
            'src/!(shared|mobile|renderer)/**/*.test.ts',
            'src/!(shared|mobile|renderer)/**/*.test.tsx',
            ...ISOLATED_RENDERER_FILES
          ],
          exclude: [...configDefaults.exclude, ...PURE_DAEMON_AND_MAIN_FILES, ...FORK_PROCESS_FILES]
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
