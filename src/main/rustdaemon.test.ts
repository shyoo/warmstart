import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import type { SpawnOptions } from 'node:child_process'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

vi.mock('../daemon/lock.js', () => ({
  readEndpoint: (): null => null
}))

const spawnedCalls: Array<{ cmd: string; args: string[]; options: SpawnOptions }> = []
vi.mock('node:child_process', () => ({
  spawn: (cmd: string, args: string[], options: SpawnOptions) => {
    spawnedCalls.push({ cmd, args, options })
    return {
      unref: (): void => {},
      on: (): void => {}
    }
  }
}))

vi.mock('./daemonexit.js', () => ({
  readStartupFailure: (): null => null
}))

const { DaemonClient, buildRustDaemonEnv, resolveRustDaemonBinary } = await import('./daemon.js')

function touchFile(filePath: string): string {
  mkdirSync(resolve(filePath, '..'), { recursive: true })
  writeFileSync(filePath, 'bin')
  return resolve(filePath)
}

describe('resolveRustDaemonBinary', () => {
  let root: string

  beforeEach(() => {
    root = mkdtempSync(join(tmpdir(), 'warmstart-rustdaemon-'))
  })

  afterEach(() => {
    rmSync(root, { recursive: true, force: true })
  })

  it('returns null by default or when WARMSTART_RUST_DAEMON is not "1"', () => {
    const filename = process.platform === 'win32' ? 'warmstart-daemon.exe' : 'warmstart-daemon'
    touchFile(join(root, 'target', 'release', filename))

    expect(resolveRustDaemonBinary({ env: {}, appRoot: root })).toBeNull()
    expect(resolveRustDaemonBinary({ env: { WARMSTART_RUST_DAEMON: '0' }, appRoot: root })).toBeNull()
    expect(resolveRustDaemonBinary({ env: { WARMSTART_RUST_DAEMON: 'true' }, appRoot: root })).toBeNull()
  })

  it('honors WARMSTART_DAEMON_BIN for existing regular files and returns null otherwise', () => {
    const filename = process.platform === 'win32' ? 'warmstart-daemon.exe' : 'warmstart-daemon'
    const customBin = touchFile(join(root, 'custom', filename))
    touchFile(join(root, 'target', 'release', filename))

    expect(
      resolveRustDaemonBinary({
        env: { WARMSTART_DAEMON_BIN: customBin },
        appRoot: root
      })
    ).toBe(customBin)

    expect(
      resolveRustDaemonBinary({
        env: { WARMSTART_DAEMON_BIN: join(root, 'custom', 'missing'), WARMSTART_RUST_DAEMON: '1' },
        appRoot: root
      })
    ).toBeNull()

    const dirPath = join(root, 'a-dir')
    mkdirSync(dirPath, { recursive: true })
    expect(
      resolveRustDaemonBinary({
        env: { WARMSTART_DAEMON_BIN: dirPath, WARMSTART_RUST_DAEMON: '1' },
        appRoot: root
      })
    ).toBeNull()
  })

  it.each([
    ['win32', 'warmstart-daemon.exe'],
    ['linux', 'warmstart-daemon']
  ] as const)(
    'discovers %s binary in order: resources/bin > bin > target/release > target/debug',
    (platform, filename) => {
      const appRoot = join(root, platform)
      const env = { WARMSTART_RUST_DAEMON: '1' }

      const debugBin = touchFile(join(appRoot, 'target', 'debug', filename))
      expect(resolveRustDaemonBinary({ env, appRoot, platform })).toBe(debugBin)

      const releaseBin = touchFile(join(appRoot, 'target', 'release', filename))
      expect(resolveRustDaemonBinary({ env, appRoot, platform })).toBe(releaseBin)

      const binDirBin = touchFile(join(appRoot, 'bin', filename))
      expect(resolveRustDaemonBinary({ env, appRoot, platform })).toBe(binDirBin)

      const resourcesBin = touchFile(join(appRoot, 'resources', 'bin', filename))
      expect(resolveRustDaemonBinary({ env, appRoot, platform })).toBe(resourcesBin)
    }
  )
})

