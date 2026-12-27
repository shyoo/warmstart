import { execFileSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, realpathSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { closeDb } from '../db.js'
import { addProject } from '../projects.js'
import { git, makeRepo, openTestDb } from '../testkit.js'
import { launchArgs, spawnEnv, which } from '../which.js'
import { compareSemver, JJ_MIN_VERSION, parseJjVersion } from './jj.js'

export function probeJjHost(): { available: boolean; reason: string; version: string | null } {
  const binary = which('jj')
  if (!binary) {
    return { available: false, reason: 'jj executable not found on PATH', version: null }
  }
  try {
    const launched = launchArgs(binary, ['--version'])
    const out = execFileSync(launched.command, launched.args, {
      env: spawnEnv(),
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'pipe'],
      windowsHide: true
    }).trim()
    const parsed = parseJjVersion(out)
    if (!parsed) {
      return { available: false, reason: `unrecognized jj --version output: ${out}`, version: null }
    }
    if (compareSemver(parsed, JJ_MIN_VERSION) < 0) {
      return {
        available: false,
        reason: `jj ${parsed} is below minimum ${JJ_MIN_VERSION}`,
        version: parsed
      }
    }
    return { available: true, reason: `jj ${parsed} available`, version: parsed }
  } catch (err) {
    return {
      available: false,
      reason: `jj could not be launched: ${err instanceof Error ? err.message : String(err)}`,
      version: null
    }
  }
}

export function runJjSync(cwd: string, ...args: string[]): string {
  const binary = which('jj')
  if (!binary) throw new Error('jj binary unavailable')
  const launched = launchArgs(binary, ['--no-pager', ...args])
  return execFileSync(launched.command, launched.args, {
    cwd,
    env: spawnEnv(),
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
    windowsHide: true
  }).trim()
}

export interface JjIntegrationHarness {
  shortDir: string
  initColocatedProject: (name: string) => ReturnType<typeof addProject>
  makeBareRemote: (name: string) => string
  teardown: () => void
}

export function createJjIntegrationHarness(): JjIntegrationHarness {
  const dbDir = openTestDb('jd-')
  const shortDir = realpathSync.native(mkdtempSync(join(tmpdir(), 'jj-')))
  if (shortDir.length > 88) {
    throw new Error(`Temp directory too long for jj 0.46 106-char limit test fixture: ${shortDir}`)
  }

  return {
    shortDir,
    initColocatedProject(name: string): ReturnType<typeof addProject> {
      const root = makeRepo({
        dir: shortDir,
        name,
        projectJson: { vcs: 'jj', check: [] }
      })
      runJjSync(root, 'git', 'init', '--colocate', root)
      runJjSync(root, 'config', 'set', '--repo', 'user.name', 'agentyard test')
      runJjSync(root, 'config', 'set', '--repo', 'user.email', 'test@example.invalid')
      return addProject({ root })
    },
    makeBareRemote(name: string): string {
      const bareRemote = join(shortDir, name)
      mkdirSync(bareRemote, { recursive: true })
      git(bareRemote, 'init', '--template=', '--bare', '--initial-branch=main')
      return bareRemote
    },
    teardown(): void {
      closeDb()
      try {
        rmSync(dbDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
      } catch {
        // Best-effort cleanup on Windows handles.
      }
      try {
        rmSync(shortDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
      } catch {
        // Best-effort cleanup on Windows handles.
      }
    }
  }
}
