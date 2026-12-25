import { execFileSync } from 'node:child_process'
import {
  closeSync,
  existsSync,
  openSync,
  readFileSync,
  statSync,
  unlinkSync,
  writeFileSync
} from 'node:fs'
import { win32 } from 'node:path'
import type { DaemonEndpoint } from '@shared/protocol.js'
import { ensureDir, paths } from './paths.js'
import { log } from './log.js'

/**
 * One orchestratord per data directory.
 *
 * The fleet is a set of real processes and quota budgets; two daemons scheduling against the same
 * database would double-spend both. The lock is a file holding a pid plus start metadata so a crash
 * or forced OS shutdown does not lock out its successor forever, even when the OS later reassigns
 * the dead pid to an unrelated or privileged process (measured 2026-12-17: Windows reassigned stale
 * pid 4696 to `svchost.exe` after reboot, causing `process.kill(4696, 0)` to return `EPERM` and
 * permanently block startup).
 */

/** Tolerance for clock/timestamp skew between process creation and lockfile write. */
export const CREATED_AFTER_LOCK_TOLERANCE_MS = 10_000

/** Grace window before an empty lockfile is treated as stale (another daemon may be mid-write). */
export const EMPTY_LOCK_GRACE_MS = 2_000

export interface LockRecord {
  pid: number
  startedAt: number | null
  exec: string | null
  script: string | null
  mtimeMs: number | null
}

export type AliveSignal = 'yes' | 'eperm' | 'no'

export type ProcessProbeResult =
  | { state: 'gone' }
  | { state: 'unknown' }
  | { state: 'alive'; name: string | null; commandLine: string | null; createdMs: number | null }

export type LockAttempt = { ok: true } | { ok: false; holderPid: number | null; reason: string }

export interface AcquireLockOptions {
  pid?: number
  now?: () => number
  execPath?: string
  script?: string | null
  signalAlive?: (pid: number) => AliveSignal
  probeProcess?: (pid: number, alive: AliveSignal) => ProcessProbeResult
}

type ReadLockResult =
  | { kind: 'missing' }
  | { kind: 'empty'; mtimeMs: number | null }
  | { kind: 'corrupt' }
  | { kind: 'record'; record: LockRecord }

function readLockFile(): ReadLockResult {
  let raw: string
  let mtimeMs: number | null = null
  try {
    raw = readFileSync(paths.lock, 'utf8')
    try {
      const mtime = statSync(paths.lock).mtimeMs
      if (Number.isFinite(mtime)) mtimeMs = mtime
    } catch {
      // Stat failure is non-fatal; metadata or fallback checks still apply.
    }
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === 'ENOENT') return { kind: 'missing' }
    return { kind: 'corrupt' }
  }

  if (raw.trim().length === 0) return { kind: 'empty', mtimeMs }

  const lines = raw.split(/\r?\n/)
  const line0 = (lines[0] ?? '').trim()
  const pid = Number.parseInt(line0, 10)
  if (!/^\d+$/.test(line0) || !Number.isInteger(pid) || pid <= 0) {
    return { kind: 'corrupt' }
  }

  let startedAt: number | null = null
  let exec: string | null = null
  let script: string | null = null
  const line1 = (lines[1] ?? '').trim()
  if (line1.length > 0) {
    try {
      const parsed: unknown = JSON.parse(line1)
      if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
        const meta = parsed as Record<string, unknown>
        if (typeof meta.startedAt === 'number' && Number.isFinite(meta.startedAt)) {
          startedAt = meta.startedAt
        }
        if (typeof meta.exec === 'string' && meta.exec.trim().length > 0) {
          exec = meta.exec.trim()
        }
        if (typeof meta.script === 'string' && meta.script.trim().length > 0) {
          script = meta.script.trim()
        }
      }
    } catch {
      // Ignore invalid line-2 JSON and fall back to mtimeMs.
    }
  }

  return {
    kind: 'record',
    record: { pid, startedAt, exec, script, mtimeMs }
  }
}

export function defaultSignalAlive(pid: number): AliveSignal {
  try {
    // Signal 0 checks for existence without delivering anything.
    process.kill(pid, 0)
    return 'yes'
  } catch (err) {
    return (err as NodeJS.ErrnoException).code === 'EPERM' ? 'eperm' : 'no'
  }
}

export function parseWinProcessProbe(stdout: string): ProcessProbeResult {
  const trimmed = stdout.trim()
  if (!trimmed) return { state: 'gone' }
  try {
    const parsed: unknown = JSON.parse(trimmed)
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return { state: 'unknown' }
    const obj = parsed as Record<string, unknown>
    const name = typeof obj.name === 'string' && obj.name.trim() ? obj.name.trim() : null
    const commandLine = typeof obj.cmd === 'string' && obj.cmd.trim() ? obj.cmd.trim() : null
    const createdMs =
      typeof obj.createdMs === 'number' && Number.isFinite(obj.createdMs) ? obj.createdMs : null
    return { state: 'alive', name, commandLine, createdMs }
  } catch {
    return { state: 'unknown' }
  }
}