describe('buildRustDaemonEnv', () => {
  it('prefix-denies CLAUDE* and ANTHROPIC_*, drops ELECTRON_RUN_AS_NODE, and preserves unrelated vars', () => {
    const out = buildRustDaemonEnv({
      CLAUDECODE: '1',
      CLAUDE_CODE_HOST_SESSION_ID: 'host-1',
      claude_config_dir: '/tmp/claude',
      ANTHROPIC_API_KEY: 'sk-ant-secret',
      anthropic_base_url: 'https://example.invalid',
      ELECTRON_RUN_AS_NODE: '1',
      electron_run_as_node: '1',
      WARMSTART_DATA_DIR: '/tmp/data',
      KEEP_ME: 'yes',
      PATH: '/usr/bin'
    })

    expect(out.CLAUDECODE).toBeUndefined()
    expect(out.CLAUDE_CODE_HOST_SESSION_ID).toBeUndefined()
    expect(out.claude_config_dir).toBeUndefined()
    expect(out.ANTHROPIC_API_KEY).toBeUndefined()
    expect(out.anthropic_base_url).toBeUndefined()
    expect(out.ELECTRON_RUN_AS_NODE).toBeUndefined()
    expect(out.electron_run_as_node).toBeUndefined()
    expect(out.WARMSTART_DATA_DIR).toBe('/tmp/data')
    expect(out.KEEP_ME).toBe('yes')
    expect(out.PATH).toBeDefined()
  })

  it.skipIf(process.platform !== 'win32')('preserves Windows Path casing without adding a duplicate PATH key', () => {
    const out = buildRustDaemonEnv({
      Path: 'C:\\Windows\\System32',
      CLAUDECODE: '1',
      ELECTRON_RUN_AS_NODE: '1'
    })

    const pathKeys = Object.keys(out).filter((k) => k.toUpperCase() === 'PATH')
    expect(pathKeys).toEqual(['Path'])
    expect(out.Path).toBe('C:\\Windows\\System32')
  })
})

describe('DaemonClient.ensure spawn seam', () => {
  const existingScript = fileURLToPath(import.meta.url)
  const savedEnv: Record<string, string | undefined> = {}
  const keys = [
    'WARMSTART_RUST_DAEMON',
    'WARMSTART_DAEMON_BIN',
    'CLAUDECODE',
    'ANTHROPIC_API_KEY',
    'ELECTRON_RUN_AS_NODE'
  ]
  let tempDir: string

  beforeEach(() => {
    spawnedCalls.length = 0
    tempDir = mkdtempSync(join(tmpdir(), 'warmstart-ensure-seam-'))
    for (const key of keys) {
      savedEnv[key] = process.env[key]
      delete process.env[key]
    }
    vi.useFakeTimers()
  })

  afterEach(() => {
    vi.useRealTimers()
    rmSync(tempDir, { recursive: true, force: true })
    for (const key of keys) {
      if (savedEnv[key] === undefined) delete process.env[key]
      else process.env[key] = savedEnv[key]
    }
  })

  it('preserves the default Node orchestratord.js spawn verbatim', async () => {
    const client = new DaemonClient()
    const ensurePromise = client.ensure(existingScript)
    await vi.advanceTimersByTimeAsync(21_000)
    await ensurePromise
    client.dispose()

    expect(spawnedCalls).toHaveLength(1)
    const call = spawnedCalls[0]!
    expect(call.cmd).toBe(process.execPath)
    expect(call.args).toEqual([existingScript])
    expect(call.options.detached).toBe(true)
    expect(call.options.stdio).toBe('ignore')
    expect(call.options.windowsHide).toBe(true)
    expect(call.options.env?.ELECTRON_RUN_AS_NODE).toBe('1')
  })

  it('spawns the resolved Rust binary directly with scrubbed env even when orchestratord.js is absent', async () => {
    const filename = process.platform === 'win32' ? 'warmstart-daemon.exe' : 'warmstart-daemon'
    const rustBin = touchFile(join(tempDir, filename))
    process.env.WARMSTART_DAEMON_BIN = rustBin
    process.env.CLAUDECODE = '1'
    process.env.ANTHROPIC_API_KEY = 'sk-secret'
    process.env.ELECTRON_RUN_AS_NODE = '1'

    const missingScript = join(tempDir, 'does-not-exist-orchestratord.js')
    const client = new DaemonClient()
    const ensurePromise = client.ensure(missingScript)
    await vi.advanceTimersByTimeAsync(21_000)
    await ensurePromise
    client.dispose()

    expect(spawnedCalls).toHaveLength(1)
    const call = spawnedCalls[0]!
    expect(call.cmd).toBe(rustBin)
    expect(call.args).toEqual([])
    expect(call.options.detached).toBe(true)
    expect(call.options.stdio).toBe('ignore')
    expect(call.options.windowsHide).toBe(true)
    expect(call.options.env?.CLAUDECODE).toBeUndefined()
    expect(call.options.env?.ANTHROPIC_API_KEY).toBeUndefined()
    expect(call.options.env?.ELECTRON_RUN_AS_NODE).toBeUndefined()
  })
})
