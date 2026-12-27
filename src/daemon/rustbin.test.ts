import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest'
import {
  isRustBinariesEnabled,
  resolveRustAgentBin,
  resolveRustBinary,
  resolveRustMcpBin,
  rustBinaryFilename
} from './rustbin.js'

const SAVED_KEYS = [
  'WARMSTART_DATA_DIR',
  'WARMSTART_RUST_BINARIES',
  'WARMSTART_AGENT_BIN',
  'WARMSTART_MCP_BIN',
  'WARMSTART_TIER'
] as const

const savedEnv: Partial<Record<(typeof SAVED_KEYS)[number], string | undefined>> = {}
let dir: string
let mcpconfig: typeof import('./mcpconfig.js')
let agentcli: typeof import('./agentcli.js')

function touchFile(filePath: string): string {
  mkdirSync(resolve(filePath, '..'), { recursive: true })
  writeFileSync(filePath, '')
  return resolve(filePath)
}

beforeAll(async () => {
  for (const key of SAVED_KEYS) savedEnv[key] = process.env[key]
  dir = mkdtempSync(join(tmpdir(), 'warmstart-rustbin-'))
  process.env.WARMSTART_DATA_DIR = dir
  delete process.env.WARMSTART_RUST_BINARIES
  delete process.env.WARMSTART_AGENT_BIN
  delete process.env.WARMSTART_MCP_BIN
  delete process.env.WARMSTART_TIER
  mcpconfig = await import('./mcpconfig.js')
  agentcli = await import('./agentcli.js')
  agentcli.setAgentCliPort(43210)
})

afterEach(() => {
  delete process.env.WARMSTART_RUST_BINARIES
  delete process.env.WARMSTART_AGENT_BIN
  delete process.env.WARMSTART_MCP_BIN
  delete process.env.WARMSTART_TIER
  process.env.WARMSTART_DATA_DIR = dir
})

afterAll(() => {
  agentcli.setAgentCliPort(null)
  for (const key of SAVED_KEYS) {
    if (savedEnv[key] === undefined) delete process.env[key]
    else process.env[key] = savedEnv[key]
  }
  rmSync(dir, { recursive: true, force: true })
})

describe('rustBinaryFilename & default-on flag', () => {
  it('appends .exe on win32 and leaves bare names on unix', () => {
    expect(rustBinaryFilename('warmstart-agent', 'win32')).toBe('warmstart-agent.exe')
    expect(rustBinaryFilename('warmstart-mcp', 'win32')).toBe('warmstart-mcp.exe')
    expect(rustBinaryFilename('warmstart-agent', 'linux')).toBe('warmstart-agent')
    expect(rustBinaryFilename('warmstart-mcp', 'darwin')).toBe('warmstart-mcp')
  })

  it('enables auto-discovery by default and disables only when WARMSTART_RUST_BINARIES === "0"', () => {
    expect(isRustBinariesEnabled({})).toBe(true)
    expect(isRustBinariesEnabled({ WARMSTART_RUST_BINARIES: '1' })).toBe(true)
    expect(isRustBinariesEnabled({ WARMSTART_RUST_BINARIES: '' })).toBe(true)
    expect(isRustBinariesEnabled({ WARMSTART_RUST_BINARIES: 'true' })).toBe(true)
    expect(isRustBinariesEnabled({ WARMSTART_RUST_BINARIES: '0' })).toBe(false)
    expect(isRustBinariesEnabled({ WARMSTART_RUST_BINARIES: ' 0 ' })).toBe(false)
  })
})

