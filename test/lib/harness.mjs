import { spawn } from 'node:child_process'
import { execFileSync } from 'node:child_process'
import { randomBytes } from 'node:crypto'
import http from 'node:http'
import net from 'node:net'
import {
  mkdtempSync,
  readFileSync,
  rmSync,
  existsSync,
  mkdirSync,
  writeFileSync
} from 'node:fs'
import { join, resolve } from 'node:path'
import { tmpdir } from 'node:os'

export const REPO = process.cwd()

/** Bound a suite even if a resource-level timeout is missing. */
export function startDeadline(ms, label, onExpire) {
  const timer = setTimeout(async () => {
    console.log(
      `\nFAIL  ${label} exceeded its ${ms >= 60_000 ? `${Math.round(ms / 60_000)}m` : `${Math.round(ms / 1000)}s`} ` +
        'budget and was stopped. The last ' +
        'PASS above is where it got to; whatever it was waiting on there is not going to arrive.'
    )
    try {
      await onExpire?.()
    } catch {
      // Cleanup that throws must not stop the exit, or the leak outlives the failure.
    }
    process.exit(1)
  }, ms)
  return { clear: () => clearTimeout(timer) }
}

/** Stop a test app after confirming its process identity. */
export function killTree(pid, expect) {
  if (!pid) return
  // ⛔ No default. A wrong-but-plausible default silently declines to kill and leaks a process; being
  // forced to name what you expect is what makes the check honest rather than decorative.
  const expected = (Array.isArray(expect) ? expect : [expect]).filter((token) => typeof token === 'string' && token.length > 0)
  if (expected.length === 0) throw new Error('killTree needs a string that must appear in the target command line')

  // A reused PID or an unreadable command line must leave the process alone.
  const line = commandLineOf(pid)
  if (line === null) {
    console.log(`SKIP  not stopping pid ${pid}: its command line could not be read`)
    return
  }
  if (!expected.some((token) => line.includes(token))) {
    console.log(`SKIP  not stopping pid ${pid}: it is not ours any more (expected ${expected.map((t) => `'${t}'`).join(' or ')})`)
    return
  }

  try {
    if (process.platform === 'win32') {
      execFileSync('taskkill', ['/PID', String(pid), '/T', '/F'], { stdio: 'ignore' })
    } else {
      // The app was spawned as the leader of a new process group.
      process.kill(-pid, 'SIGKILL')
    }
  } catch {
    // Already gone. Nothing to stop.
  }
}

/** The process's own command line, or null if it cannot be read. ⛔ Null means "do not kill". */
function commandLineOf(pid) {
  try {
    if (process.platform === 'win32') {
      // ⚠️ Absolute, not on PATH. A thin PATH — a CI runner, a stripped shell — would otherwise make
      // this throw, and a failed identity read means "do not kill", which silently leaks the process
      // this was called to stop.
      //
      // ⛔ Built with `join`, never a backslash literal. Written as a template string this path was
      // silently wrong: `\S`, `\W` and `\v` are escape sequences, so it resolved to
      // `C:\WINDOWSSystem32WindowsPowerShell1.0powershell.exe` and threw ENOENT every time — which
      // read as "cannot verify" and quietly declined to kill anything.
      const root = process.env.SystemRoot ?? 'C:/Windows'
      return execFileSync(
        join(root, 'System32', 'WindowsPowerShell', 'v1.0', 'powershell.exe'),
        [
          '-NoProfile',
          '-NonInteractive',
          '-Command',
          `(Get-CimInstance Win32_Process -Filter "ProcessId=${pid}").CommandLine`
        ],
        { encoding: 'utf8', timeout: 15_000, windowsHide: true }
      )
    }
    return execFileSync('ps', ['-p', String(pid), '-o', 'args='], {
      encoding: 'utf8',
      timeout: 15_000
    })
  } catch {
    return null
  }
}

// ---------------------------------------------------------------------------- assertions

let failures = 0
let checks = 0
let skipped = 0

export function check(name, condition, detail = '') {
  checks++
  if (!condition) failures++
  console.log(`${condition ? 'PASS' : 'FAIL'}  ${name}${detail ? `  -- ${detail}` : ''}`)
  return condition
}

/**
 * A check that could not run, with the reason it could not.
 *
 * ⛔ Counted and printed, never silent. A suite that quietly does less on a machine missing a CLI
 * would report "all checks passed" while proving less than it did yesterday, and nobody would notice
 * the coverage draining away. A skip is visible, states why, and is summarised separately from a pass.
 *
 * ⚠️ Only ever for a **capability of the machine** — an agent CLI that is not installed, a display
 * that does not exist. Never for something the code under test might have broken.
 */
export function skip(name, why) {
  skipped++
  console.log(`SKIP  ${name}  -- ${why}`)
}

