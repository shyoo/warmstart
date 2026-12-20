import { existsSync, mkdtempSync, readFileSync, rmSync, utimesSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import {
  acquireLock,
  EMPTY_LOCK_GRACE_MS,
  lockHolderVerdict,
  parsePsProcessProbe,
  parseWinProcessProbe,
  releaseLock,
  type LockRecord
} from './lock.js'
import { paths } from './paths.js'

let prevDataDir: string | undefined
let dir: string

beforeEach(() => {
  prevDataDir = process.env.WARMSTART_DATA_DIR
  dir = mkdtempSync(join(tmpdir(), 'agentyard-lock-'))
  process.env.WARMSTART_DATA_DIR = dir
})

afterEach(() => {
  if (prevDataDir === undefined) delete process.env.WARMSTART_DATA_DIR
  else process.env.WARMSTART_DATA_DIR = prevDataDir
  try {
    rmSync(dir, { recursive: true, force: true })
  } catch {
    // Best-effort temp cleanup.
  }
})

describe('orchestratord lockfile & PID-reuse recovery', () => {
  it('acquires a clean lock with backward-compatible line-1 PID and releases only its own PID', () => {
    const startedAt = 1_797_500_000_000
    const res = acquireLock({
      pid: process.pid,
      now: () => startedAt,
      execPath: 'C:\\Apps\\Warmstart\\Warmstart.exe',
      script: 'C:\\Apps\\Warmstart\\resources\\app.asar\\out\\main\\orchestratord.js'
    })
    expect(res).toEqual({ ok: true })
    expect(existsSync(paths.lock)).toBe(true)

    const raw = readFileSync(paths.lock, 'utf8')
    expect(Number.parseInt(raw.trim(), 10)).toBe(process.pid)
    const lines = raw.trimEnd().split(/\r?\n/)
    expect(lines).toHaveLength(2)
    expect(JSON.parse(lines[1]!)).toEqual({
      startedAt,
      exec: 'Warmstart.exe',
      script: 'C:\\Apps\\Warmstart\\resources\\app.asar\\out\\main\\orchestratord.js'
    })

    // Mismatched PID must not remove the lock.
    writeFileSync(paths.lock, `${process.pid + 1}\n`)
    releaseLock()
    expect(existsSync(paths.lock)).toBe(true)

    // Matching PID releases the lock.
    writeFileSync(paths.lock, `${process.pid}\n{"startedAt":${startedAt}}\n`)
    releaseLock()
    expect(existsSync(paths.lock)).toBe(false)
  })

  it('removes a legacy bare-PID lockfile when the PID is dead (ESRCH)', () => {
    writeFileSync(paths.lock, '4696')
    let probed = false
    const res = acquireLock({
      pid: 99999,
      now: () => 1_797_525_000_000,
      signalAlive: () => 'no',
      probeProcess: () => {
        probed = true
        return { state: 'unknown' }
      }
    })
    expect(res).toEqual({ ok: true })
    expect(probed).toBe(false)
    expect(Number.parseInt(readFileSync(paths.lock, 'utf8').trim(), 10)).toBe(99999)
  })

  it('recovers from the 2026-12-17 incident: legacy bare-PID 4696 reassigned to svchost.exe after reboot', () => {
    const lockMtimeMs = 1_797_461_485_000
    writeFileSync(paths.lock, '4696')
    utimesSync(paths.lock, new Date(lockMtimeMs), new Date(lockMtimeMs))

    const res = acquireLock({
      pid: 12345,
      now: () => lockMtimeMs + 60_500_000,
      signalAlive: () => 'eperm',
      probeProcess: () => ({
        state: 'alive',
        name: 'svchost.exe',
        commandLine: null,
        createdMs: lockMtimeMs + 60_000_000
      })
    })
    expect(res).toEqual({ ok: true })
    expect(Number.parseInt(readFileSync(paths.lock, 'utf8').trim(), 10)).toBe(12345)
  })

  it('recovers when a PID is reused within 1s by svchost.exe with inaccessible command line', () => {
    const lockTimeMs = 1_797_500_000_000
    writeFileSync(
      paths.lock,
      `4696\n${JSON.stringify({ startedAt: lockTimeMs, exec: 'Warmstart.exe', script: 'orchestratord.js' })}\n`
    )
    const res = acquireLock({
      pid: 12345,
      now: () => lockTimeMs + 1_000,
      signalAlive: () => 'eperm',
      probeProcess: () => ({
        state: 'alive',
        name: 'svchost.exe',
        commandLine: null,
        createdMs: lockTimeMs + 500
      })
    })
    expect(res).toEqual({ ok: true })
  })

  it('recovers when PID is reused by Warmstart.exe GUI window or unrelated node.exe', () => {
    const lockTimeMs = 1_797_500_000_000
    writeFileSync(paths.lock, `15728\n${JSON.stringify({ startedAt: lockTimeMs, exec: 'Warmstart.exe' })}\n`)

    const guiRes = acquireLock({
      pid: 22222,
      now: () => lockTimeMs + 500,
      signalAlive: () => 'yes',
      probeProcess: () => ({
        state: 'alive',
        name: 'Warmstart.exe',
        commandLine: '"C:\\Apps\\Warmstart\\Warmstart.exe" ',
        createdMs: lockTimeMs + 200
      })
    })
    expect(guiRes).toEqual({ ok: true })

    writeFileSync(paths.lock, `15729\n${JSON.stringify({ startedAt: lockTimeMs, exec: 'node.exe' })}\n`)
    const nodeRes = acquireLock({
      pid: 22223,
      now: () => lockTimeMs + 500,
      signalAlive: () => 'yes',
      probeProcess: () => ({
        state: 'alive',
        name: 'node.exe',
        commandLine: 'node C:\\Dev\\other\\server.js',
        createdMs: lockTimeMs + 200
      })
    })
    expect(nodeRes).toEqual({ ok: true })
  })

  it('recovers when PID is reused by another orchestratord started >10s after the lock was written', () => {
    const lockTimeMs = 1_797_500_000_000
    writeFileSync(
      paths.lock,
      `4696\n${JSON.stringify({ startedAt: lockTimeMs, exec: 'Warmstart.exe', script: 'out/main/orchestratord.js' })}\n`
    )
    const res = acquireLock({
      pid: 33333,
      now: () => lockTimeMs + 60_000,
      signalAlive: () => 'yes',
      probeProcess: () => ({
        state: 'alive',
        name: 'Warmstart.exe',
        commandLine: '"C:\\Apps\\Warmstart\\Warmstart.exe" "C:\\Apps\\Warmstart\\resources\\app.asar\\out\\main\\orchestratord.js"',
        createdMs: lockTimeMs + 15_000
      })
    })
    expect(res).toEqual({ ok: true })
  })

  it('refuses takeover when a live orchestratord holds the lock', () => {
    const lockTimeMs = 1_797_500_000_000
    writeFileSync(
      paths.lock,
      `8888\n${JSON.stringify({ startedAt: lockTimeMs, exec: 'Warmstart.exe', script: 'out/main/orchestratord.js' })}\n`
    )
    const res = acquireLock({
      pid: 9999,
      now: () => lockTimeMs + 5_000,
      signalAlive: () => 'yes',
      probeProcess: () => ({
        state: 'alive',
        name: 'Warmstart.exe',
        commandLine: '"C:\\Apps\\Warmstart\\Warmstart.exe" "C:\\Apps\\Warmstart\\resources\\app.asar\\out\\main\\orchestratord.js"',
        createdMs: lockTimeMs - 200
      })
    })
    expect(res).toEqual({
      ok: false,
      holderPid: 8888,
      reason: 'another orchestratord holds the lock (pid 8888)'
    })
    expect(Number.parseInt(readFileSync(paths.lock, 'utf8').trim(), 10)).toBe(8888)
  })

  it('fails closed when probe state is unknown or elevated Warmstart.exe predates the lock', () => {
    const lockTimeMs = 1_797_500_000_000
    writeFileSync(
      paths.lock,
      `8888\n${JSON.stringify({ startedAt: lockTimeMs, exec: 'Warmstart.exe', script: 'out/main/orchestratord.js' })}\n`
    )

    const unknownRes = acquireLock({
      pid: 9999,
      now: () => lockTimeMs + 5_000,
      signalAlive: () => 'eperm',
      probeProcess: () => ({ state: 'unknown' })
    })
    expect(unknownRes).toEqual({
      ok: false,
      holderPid: 8888,
      reason: 'another orchestratord holds the lock (pid 8888)'
    })

    const elevatedRes = acquireLock({
      pid: 9999,
      now: () => lockTimeMs + 5_000,
      signalAlive: () => 'eperm',
      probeProcess: () => ({
        state: 'alive',
        name: 'Warmstart.exe',
        commandLine: null,
        createdMs: lockTimeMs - 100
      })
    })
    expect(elevatedRes).toEqual({
      ok: false,
      holderPid: 8888,
      reason: 'another orchestratord holds the lock (pid 8888)'
    })
  })

  it('respects fresh empty lockfiles within grace window but clears old empty or corrupt lockfiles', () => {
    const nowMs = 1_797_500_000_000
    writeFileSync(paths.lock, '')
    utimesSync(paths.lock, new Date(nowMs - 500), new Date(nowMs - 500))

    const freshEmpty = acquireLock({ pid: 101, now: () => nowMs })
    expect(freshEmpty).toEqual({
      ok: false,
      holderPid: null,
      reason: 'another orchestratord is starting and holds the lock'
    })

    const oldMs = nowMs - EMPTY_LOCK_GRACE_MS - 1_000
    utimesSync(paths.lock, new Date(oldMs), new Date(oldMs))
    expect(acquireLock({ pid: 102, now: () => nowMs })).toEqual({ ok: true })

    writeFileSync(paths.lock, 'not-a-pid\n')
    expect(acquireLock({ pid: 103, now: () => nowMs })).toEqual({ ok: true })
  })

  it('evaluates lockHolderVerdict directly for gone processes', () => {
    const record: LockRecord = {
      pid: 42,
      startedAt: 1_797_500_000_000,
      exec: 'node',
      script: 'orchestratord.js',
      mtimeMs: 1_797_500_000_000
    }
    expect(lockHolderVerdict(record, 'yes', { state: 'gone' })).toEqual({
      stale: true,
      reason: 'pid 42 exited during lock check'
    })
  })
})

describe('process probe parsers', () => {
  it('parses Windows CIM JSON probe output', () => {
    expect(parseWinProcessProbe('')).toEqual({ state: 'gone' })
    expect(parseWinProcessProbe('   \r\n')).toEqual({ state: 'gone' })
    expect(parseWinProcessProbe('not json')).toEqual({ state: 'unknown' })
    expect(
      parseWinProcessProbe(
        '{"name":"svchost.exe","cmd":null,"createdMs":1797522113631}'
      )
    ).toEqual({
      state: 'alive',
      name: 'svchost.exe',
      commandLine: null,
      createdMs: 1797522113631
    })
    expect(
      parseWinProcessProbe(
        '{"name":"Warmstart.exe","cmd":"\\"C:\\\\Apps\\\\Warmstart\\\\Warmstart.exe\\" out\\\\main\\\\orchestratord.js","createdMs":1797525040219}'
      )
    ).toEqual({
      state: 'alive',
      name: 'Warmstart.exe',
      commandLine: '"C:\\Apps\\Warmstart\\Warmstart.exe" out\\main\\orchestratord.js',
      createdMs: 1797525040219
    })
  })

  it('parses POSIX ps lstart+args probe output', () => {
    expect(parsePsProcessProbe('')).toEqual({ state: 'gone' })
    expect(parsePsProcessProbe('malformed output')).toEqual({ state: 'unknown' })
    expect(
      parsePsProcessProbe(
        'Thu Dec 17 07:41:53 2026 /Applications/Warmstart.app/Contents/MacOS/Warmstart /Applications/Warmstart.app/Contents/Resources/app.asar/out/main/orchestratord.js\n'
      )
    ).toEqual({
      state: 'alive',
      name: null,
      commandLine:
        '/Applications/Warmstart.app/Contents/MacOS/Warmstart /Applications/Warmstart.app/Contents/Resources/app.asar/out/main/orchestratord.js',
      createdMs: Date.parse('Thu Dec 17 07:41:53 2026')
    })
  })
})
