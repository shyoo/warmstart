import { execFileSync } from 'node:child_process'
import { readdirSync, readFileSync, rmSync, statSync } from 'node:fs'
import { join } from 'node:path'
import { compareSemver, JJ_MIN_VERSION, parseJjVersion } from './vcs/jj.js'
import { launchArgs, spawnEnv, which } from './which.js'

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

export function snapshotTreeBytes(dir: string, prefix = ''): Map<string, Buffer> {
  const out = new Map<string, Buffer>()
  const entries = readdirSync(dir).sort()
  for (const name of entries) {
    const full = join(dir, name)
    const rel = prefix ? `${prefix}/${name}` : name
    const st = statSync(full)
    if (st.isDirectory()) {
      for (const [childRel, bytes] of snapshotTreeBytes(full, rel)) {
        out.set(childRel, bytes)
      }
    } else {
      out.set(rel, readFileSync(full))
    }
  }
  return out
}

export function cleanupDir(dir: string | undefined): void {
  if (!dir) return
  try {
    rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
  } catch {
    // Best-effort cleanup on Windows handles.
  }
}