export function rustDaemonBinary() {
  const override = process.env.WARMSTART_DAEMON_BIN?.trim()
  if (override) {
    const abs = resolve(REPO, override)
    if (existsSync(abs)) return abs
    throw new Error(
      `WARMSTART_DAEMON_BIN does not exist: ${abs}\n` +
        'Build it with: cargo build -p warmstart-daemon'
    )
  }
  const ext = process.platform === 'win32' ? '.exe' : ''
  const bin = join(REPO, 'target', 'debug', `warmstart-daemon${ext}`)
  if (existsSync(bin)) return bin
  throw new Error(
    `Rust daemon binary is missing at ${bin}; run:\n` +
      '  cargo build -p warmstart-daemon'
  )
}

export function section(title) {
  console.log(`\n--- ${title} ---`)
}

export function summary(label) {
  // ⚠️ Skips are reported next to the result, never folded into it. "ALL 96 CHECKS PASSED" on a
  // machine that silently ran 80 of them is the kind of green nobody should trust.
  //
  // ⛔ **The count is stated; the cause is not guessed.** This line used to read *"no agent CLI on
  // this machine"*, which was one plausible reason asserted as the only one — and it printed that on
  // a developer box with all five CLIs installed, where the real cause was a probe session closing
  // before the checks that needed it. Every `skip()` already carries its own reason; this footer's
  // job is to stop a green summary hiding how much did not run.
  const tail = skipped ? ` (${skipped} skipped, each with its reason above)` : ''
  console.log(
    failures === 0
      ? `\n${label}: ALL ${checks} CHECKS PASSED${tail}`
      : `\n${label}: ${failures} of ${checks} CHECKS FAILED${tail}`
  )
  return failures
}

export const wait = (ms) => new Promise((r) => setTimeout(r, ms))

/** Pick an ephemeral free TCP port on loopback. */
export function freePort() {
  return new Promise((resolvePort, rejectPort) => {
    const srv = net.createServer()
    srv.unref()
    srv.once('error', rejectPort)
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address()
      const port = typeof addr === 'object' && addr ? addr.port : 0
      srv.close((err) => (err ? rejectPort(err) : resolvePort(port)))
    })
  })
}

// ---------------------------------------------------------------------------- the daemon

export class Daemon {
  constructor() {
    this.dataDir = mkdtempSync(join(tmpdir(), 'agentyard-test-'))
    this.child = null
    this.endpoint = null
  }

  async start() {
    this.child = spawn(rustDaemonBinary(), [], {
      env: { ...process.env, WARMSTART_DATA_DIR: this.dataDir },
      stdio: ['ignore', 'pipe', 'pipe'],
      windowsHide: true
    })
    let spawnError
    this.child.on('error', (error) => { spawnError = error })
    this.child.stdout.on('data', (d) => process.env.WARMSTART_TEST_VERBOSE && process.stdout.write(`[d] ${d}`))
    this.child.stderr.on('data', (d) => process.stderr.write(`[daemon] ${d}`))

    const deadline = Date.now() + 30_000
    while (Date.now() < deadline) {
      await wait(100)
      if (spawnError) throw spawnError
      if (this.child.exitCode !== null) throw new Error('warmstart-daemon exited with code ' + this.child.exitCode)
      try {
        this.endpoint = JSON.parse(readFileSync(join(this.dataDir, 'orchestratord.json'), 'utf8'))
        if (await this.healthy()) return this
      } catch {
        // Not up yet.
      }
    }
    throw new Error('warmstart-daemon did not start within 30s')
  }

  async healthy() {
    try {
      const res = await fetch(`http://127.0.0.1:${this.endpoint.port}/health`, {
        headers: { authorization: `Bearer ${this.endpoint.token}` },
        signal: AbortSignal.timeout(2000)
      })
      return res.ok
    } catch {
      return false
    }
  }

  async rpcRaw(method, params) {
    const res = await fetch(`http://127.0.0.1:${this.endpoint.port}/rpc`, {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        authorization: `Bearer ${this.endpoint.token}`
      },
      body: JSON.stringify({ id: Date.now(), method, params }),
      signal: AbortSignal.timeout(10_000)
    })
    const body = await res.json()
    return { status: res.status, body }
  }

  async rpc(method, params) {
    const { body } = await this.rpcRaw(method, params)
    if (!body.ok) throw new Error(`${method}: ${body.error.message}`)
    return body.result
  }

  /** For asserting on failures without try/catch noise. */
  async rpcResult(method, params) {
    try {
      return { ok: true, result: await this.rpc(method, params) }
    } catch (err) {
      return { ok: false, message: err instanceof Error ? err.message : String(err) }
    }
  }

  async shutdown(timeoutMs = 10_000) {
    const child = this.child
    if (!child?.pid) return
    if (child.exitCode === null && child.signalCode === null) {
      this.endpoint ??= JSON.parse(readFileSync(join(this.dataDir, 'orchestratord.json'), 'utf8'))
      await this.rpc('daemon.shutdown')
      const deadline = Date.now() + timeoutMs
      while (child.exitCode === null && child.signalCode === null && Date.now() < deadline) {
        await wait(50)
      }
    }
    if (child.exitCode === null && child.signalCode === null) {
      throw new Error('warmstart-daemon did not shut down')
    }
    this.child = null
  }

  async cleanup() {
    try {
      await this.shutdown()
      rmSync(this.dataDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
    } catch (error) {
      check('isolated daemon cleanup', false, String(error))
    }
  }
}