describe('resolveRustBinary', () => {
  it('auto-discovers target/{release,debug} by default and returns null when WARMSTART_RUST_BINARIES=0', () => {
    const appRoot = join(dir, 'default-on')
    const scriptPath = join(appRoot, 'out', 'main', 'agentyard-mcp.js')
    const agentBin = touchFile(join(appRoot, 'target', 'release', 'warmstart-agent'))
    const mcpBin = touchFile(join(appRoot, 'target', 'debug', 'warmstart-mcp'))

    expect(
      resolveRustAgentBin({ env: {}, platform: 'linux', scriptPath })
    ).toBe(agentBin)
    expect(
      resolveRustMcpBin({ env: {}, platform: 'linux', scriptPath })
    ).toBe(mcpBin)
    expect(
      resolveRustAgentBin({ env: { WARMSTART_RUST_BINARIES: '0' }, platform: 'linux', scriptPath })
    ).toBeNull()
    expect(
      resolveRustMcpBin({ env: { WARMSTART_RUST_BINARIES: '0' }, platform: 'linux', scriptPath })
    ).toBeNull()
  })

  it('honors explicit WARMSTART_AGENT_BIN and WARMSTART_MCP_BIN overrides without global opt-in', () => {
    const agentBin = touchFile(join(dir, 'override', 'my-agent.exe'))
    const mcpBin = touchFile(join(dir, 'override', 'my-mcp'))
    const missing = join(dir, 'override', 'does-not-exist.exe')
    const directoryPath = join(dir, 'override')

    expect(resolveRustAgentBin({ env: { WARMSTART_AGENT_BIN: agentBin } })).toBe(agentBin)
    expect(resolveRustMcpBin({ env: { WARMSTART_MCP_BIN: mcpBin } })).toBe(mcpBin)
    expect(resolveRustAgentBin({ env: { WARMSTART_AGENT_BIN: missing } })).toBeNull()
    expect(resolveRustMcpBin({ env: { WARMSTART_MCP_BIN: directoryPath } })).toBeNull()
  })

  it('returns null when WARMSTART_RUST_BINARIES=0 even if WARMSTART_AGENT_BIN or WARMSTART_MCP_BIN is inherited', () => {
    const agentBin = touchFile(join(dir, 'override-disabled', 'my-agent.exe'))
    const mcpBin = touchFile(join(dir, 'override-disabled', 'my-mcp.exe'))

    expect(
      resolveRustAgentBin({ env: { WARMSTART_RUST_BINARIES: '0', WARMSTART_AGENT_BIN: agentBin } })
    ).toBeNull()
    expect(
      resolveRustMcpBin({ env: { WARMSTART_RUST_BINARIES: '0', WARMSTART_MCP_BIN: mcpBin } })
    ).toBeNull()
  })

  it('returns null by default when no binary exists', () => {
    const emptyRoot = join(dir, 'empty-app')
    const scriptPath = join(emptyRoot, 'out', 'main', 'agentyard-mcp.js')
    expect(
      resolveRustBinary('warmstart-agent', {
        env: {},
        platform: 'win32',
        scriptPath,
        resourcesPath: join(emptyRoot, 'resources')
      })
    ).toBeNull()
  })

  it('searches sibling bin -> resourcesPath -> target/release -> target/debug in order with platform suffix', () => {
    const appRoot = join(dir, 'priority-app')
    const scriptDir = join(appRoot, 'out', 'main')
    const scriptPath = join(scriptDir, 'agentyard-mcp.js')
    const resourcesPath = join(appRoot, 'packaged-resources')
    const env = {}

    const debugBin = touchFile(join(appRoot, 'target', 'debug', 'warmstart-agent.exe'))
    expect(resolveRustAgentBin({ env, platform: 'win32', scriptPath, resourcesPath })).toBe(debugBin)

    const releaseBin = touchFile(join(appRoot, 'target', 'release', 'warmstart-agent.exe'))
    expect(resolveRustAgentBin({ env, platform: 'win32', scriptPath, resourcesPath })).toBe(releaseBin)

    const resBin = touchFile(join(resourcesPath, 'bin', 'warmstart-agent.exe'))
    expect(resolveRustAgentBin({ env, platform: 'win32', scriptPath, resourcesPath })).toBe(resBin)

    const siblingBin = touchFile(join(scriptDir, 'bin', 'warmstart-agent.exe'))
    expect(resolveRustAgentBin({ env, platform: 'win32', scriptPath, resourcesPath })).toBe(siblingBin)

    // Bare Unix filename is ignored on win32 and resolved on linux.
    const unixBin = touchFile(join(scriptDir, 'bin', 'warmstart-mcp'))
    expect(resolveRustMcpBin({ env, platform: 'win32', scriptPath, resourcesPath })).toBeNull()
    expect(resolveRustMcpBin({ env, platform: 'linux', scriptPath, resourcesPath })).toBe(unixBin)
  })
})