export function parsePsProcessProbe(stdout: string): ProcessProbeResult {
  const trimmed = stdout.trim()
  if (!trimmed) return { state: 'gone' }
  const firstLine =
    stdout
      .split(/\r?\n/)
      .find((l) => l.trim().length > 0)
      ?.trim() ?? ''
  const match = /^([A-Z][a-z]{2}\s+[A-Z][a-z]{2}\s+\d{1,2}\s+\d{2}:\d{2}:\d{2}\s+\d{4})\s+(.*)$/.exec(
    firstLine
  )
  if (!match) return { state: 'unknown' }
  const parsedMs = Date.parse(match[1]!)
  const createdMs = Number.isFinite(parsedMs) ? parsedMs : null
  const commandLine = (match[2] ?? '').trim() || null
  return { state: 'alive', name: null, commandLine, createdMs }
}

function defaultProbeProcess(pid: number, alive: AliveSignal): ProcessProbeResult {
  if (!Number.isInteger(pid) || pid <= 0) return { state: 'unknown' }
  if (process.platform === 'win32') {
    try {
      const psScript =
        `$p = Get-CimInstance Win32_Process -Filter "ProcessId=${pid}"; ` +
        'if ($p) { [pscustomobject]@{ name = $p.Name; cmd = $p.CommandLine; createdMs = if ($p.CreationDate) { [int64]([DateTimeOffset]$p.CreationDate).ToUnixTimeMilliseconds() } else { $null } } | ConvertTo-Json -Compress }'
      const stdout = execFileSync(
        'powershell.exe',
        ['-NoProfile', '-NonInteractive', '-Command', psScript],
        {
          encoding: 'utf8',
          timeout: 5_000,
          windowsHide: true,
          stdio: ['ignore', 'pipe', 'pipe']
        }
      )
      return parseWinProcessProbe(stdout)
    } catch {
      return { state: 'unknown' }
    }
  }

  try {
    const stdout = execFileSync('ps', ['-p', String(pid), '-o', 'lstart=,args='], {
      encoding: 'utf8',
      timeout: 5_000,
      env: { ...process.env, LC_ALL: 'C' },
      stdio: ['ignore', 'pipe', 'pipe']
    })
    return parsePsProcessProbe(stdout)
  } catch (err) {
    const execErr = err as { status?: number | null; stderr?: string | Buffer }
    const stderr = String(execErr.stderr ?? '').trim()
    if (execErr.status === 1 && stderr.length === 0 && alive !== 'eperm' && defaultSignalAlive(pid) === 'no') {
      return { state: 'gone' }
    }
    return { state: 'unknown' }
  }
}

function looksLikeOrchestratord(commandLine: string, record: LockRecord): boolean {
  const normalizedCmd = commandLine.replace(/\\/g, '/').toLowerCase()
  if (normalizedCmd.includes('orchestratord')) return true
  if (record.script) {
    const normalizedScript = record.script.replace(/\\/g, '/').toLowerCase()
    if (normalizedScript.length > 0 && normalizedCmd.includes(normalizedScript)) return true
  }
  return false
}

function looksLikeDaemonExecutable(name: string, record: LockRecord): boolean {
  const stem = name.toLowerCase().replace(/\.exe$/, '')
  const execStem = record.exec ? record.exec.toLowerCase().replace(/\.exe$/, '') : null
  if (execStem && stem === execStem) return true
  return ['warmstart', 'electron', 'node'].includes(stem)
}

export function lockHolderVerdict(
  record: LockRecord,
  alive: AliveSignal,
  probe: ProcessProbeResult
): { stale: true; reason: string } | { stale: false; reason: string } {
  if (alive === 'no') {
    return { stale: true, reason: `pid ${record.pid} is no longer running` }
  }
  if (probe.state === 'gone') {
    return { stale: true, reason: `pid ${record.pid} exited during lock check` }
  }
  if (probe.state === 'unknown') {
    return { stale: false, reason: `another orchestratord holds the lock (pid ${record.pid})` }
  }

  const who = probe.name ? `pid ${record.pid} (${probe.name})` : `pid ${record.pid}`
  const lockTimeMs = record.startedAt ?? record.mtimeMs
  if (
    probe.createdMs !== null &&
    lockTimeMs !== null &&
    probe.createdMs > lockTimeMs + CREATED_AFTER_LOCK_TOLERANCE_MS
  ) {
    return { stale: true, reason: `${who} started after the lock was written` }
  }

  if (probe.commandLine) {
    if (!looksLikeOrchestratord(probe.commandLine, record)) {
      return { stale: true, reason: `${who} is not orchestratord` }
    }
    return { stale: false, reason: `another orchestratord holds the lock (pid ${record.pid})` }
  }

  if (probe.name && !looksLikeDaemonExecutable(probe.name, record)) {
    return { stale: true, reason: `${who} is not orchestratord` }
  }

  return { stale: false, reason: `another orchestratord holds the lock (pid ${record.pid})` }
}