// ------------------------------------------------------------------ a CLI that is always installed

/**
 * A declarative adapter (M6) pointing at the OS command processor.
 *
 * ⛔ A probe, not an agent, and it could not become one: the generic driver reports unknown for
 * identity and quota, meters nothing, and cannot be granted `mcp` or `mintsSessionId` from a file.
 * It exists so that checks needing a *certainly present* command - does the PTY native load, does a
 * session that exits immediately keep its output - do not quietly become "skipped unless you have an
 * agent installed", which is every CI runner and every new contributor.
 *
 * ⛔ It spends nothing and resembles nothing: it echoes one line and exits.
 */
export const PROBE_ID = 'pack-pty-probe'
export const PROBE_COMMAND = process.platform === 'win32' ? 'cmd' : 'sh'
export const PROBE_ARGV =
  process.platform === 'win32'
    ? ['/d', '/c', 'echo agentyard-pty-probe']
    : ['-c', 'echo agentyard-pty-probe']

/** ⚠️ Must be written before the daemon starts: adapters are read once at boot. */
export function writeProbeAdapter(root) {
  const dir = join(root, 'adapters')
  mkdirSync(dir, { recursive: true })
  writeFileSync(
    join(dir, `${PROBE_ID}.json`),
    `${JSON.stringify(
      {
        schema_version: 1,
        id: PROBE_ID,
        label: 'test probe (not an agent)',
        command: PROBE_COMMAND,
        // ⚠️ `--version` is the default and means nothing to a shell. Detection runs this, so it has
        // to be something the command actually answers.
        version_args: process.platform === 'win32' ? ['/d', '/c', 'ver'] : ['-c', 'echo sh'],
        cost_model_id: 'anthropic.subscription.2026-08'
      },
      null,
      2
    )}\n`
  )
}

// ---------------------------------------------------------------------------- a throwaway repo