describe('writeMcpConfig with optional Rust binary', () => {
  function readMcpEntry(cfgPath: string): {
    command: string
    args: string[]
    env: Record<string, string>
  } {
    const parsed = JSON.parse(readFileSync(cfgPath, 'utf8')) as {
      mcpServers: Record<string, { command: string; args: string[]; env: Record<string, string> }>
    }
    const entry = parsed.mcpServers[mcpconfig.MCP_SERVER_NAME]
    expect(entry).toBeDefined()
    return entry!
  }

  it('writes native command with empty args and preserves daemon-chosen WARMSTART_TIER', () => {
    const mcpBin = touchFile(join(dir, 'bin', 'warmstart-mcp.exe'))
    process.env.WARMSTART_MCP_BIN = mcpBin
    process.env.WARMSTART_TIER = 'controller'

    const workerPath = mcpconfig.writeMcpConfig('sess-rust-worker', 'worker')
    expect(workerPath).not.toBeNull()
    const workerEntry = readMcpEntry(workerPath!)
    expect(workerEntry.command).toBe(mcpBin)
    expect(workerEntry.args).toEqual([])
    expect(workerEntry.env.ELECTRON_RUN_AS_NODE).toBeUndefined()
    expect(workerEntry.env.WARMSTART_SESSION_ID).toBe('sess-rust-worker')
    expect(workerEntry.env.WARMSTART_TIER).toBe('worker')
    expect(workerEntry.env.WARMSTART_DATA_DIR).toBe(dir)

    const ctrlPath = mcpconfig.writeMcpConfig('sess-rust-ctrl', 'controller')
    expect(ctrlPath).not.toBeNull()
    expect(readMcpEntry(ctrlPath!).env.WARMSTART_TIER).toBe('controller')

    mcpconfig.removeMcpConfig('sess-rust-worker')
    mcpconfig.removeMcpConfig('sess-rust-ctrl')
  })

  it('falls back to existing Node script behavior when WARMSTART_RUST_BINARIES=0', () => {
    process.env.WARMSTART_RUST_BINARIES = '0'
    const script = mcpconfig.mcpServerScript()
    let createdFallbackScript = false
    if (!existsSync(script)) {
      mkdirSync(resolve(script, '..'), { recursive: true })
      writeFileSync(script, '')
      createdFallbackScript = true
    }

    try {
      const cfgPath = mcpconfig.writeMcpConfig('sess-node-worker', 'worker')
      expect(cfgPath).not.toBeNull()
      const entry = readMcpEntry(cfgPath!)
      expect(entry.command).toBe(process.execPath)
      expect(entry.args).toEqual([script])
      expect(entry.env.ELECTRON_RUN_AS_NODE).toBe('1')
      expect(entry.env.WARMSTART_TIER).toBe('worker')
      mcpconfig.removeMcpConfig('sess-node-worker')
    } finally {
      if (createdFallbackScript) rmSync(script, { force: true })
    }
  })
})

describe('agentCliEnv with optional Rust binary', () => {
  it('writes native shims invoking WARMSTART_AGENT_BIN directly without ELECTRON_RUN_AS_NODE', () => {
    const agentBin = touchFile(join(dir, 'bin', 'warmstart-agent.exe'))
    process.env.WARMSTART_AGENT_BIN = agentBin

    const missingScript = join(dir, 'no-js-bundle-needed.js')
    const env = agentcli.agentCliEnv('rust-agent-sess', { PATH: '/usr/bin' }, missingScript)
    expect(env).not.toBeNull()
    expect(env!.WARMSTART_AGENT_BIN).toBe(agentBin)
    expect(env!.WARMSTART_AGENT_NODE).toBeUndefined()
    expect(env!.WARMSTART_AGENT_SCRIPT).toBeUndefined()
    expect(env!.ELECTRON_RUN_AS_NODE).toBeUndefined()
    expect(env!.WARMSTART_AGENT_URL).toBe('http://127.0.0.1:43210/agent')
    expect(env!.WARMSTART_AGENT_TOKEN).toBeTruthy()

    const binDir = agentcli.agentCliBinDir()
    const cmd = readFileSync(join(binDir, 'warmstart-agent.cmd'), 'utf8')
    const ps1 = readFileSync(join(binDir, 'warmstart-agent.ps1'), 'utf8')
    const sh = readFileSync(join(binDir, 'warmstart-agent'), 'utf8')

    for (const shim of [cmd, ps1, sh]) {
      expect(shim).toContain('WARMSTART_AGENT_BIN')
      expect(shim).not.toContain('ELECTRON_RUN_AS_NODE')
      expect(shim).not.toContain(dir)
    }
    expect(ps1).toContain('$MyInvocation.ExpectingInput')
  })

  it('keeps Node shims when WARMSTART_RUST_BINARIES=0', () => {
    process.env.WARMSTART_RUST_BINARIES = '0'
    const script = touchFile(join(dir, 'warmstart-agent.js'))
    const env = agentcli.agentCliEnv('node-agent-sess', { PATH: '/usr/bin' }, script)
    expect(env).not.toBeNull()
    expect(env!.WARMSTART_AGENT_BIN).toBeUndefined()
    expect(env!.WARMSTART_AGENT_NODE).toBe(process.execPath)
    expect(env!.WARMSTART_AGENT_SCRIPT).toBe(script)

    const cmd = readFileSync(join(agentcli.agentCliBinDir(), 'warmstart-agent.cmd'), 'utf8')
    expect(cmd).toContain('ELECTRON_RUN_AS_NODE')
  })
})
