import { existsSync, readdirSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import {
  Daemon,
  REPO,
  check,
  section,
  startDeadline,
  summary
} from './lib/harness.mjs'

/**
 * Extract every top-level method name from `export interface RpcMap` in `src/shared/protocol.ts`.
 */
function extractRpcMapMethods(protocolSource) {
  const start = protocolSource.indexOf('export interface RpcMap {')
  if (start === -1) throw new Error('Could not find `export interface RpcMap {` in src/shared/protocol.ts')

  const lines = protocolSource.slice(start).split(/\r?\n/)
  const methods = []
  let depth = 0
  let inBlockComment = false

  for (const line of lines) {
    if (depth === 1) {
      const m = /^\s*(?:'([^']+)'|"([^"]+)")\s*:/.exec(line)
      if (m) methods.push(m[1] ?? m[2])
    }

    for (let i = 0; i < line.length; i++) {
      const ch = line[i]
      const next = line[i + 1]

      if (inBlockComment) {
        if (ch === '*' && next === '/') {
          inBlockComment = false
          i++
        }
        continue
      }

      if (ch === '/' && next === '*') {
        inBlockComment = true
        i++
        continue
      }
      if (ch === '/' && next === '/') {
        break
      }
      if (ch === "'" || ch === '"' || ch === '`') {
        const quote = ch
        i++
        while (i < line.length && line[i] !== quote) {
          if (line[i] === '\\') i++
          i++
        }
        continue
      }
      if (ch === '{') {
        depth++
      } else if (ch === '}') {
        depth--
        if (depth === 0) return methods
      }
    }
  }

  throw new Error('Unterminated `export interface RpcMap` in src/shared/protocol.ts')
}

/**
 * Collect every RPC method string registered across `crates/warmstart-daemon/src/rpc/`.
 *
 * Scans `match method { ... }` arms in `mod.rs` (`rpc_handler` and `dispatch_rpc_async`) as well as
 * any handler dispatch tables in `crates/warmstart-daemon/src/rpc/*.rs`, ignoring deny-lists
 * such as `remote_rpc.rs` `!matches!(...)`.
 */
function extractRegisteredRustRpcs(rpcDir) {
  const registered = new Set()
  const modPath = join(rpcDir, 'mod.rs')
  const files = readdirSync(rpcDir)
    .filter((f) => f.endsWith('.rs'))
    .map((f) => join(rpcDir, f))

  const scanMatchBlocks = (src) => {
    const pattern = /\bmatch\s+method\s*\{/g
    for (const match of src.matchAll(pattern)) {
      let i = match.index + match[0].length
      let depth = 1
      let inLineComment = false
      let inBlockComment = false
      let inArmBody = false
      let armStart = i
      while (i < src.length && depth > 0) {
        const ch = src[i]
        const next = src[i + 1]
        if (inLineComment) {
          if (ch === '\n') inLineComment = false
          i++
          continue
        }
        if (inBlockComment) {
          if (ch === '*' && next === '/') {
            inBlockComment = false
            i += 2
            continue
          }
          i++
          continue
        }
        if (ch === '/' && next === '/') {
          inLineComment = true
          i += 2
          continue
        }
        if (ch === '/' && next === '*') {
          inBlockComment = true
          i += 2
          continue
        }
        if (ch === '"') {
          i++
          while (i < src.length && src[i] !== '"') {
            if (src[i] === '\\') i++
            i++
          }
          i++
          continue
        }
        if (ch === '{') {
          depth++
        } else if (ch === '}') {
          depth--
          if (depth === 0) break
          if (depth === 1 && inArmBody) {
            inArmBody = false
            armStart = i + 1
          }
        } else if (depth === 1 && !inArmBody && ch === '=' && next === '>') {
          const head = src.slice(armStart, i)
          for (const lit of head.matchAll(/"([a-zA-Z0-9_.]+)"/g)) {
            registered.add(lit[1])
          }
          inArmBody = true
          i += 2
          continue
        } else if (depth === 1 && inArmBody && (ch === ',' || ch === ';')) {
          inArmBody = false
          armStart = i + 1
        }
        i++
      }
    }
  }

  scanMatchBlocks(readFileSync(modPath, 'utf8'))
  for (const file of files) {
    if (file === modPath) continue
    const src = readFileSync(file, 'utf8')
    if (/\bmatch\s+method\s*\{/.test(src)) {
      scanMatchBlocks(src)
    }
  }

  return registered
}

const daemon = new Daemon({ rust: true })
const budget = startDeadline(120_000, 'rust-rpc-coverage', () => daemon.cleanup())

try {
  section('extract RpcMap methods & check Rust RPC registry')
  const protocolPath = join(REPO, 'src', 'shared', 'protocol.ts')
  const rpcDir = join(REPO, 'crates', 'warmstart-daemon', 'src', 'rpc')
  const methods = extractRpcMapMethods(readFileSync(protocolPath, 'utf8'))
  const uniqueMethods = [...new Set(methods)]
  check(
    'extracted full RpcMap method catalog from src/shared/protocol.ts',
    uniqueMethods.length >= 185 && uniqueMethods.length === methods.length,
    `count=${methods.length} unique=${uniqueMethods.length}`
  )

  const registered = extractRegisteredRustRpcs(rpcDir)
  const missingStatic = uniqueMethods.filter((m) => !registered.has(m))
  check(
    'every RpcMap method is registered in crates/warmstart-daemon/src/rpc/',
    missingStatic.length === 0,
    missingStatic.length === 0
      ? `all ${uniqueMethods.length} methods registered`
      : `missing (${missingStatic.length}): ${missingStatic.join(', ')}`
  )

  section('live Rust daemon POST /rpc sweep')
  await daemon.start()
  check(
    'warmstart-daemon started cleanly on ephemeral loopback port',
    Number.isInteger(daemon.endpoint?.port) && daemon.endpoint.port > 0,
    `port=${daemon.endpoint?.port}`
  )

  const nopeRes = await daemon.rpcRaw('nope.method', {})
  check(
    'unknown method nope.method returns HTTP 404',
    nopeRes.status === 404 &&
      nopeRes.body?.ok === false &&
      String(nopeRes.body?.error?.message ?? '').includes('unknown method'),
    `status=${nopeRes.status} msg=${nopeRes.body?.error?.message ?? ''}`
  )

  const skippedLifecycle = new Set(['daemon.stop', 'daemon.shutdown'])
  const sweepMethods = uniqueMethods.filter((m) => !skippedLifecycle.has(m))
  const missingLive = []
  for (const method of sweepMethods) {
    const res = await daemon.rpcRaw(method, {})
    const msg = String(res.body?.error?.message ?? '')
    if (res.status === 404 || msg.includes('unknown method')) {
      missingLive.push(`${method} (status=${res.status}${msg ? `: ${msg}` : ''})`)
    }
  }

  check(
    'every non-shutdown RpcMap method dispatches without HTTP 404 or unknown method',
    missingLive.length === 0,
    missingLive.length === 0
      ? `checked ${sweepMethods.length} methods (skipped ${[...skippedLifecycle].join(', ')})`
      : `404/unknown (${missingLive.length}): ${missingLive.join('; ')}`
  )

  section('graceful shutdown')
  await daemon.shutdown()
  check(
    'daemon.shutdown exits cleanly and clears endpoint file',
    daemon.child === null && !existsSync(join(daemon.dataDir, 'orchestratord.json'))
  )
} finally {
  budget.clear()
  await daemon.shutdown().catch(() => {})
  daemon.cleanup()
}

if (summary('rust-rpc-coverage') > 0) process.exit(1)