function unlinkQuietly(path: string): boolean {
  try {
    unlinkSync(path)
    return true
  } catch (err) {
    return (err as NodeJS.ErrnoException).code === 'ENOENT'
  }
}

export function acquireLock(opts?: AcquireLockOptions): LockAttempt {
  const pid = opts?.pid ?? process.pid
  const now = opts?.now ?? Date.now
  const execPath = opts?.execPath ?? process.execPath
  const script = opts?.script !== undefined ? opts.script : (process.argv[1] ?? null)
  const signalAlive = opts?.signalAlive ?? defaultSignalAlive
  const probeProcess = opts?.probeProcess ?? defaultProbeProcess

  ensureDir(paths.root)
  for (let attempt = 0; attempt < 2; attempt++) {
    try {
      const fd = openSync(paths.lock, 'wx')
      try {
        // Keep line 1 as the bare integer PID so older binaries still parse it cleanly.
        const payload = `${pid}\n${JSON.stringify({
          startedAt: now(),
          // `win32.basename` splits on both `/` and `\`, so Windows executable paths extract cleanly on Linux/macOS too.
          exec: win32.basename(execPath),
          script
        })}\n`
        writeFileSync(fd, payload)
      } finally {
        closeSync(fd)
      }
      return { ok: true }
    } catch (err) {
      if ((err as NodeJS.ErrnoException).code !== 'EEXIST') {
        const message = err instanceof Error ? err.message : String(err)
        return { ok: false, holderPid: null, reason: `could not open lock file: ${message}` }
      }

      const entry = readLockFile()
      if (entry.kind === 'missing') continue

      if (entry.kind === 'empty') {
        if (entry.mtimeMs !== null && now() - entry.mtimeMs < EMPTY_LOCK_GRACE_MS) {
          const reason = 'another orchestratord is starting and holds the lock'
          log.warn(reason)
          return { ok: false, holderPid: null, reason }
        }
        log.warn('removing stale empty lockfile')
        if (!unlinkQuietly(paths.lock)) {
          return { ok: false, holderPid: null, reason: 'could not remove stale empty lockfile' }
        }
        continue
      }

      if (entry.kind === 'corrupt') {
        log.warn('removing corrupt lockfile')
        if (!unlinkQuietly(paths.lock)) {
          return { ok: false, holderPid: null, reason: 'could not remove corrupt lockfile' }
        }
        continue
      }

      const alive = signalAlive(entry.record.pid)
      const probe: ProcessProbeResult =
        alive === 'no' ? { state: 'gone' } : probeProcess(entry.record.pid, alive)
      const verdict = lockHolderVerdict(entry.record, alive, probe)
      if (!verdict.stale) {
        log.warn(verdict.reason)
        return { ok: false, holderPid: entry.record.pid, reason: verdict.reason }
      }

      log.warn(`removing stale lock from pid ${entry.record.pid}: ${verdict.reason}`)
      if (!unlinkQuietly(paths.lock)) {
        return {
          ok: false,
          holderPid: entry.record.pid,
          reason: `could not remove stale lock from pid ${entry.record.pid}`
        }
      }
    }
  }
  return { ok: false, holderPid: null, reason: 'could not acquire orchestratord lock' }
}

export function releaseLock(): void {
  try {
    if (!existsSync(paths.lock)) return
    const entry = readLockFile()
    if (entry.kind === 'record' && entry.record.pid === process.pid) {
      unlinkSync(paths.lock)
    }
  } catch {
    // Nothing useful to do while shutting down.
  }
}

/**
 * Publish where to reach this daemon.
 *
 * Mode 0600 because the token is an authorisation to spawn processes. Windows ignores the mode bit,
 * so the file's protection there comes from the user profile directory's ACL - which is why the data
 * directory lives under APPDATA and not somewhere world-readable.
 */
export function publishEndpoint(endpoint: DaemonEndpoint): void {
  ensureDir(paths.root)
  writeFileSync(paths.endpoint, JSON.stringify(endpoint, null, 2), { mode: 0o600 })
}

export function readEndpoint(): DaemonEndpoint | null {
  try {
    return JSON.parse(readFileSync(paths.endpoint, 'utf8')) as DaemonEndpoint
  } catch {
    return null
  }
}

export function clearEndpoint(): void {
  try {
    if (existsSync(paths.endpoint)) unlinkSync(paths.endpoint)
  } catch {
    // Best effort.
  }
}
