import { statSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { appEnvName } from '@shared/env.js'

export type RustBinaryName = 'warmstart-agent' | 'warmstart-mcp'

export interface ResolveRustBinOptions {
  env?: NodeJS.ProcessEnv
  platform?: NodeJS.Platform
  scriptPath?: string
  resourcesPath?: string
}

const here = dirname(fileURLToPath(import.meta.url))

function envSuffixFor(name: RustBinaryName): 'AGENT_BIN' | 'MCP_BIN' {
  return name === 'warmstart-agent' ? 'AGENT_BIN' : 'MCP_BIN'
}

function isExistingFile(filePath: string): boolean {
  try {
    return statSync(filePath).isFile()
  } catch {
    return false
  }
}

function electronResourcesPath(): string | undefined {
  const value = (process as NodeJS.Process & { resourcesPath?: unknown }).resourcesPath
  return typeof value === 'string' && value.length > 0 ? value : undefined
}

/** Platform binary filename (`<name>.exe` on win32, bare `<name>` elsewhere). */
export function rustBinaryFilename(
  name: RustBinaryName,
  platform: NodeJS.Platform = process.platform
): string {
  return platform === 'win32' ? `${name}.exe` : name
}

/** Opt-in flag controlling automatic discovery of bundled or workspace-built Rust binaries. */
export function isRustBinariesEnabled(env: NodeJS.ProcessEnv = process.env): boolean {
  return env[appEnvName('RUST_BINARIES')] === '1'
}

/**
 * Resolve an optional native Rust helper binary (`warmstart-agent` or `warmstart-mcp`).
 *
 * Opt-in only: returns `null` unless an explicit `WARMSTART_AGENT_BIN` / `WARMSTART_MCP_BIN`
 * override points to an existing regular file, or `WARMSTART_RUST_BINARIES=1` is set and a
 * matching binary is found beside the script, under Electron `resourcesPath`, or in
 * `target/{release,debug}/` relative to the app root.
 */
export function resolveRustBinary(
  name: RustBinaryName,
  options: ResolveRustBinOptions = {}
): string | null {
  const env = options.env ?? process.env
  const platform = options.platform ?? process.platform

  const override = env[appEnvName(envSuffixFor(name))]?.trim()
  if (override) {
    const abs = resolve(override)
    return isExistingFile(abs) ? abs : null
  }

  if (!isRustBinariesEnabled(env)) {
    return null
  }

  const filename = rustBinaryFilename(name, platform)
  const scriptDir = options.scriptPath ? dirname(resolve(options.scriptPath)) : here
  const appRoot = resolve(scriptDir, '..', '..')
  const resourcesPath = options.resourcesPath ?? electronResourcesPath()

  const candidates = [
    join(scriptDir, 'bin', filename),
    join(scriptDir, filename),
    ...(resourcesPath
      ? [join(resourcesPath, 'bin', filename), join(resourcesPath, filename)]
      : []),
    join(appRoot, 'resources', 'bin', filename),
    join(appRoot, 'bin', filename),
    join(appRoot, 'target', 'release', filename),
    join(appRoot, 'target', 'debug', filename)
  ]

  const seen = new Set<string>()
  for (const candidate of candidates) {
    const normalized = resolve(candidate)
    if (seen.has(normalized)) continue
    seen.add(normalized)
    if (isExistingFile(normalized)) return normalized
  }

  return null
}

/** Resolve optional native `warmstart-agent` binary, or `null` to keep the Node script. */
export function resolveRustAgentBin(options?: ResolveRustBinOptions): string | null {
  return resolveRustBinary('warmstart-agent', options)
}

/** Resolve optional native `warmstart-mcp` binary, or `null` to keep the Node script. */
export function resolveRustMcpBin(options?: ResolveRustBinOptions): string | null {
  return resolveRustBinary('warmstart-mcp', options)
}