const git = (cwd, ...args) =>
  execFileSync('git', args, { cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim()

/**
 * A real git project with a local bare `origin`, so landing can be asserted against a real push.
 * ⛔ Never the agentyard repository, and never a remote that exists.
 */
export function makeProject(root, options = {}) {
  const origin = `${root}-origin.git`
  for (const p of [origin, root, `${root}_workspaces`]) {
    rmSync(p, { recursive: true, force: true })
  }
  mkdirSync(origin, { recursive: true })
  mkdirSync(root, { recursive: true })
  git(origin, 'init', '--bare', '--initial-branch=main')
  git(root, 'init', '--initial-branch=main')
  git(root, 'remote', 'add', 'origin', origin)
  // Local identity, so the test does not depend on the developer's global git config.
  git(root, 'config', 'user.name', 'agentyard test')
  git(root, 'config', 'user.email', 'test@example.invalid')

  writeFileSync(join(root, 'README.md'), '# fixture\n')
  mkdirSync(join(root, '.warmstart'), { recursive: true })
  writeFileSync(
    join(root, '.warmstart', 'project.json'),
    `${JSON.stringify(
      {
        schema_version: 1,
        name: options.name ?? 'fixture',
        vcs: 'git',
        workspaces: { poolSize: options.poolSize ?? 2 },
        prepare: [],
        check: options.check ?? [],
        landing: { strategy: 'auto-land', target: 'main' }
      },
      null,
      2
    )}\n`
  )
  git(root, 'add', '-A')
  git(root, 'commit', '-m', 'initial')
  git(root, 'push', '-u', 'origin', 'main')
  return { root, origin, git }
}

export function destroyProject(root) {
  for (const p of [`${root}-origin.git`, root, `${root}_workspaces`]) {
    try {
      rmSync(p, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
    } catch {
      // Windows holds git pack files briefly; a leftover temp dir is harmless.
    }
  }
}

/**
 * Minimal zero-dependency RFC 6455 WebSocket client for loopback `/events`.
 * Sends `Authorization: Bearer <token>` (the daemon rejects `?token=` query auth).
 * Handles unmasked server text frames (7/16/64-bit lengths), ping/pong, and Close.
 */
export function connectDaemonEvents(port, token, onEvent) {
  return new Promise((resolveConn, rejectConn) => {
    const key = randomBytes(16).toString('base64')
    const headers = {
      Connection: 'Upgrade',
      Upgrade: 'websocket',
      'Sec-WebSocket-Version': '13',
      'Sec-WebSocket-Key': key
    }
    if (token) headers.Authorization = `Bearer ${token}`

    const req = http.request({
      hostname: '127.0.0.1',
      port,
      path: '/events',
      method: 'GET',
      headers
    })

    req.once('error', (err) => {
      req.destroy()
      rejectConn(err)
    })
    req.once('response', (res) => {
      res.resume()
      rejectConn(new Error(`WebSocket upgrade rejected with HTTP ${res.statusCode}`))
    })
    req.once('upgrade', (res, socket, head) => {
      if (res.statusCode !== 101) {
        socket.destroy()
        rejectConn(new Error(`Unexpected WebSocket status ${res.statusCode}`))
        return
      }

      let buffer = head && head.length > 0 ? Buffer.from(head) : Buffer.alloc(0)
      const queue = []
      const waiters = []
      let closed = false

      const wakeWaiters = () => {
        for (let i = waiters.length - 1; i >= 0; i -= 1) {
          const w = waiters[i]
          const idx = queue.findIndex((ev) => w.predicate(ev))
          if (idx !== -1) {
            const [matched] = queue.splice(idx, 1)
            waiters.splice(i, 1)
            clearTimeout(w.timer)
            w.resolve(matched)
          }
        }
      }

      const sendMaskedFrame = (opcode, payload = Buffer.alloc(0)) => {
        if (closed || socket.destroyed) return
        const mask = randomBytes(4)
        const len = payload.length
        const header = Buffer.alloc(2 + 4)
        header[0] = 0x80 | opcode
        header[1] = 0x80 | len
        mask.copy(header, 2)
        const masked = Buffer.alloc(len)
        for (let i = 0; i < len; i += 1) {
          masked[i] = payload[i] ^ mask[i % 4]
        }
        socket.write(Buffer.concat([header, masked]))
      }

      const parseFrames = () => {
        while (buffer.length >= 2) {
          const opcode = buffer[0] & 0x0f
          const masked = (buffer[1] & 0x80) !== 0
          let payloadLen = buffer[1] & 0x7f
          let offset = 2
          if (payloadLen === 126) {
            if (buffer.length < 4) return
            payloadLen = buffer.readUInt16BE(2)
            offset = 4
          } else if (payloadLen === 127) {
            if (buffer.length < 10) return
            const bigLen = buffer.readBigUInt64BE(2)
            if (bigLen > BigInt(Number.MAX_SAFE_INTEGER)) {
              socket.destroy()
              return
            }
            payloadLen = Number(bigLen)
            offset = 10
          }
          if (masked) offset += 4
          if (buffer.length < offset + payloadLen) return
          const rawPayload = buffer.subarray(offset, offset + payloadLen)
          buffer = buffer.subarray(offset + payloadLen)
          if (opcode === 0x01) {
            const text = rawPayload.toString('utf8')
            if (onEvent) {
              try {
                onEvent(JSON.parse(text), text)
              } catch {
                onEvent({ __parseError: text }, text)
              }
            } else {
              try {
                queue.push(JSON.parse(text))
                wakeWaiters()
              } catch {
                // Ignore non-JSON frames
              }
            }
          } else if (opcode === 0x09) {
            sendMaskedFrame(0x0a, rawPayload.subarray(0, 125))
          } else if (opcode === 0x08) {
            closed = true
            socket.end()
            return
          }
        }
      }

      socket.on('data', (chunk) => {
        buffer = Buffer.concat([buffer, chunk])
        parseFrames()
      })
      socket.once('close', () => {
        closed = true
        for (const w of waiters.splice(0)) {
          clearTimeout(w.timer)
          w.reject(new Error('WebSocket closed before expected event arrived'))
        }
      })

      parseFrames()

      resolveConn({
        nextEvent(predicate, timeoutMs = 5_000) {
          const existingIdx = queue.findIndex((ev) => predicate(ev))
          if (existingIdx !== -1) {
            const [matched] = queue.splice(existingIdx, 1)
            return Promise.resolve(matched)
          }
          return new Promise((resEv, rejEv) => {
            const timer = setTimeout(() => {
              const pos = waiters.findIndex((w) => w.timer === timer)
              if (pos !== -1) waiters.splice(pos, 1)
              rejEv(new Error(`Timed out waiting for WebSocket event after ${timeoutMs}ms`))
            }, timeoutMs)
            waiters.push({ predicate, timer, resolve: resEv, reject: rejEv })
          })
        },
        close() {
          if (closed) return
          try {
            sendMaskedFrame(0x08)
          } catch {
            // Socket may already be closing
          }
          closed = true
          socket.destroy()
        }
      })
    })
    req.end()
  })
}

export { git }
