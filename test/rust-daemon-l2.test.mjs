import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { randomBytes } from 'node:crypto'
import {
  copyFileSync,
  cpSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync
} from 'node:fs'
import http from 'node:http'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const SCRIPT_DIR = dirname(fileURLToPath(import.meta.url))
const REPO = resolve(SCRIPT_DIR, '..')
const EXT = process.platform === 'win32' ? '.exe' : ''
const DAEMON_BIN = join(REPO, 'target', 'debug', `warmstart-daemon${EXT}`)
const BUILD_SCRIPT = join(REPO, 'scripts', 'build-rust.mjs')
const COSTMODELS_DIR = join(REPO, 'costmodels')

let passed = 0
function check(label, cond, detail = '') {
  if (!cond) {
    throw new Error(`FAIL: ${label}${detail ? ` (${detail})` : ''}`)
  }
  passed += 1
  console.log(`PASS  ${label}${detail ? ` — ${detail}` : ''}`)
}

function section(name) {
  console.log(`\n── ${name} ──`)
}

function sleep(ms) {
  return new Promise((res) => setTimeout(res, ms))
}

/**
 * Build a scrubbed environment without leaking WARMSTART_*, AGENTYARD_*, or
 * MULTI_AGENT_CONTROLLER_* variables into spawned Rust daemon processes.
 */
function cleanEnv(extra = {}, stripKeys = []) {
  const stripLower = new Set(stripKeys.map((k) => k.toLowerCase()))
  const out = {}
  for (const [k, v] of Object.entries(process.env)) {
    if (v === undefined) continue
    const upper = k.toUpperCase()
    if (
      upper.startsWith('WARMSTART_') ||
      upper.startsWith('AGENTYARD_') ||
      upper.startsWith('MULTI_AGENT_CONTROLLER_')
    ) {
      continue
    }
    if (stripLower.has(k.toLowerCase())) {
      continue
    }
    out[k] = v
  }
  return { ...out, ...extra }
}

function ensureDaemonBinary() {
  if (existsSync(DAEMON_BIN)) return
  console.log(`Binary not found at ${DAEMON_BIN}; running node scripts/build-rust.mjs...`)
  const res = spawnSync(process.execPath, [BUILD_SCRIPT], {
    cwd: REPO,
    stdio: 'inherit'
  })
  if (res.error || res.status !== 0 || !existsSync(DAEMON_BIN)) {
    throw new Error(
      `Missing ${DAEMON_BIN}. Run "node scripts/build-rust.mjs" before running this test.`
    )
  }
}

function seedCostModels(dataDir) {
  const dst = join(dataDir, 'costmodels')
  mkdirSync(dst, { recursive: true })
  for (const entry of readdirSync(COSTMODELS_DIR)) {
    if (entry.endsWith('.json')) {
      copyFileSync(join(COSTMODELS_DIR, entry), join(dst, entry))
    }
  }
}

async function httpJson(url, options = {}) {
  const res = await fetch(url, options)
  const text = await res.text()
  let body
  try {
    body = JSON.parse(text)
  } catch {
    body = text
  }
  return {
    status: res.status,
    headers: res.headers,
    body
  }
}

/**
 * Minimal zero-dependency RFC 6455 WebSocket client for loopback `/events`.
 * Supports bearer auth header, unmasked server text frames (7/16/64-bit lengths),
 * ping/pong, and clean Close handshake.
 */
function connectEvents(port, token) {
  return new Promise((resolveConn, rejectConn) => {
    const key = randomBytes(16).toString('base64')
    const headers = {
      Connection: 'Upgrade',
      Upgrade: 'websocket',
      'Sec-WebSocket-Version': '13',
      'Sec-WebSocket-Key': key
    }
    if (token) {
      headers.Authorization = `Bearer ${token}`
    }

    const req = http.request({
      hostname: '127.0.0.1',
      port,
      path: '/events',
      method: 'GET',
      headers
    })

    const fail = (err) => {
      req.destroy()
      rejectConn(err)
    }

    req.once('error', fail)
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
            try {
              queue.push(JSON.parse(text))
              wakeWaiters()
            } catch {
              // Ignore non-JSON frames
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

async function waitForEndpoint(child, endpointPath, timeoutMs = 15_000) {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      throw new Error(`Daemon exited early with code ${child.exitCode} before writing ${endpointPath}`)
    }
    if (existsSync(endpointPath)) {
      try {
        const raw = readFileSync(endpointPath, 'utf8')
        return JSON.parse(raw)
      } catch {
        // Retry briefly if read raced with publication
      }
    }
    await sleep(50)
  }
  throw new Error(`Timed out waiting for ${endpointPath} after ${timeoutMs}ms`)
}

async function spawnDaemon(dataDir, env, options = {}) {
  const child = spawn(DAEMON_BIN, [], {
    env,
    stdio: ['ignore', 'pipe', 'pipe'],
    windowsHide: true
  })

  const output = []
  child.stdout.on('data', (chunk) => output.push(chunk.toString('utf8')))
  child.stderr.on('data', (chunk) => output.push(chunk.toString('utf8')))

  const exitPromise = new Promise((res) => {
    child.once('close', (code, signal) => res({ code, signal, output: output.join('') }))
  })

  const endpointPath = join(dataDir, 'orchestratord.json')
  const lockPath = join(dataDir, 'orchestratord.lock')
  const endpoint = await waitForEndpoint(child, endpointPath, options.timeoutMs ?? 15_000)
  const baseUrl = `http://127.0.0.1:${endpoint.port}`
  let nextId = 1

  const rpcRaw = async (method, params, authToken = endpoint.token) => {
    const id = nextId
    nextId += 1
    const payload = params === undefined ? { id, method } : { id, method, params }
    const headers = { 'content-type': 'application/json' }
    if (authToken) {
      headers.authorization = `Bearer ${authToken}`
    }
    return httpJson(`${baseUrl}/rpc`, {
      method: 'POST',
      headers,
      body: JSON.stringify(payload)
    })
  }

  const agentRaw = async (method, params, authToken = null) => {
    const id = nextId
    nextId += 1
    const payload = params === undefined ? { id, method } : { id, method, params }
    const headers = { 'content-type': 'application/json' }
    if (authToken) {
      headers.authorization = `Bearer ${authToken}`
    }
    return httpJson(`${baseUrl}/agent`, {
      method: 'POST',
      headers,
      body: JSON.stringify(payload)
    })
  }

  const rpc = async (method, params) => {
    const res = await rpcRaw(method, params)
    assert.equal(res.status, 200, `${method} HTTP status=${res.status} body=${JSON.stringify(res.body)}`)
    assert.equal(res.body?.ok, true, `${method} failed: ${JSON.stringify(res.body)}`)
    return res.body.result
  }

  const get = (path, authToken = endpoint.token) => {
    const headers = authToken ? { authorization: `Bearer ${authToken}` } : {}
    return httpJson(`${baseUrl}${path}`, { headers })
  }

  const shutdown = async (timeoutMs = 10_000) => {
    if (child.exitCode !== null) {
      return { code: child.exitCode, signal: null, output: output.join('') }
    }
    try {
      await rpcRaw('daemon.shutdown')
    } catch {
      // Fallback handled below only on our own ChildProcess handle
    }
    const result = await Promise.race([
      exitPromise,
      sleep(timeoutMs).then(() => null)
    ])
    if (result) return result
    child.kill()
    return exitPromise
  }

  return {
    child,
    endpoint,
    endpointPath,
    lockPath,
    baseUrl,
    exitPromise,
    rpcRaw,
    agentRaw,
    rpc,
    get,
    shutdown
  }
}

async function runSecondDaemonExpectRefused(env) {
  const child = spawn(DAEMON_BIN, [], {
    env,
    stdio: ['ignore', 'pipe', 'pipe'],
    windowsHide: true
  })
  const output = []
  child.stdout.on('data', (chunk) => output.push(chunk.toString('utf8')))
  child.stderr.on('data', (chunk) => output.push(chunk.toString('utf8')))

  const exit = await Promise.race([
    new Promise((res) => {
      child.once('close', (code) => res({ code, output: output.join('') }))
    }),
    sleep(10_000).then(() => {
      child.kill()
      throw new Error('Second daemon did not refuse contended lockfile within 10s')
    })
  ])
  return exit
}

function legacyPathsFor(root) {
  if (process.platform === 'win32') {
    return {
      env: cleanEnv({ APPDATA: root, USERPROFILE: root }, ['APPDATA', 'USERPROFILE']),
      legacyDir: join(root, 'agentyard'),
      targetDir: join(root, 'warmstart')
    }
  }
  if (process.platform === 'darwin') {
    const appSupport = join(root, 'Library', 'Application Support')
    return {
      env: cleanEnv({ HOME: root }, ['HOME']),
      legacyDir: join(appSupport, 'agentyard'),
      targetDir: join(appSupport, 'warmstart')
    }
  }
  return {
    env: cleanEnv({ XDG_DATA_HOME: root, HOME: root }, ['XDG_DATA_HOME', 'HOME']),
    legacyDir: join(root, 'agentyard'),
    targetDir: join(root, 'warmstart')
  }
}

async function main() {
  ensureDaemonBinary()
  check('warmstart-daemon binary exists', existsSync(DAEMON_BIN), DAEMON_BIN)

  const tempRoot = mkdtempSync(join(tmpdir(), 'warmstart-rust-l2-'))
  const dataDir = join(tempRoot, 'data')
  const projectDir = join(tempRoot, 'sample-project')
  const legacyRoot = join(tempRoot, 'legacy-profile')
  mkdirSync(dataDir, { recursive: true })
  mkdirSync(projectDir, { recursive: true })
  seedCostModels(dataDir)

  let daemon = null
  let legacyDaemon = null
  let wsClient = null

  try {
    // ---------------------------------------------------------------- (a) startup & PID lock
    section('startup, endpoint & lock')
    const daemonEnv = cleanEnv({ WARMSTART_DATA_DIR: dataDir })
    daemon = await spawnDaemon(dataDir, daemonEnv)

    check(
      'orchestratord.json published with pid, ephemeral port, token, version, startedAt',
      daemon.endpoint.pid === daemon.child.pid &&
        Number.isInteger(daemon.endpoint.port) &&
        daemon.endpoint.port > 0 &&
        typeof daemon.endpoint.token === 'string' &&
        daemon.endpoint.token.length >= 32 &&
        typeof daemon.endpoint.version === 'string' &&
        Number.isInteger(daemon.endpoint.startedAt),
      `pid=${daemon.endpoint.pid} port=${daemon.endpoint.port} v=${daemon.endpoint.version}`
    )
    check('orchestratord.lock exists while daemon runs', existsSync(daemon.lockPath))

    const second = await runSecondDaemonExpectRefused(daemonEnv)
    check(
      'second daemon on same data dir is refused by PID lock (exit 3)',
      second.code === 3,
      `exit=${second.code}`
    )

    // ---------------------------------------------------------------- (b) auth & health
    section('health & auth')
    const healthNoAuth = await daemon.get('/health', null)
    check('GET /health without bearer token returns 401', healthNoAuth.status === 401)

    const healthOk = await daemon.get('/health')
    check(
      'GET /health with bearer token returns 200 and ACAO null',
      healthOk.status === 200 &&
        healthOk.body?.ok === true &&
        healthOk.body?.version === daemon.endpoint.version &&
        healthOk.body?.uptimeMs >= 0 &&
        healthOk.headers.get('access-control-allow-origin') === 'null',
      `uptimeMs=${healthOk.body?.uptimeMs}`
    )

    const rpcNoAuth = await daemon.rpcRaw('project.list', undefined, null)
    const rpcBadAuth = await daemon.rpcRaw('project.list', undefined, 'not-the-daemon-token')
    check(
      'POST /rpc without or with wrong bearer token returns 401',
      rpcNoAuth.status === 401 && rpcBadAuth.status === 401
    )

    let wsUnauthRejected = false
    try {
      const unexpected = await connectEvents(daemon.endpoint.port, null)
      unexpected.close()
    } catch (err) {
      wsUnauthRejected = String(err?.message ?? err).includes('401')
    }
    check('GET /events WebSocket upgrade without token returns 401', wsUnauthRejected)

    // ---------------------------------------------------------------- (d) WebSocket connect before mutations
    section('websocket /events & CRUD lifecycle')
    wsClient = await connectEvents(daemon.endpoint.port, daemon.endpoint.token)
    check('GET /events WebSocket upgrade succeeds with bearer token', true)

    // Projects CRUD + WS event
    const addedProject = await daemon.rpc('project.add', {
      root: projectDir,
      name: 'Alpha'
    })
    const projEvent = await wsClient.nextEvent(
      (ev) => ev?.type === 'project.changed' && ev?.project?.id === addedProject.id
    )
    check(
      'project.add emits real-time project.changed over /events',
      projEvent.project.name === 'Alpha',
      `id=${addedProject.id}`
    )

    const projectsAfterAdd = await daemon.rpc('project.list')
    check(
      'project.list includes newly added project',
      projectsAfterAdd.some((p) => p.id === addedProject.id)
    )

    const renamed = await daemon.rpc('project.rename', {
      id: addedProject.id,
      name: 'Alpha Renamed'
    })
    check('project.rename updates project name', renamed.name === 'Alpha Renamed')

    const archived = await daemon.rpc('project.archive', { id: addedProject.id })
    const projectsWhenArchived = await daemon.rpc('project.list')
    check(
      'project.archive hides project from active project.list',
      archived.archivedAt !== null && !projectsWhenArchived.some((p) => p.id === addedProject.id)
    )

    await daemon.rpc('project.unarchive', { id: addedProject.id })

    // Tasks CRUD + WS event
    const createdTask = await daemon.rpc('task.create', {
      title: 'Rust L2 task',
      projectId: addedProject.id
    })
    const taskEvent = await wsClient.nextEvent(
      (ev) => ev?.type === 'task.changed' && ev?.task?.id === createdTask.id
    )
    check(
      'task.create emits real-time task.changed over /events',
      taskEvent.task.title === 'Rust L2 task' && createdTask.seq === 1,
      `seq=${createdTask.seq}`
    )

    const tasksAfterCreate = await daemon.rpc('task.list', { projectId: addedProject.id })
    check(
      'task.list returns created task',
      tasksAfterCreate.some((t) => t.id === createdTask.id)
    )

    const updatedTask = await daemon.rpc('task.update', {
      id: createdTask.id,
      title: 'Rust L2 task updated',
      priority: 'P1'
    })
    check(
      'task.update updates title and priority',
      updatedTask.title === 'Rust L2 task updated' && updatedTask.priority === 'P1'
    )

    const cancelledTask = await daemon.rpc('task.cancel', {
      id: createdTask.id,
      restingState: 'cancelled',
      reason: 'l2 verification'
    })
    check('task.cancel moves task to cancelled resting state', cancelledTask.status === 'cancelled')

    const deletedTask = await daemon.rpc('task.delete', { id: createdTask.id })
    const tasksAfterDelete = await daemon.rpc('task.list', { projectId: addedProject.id })
    check(
      'task.delete soft-deletes and hides task from default task.list',
      typeof deletedTask.deletedAt === 'number' && !tasksAfterDelete.some((t) => t.id === createdTask.id)
    )

    const delProj = await daemon.rpc('project.delete', { id: addedProject.id })
    const projectsAfterDelete = await daemon.rpc('project.list')
    check(
      'project.delete soft-deletes and hides project from project.list',
      delProj?.ok === true && !projectsAfterDelete.some((p) => p.id === addedProject.id)
    )

    // Workers CRUD
    const createdWorker = await daemon.rpc('worker.create', {
      adapterId: 'claude-code',
      label: 'L2 Worker'
    })
    const workersAfterCreate = await daemon.rpc('worker.list')
    check(
      'worker.create inserts worker visible in worker.list',
      workersAfterCreate.some((w) => w.id === createdWorker.id && w.label === 'L2 Worker')
    )

    const updatedWorker = await daemon.rpc('worker.update', {
      id: createdWorker.id,
      label: 'L2 Worker Renamed',
      enabled: false,
      maxConcurrent: 3
    })
    check(
      'worker.update persists label, enabled, and maxConcurrent',
      updatedWorker.label === 'L2 Worker Renamed' &&
        updatedWorker.enabled === false &&
        updatedWorker.maxConcurrent === 3
    )

    // Quota record/latest
    const sampledAt = Date.now()
    const recordedQuota = await daemon.rpc('quota.record', {
      workerId: createdWorker.id,
      sampledAt,
      source: 'cli',
      windows: [
        {
          id: '5h',
          label: '5h',
          percent: 32.5,
          resetsAt: sampledAt + 3_600_000
        }
      ]
    })
    const latestQuota = await daemon.rpc('quota.latest', { workerId: createdWorker.id })
    check(
      'quota.record and quota.latest round-trip snapshot with freshness',
      recordedQuota.stale === false &&
        latestQuota?.quota?.snapshot?.windows?.[0]?.percent === 32.5 &&
        typeof latestQuota?.quota?.ageMs === 'number'
    )

    const retiredWorker = await daemon.rpc('worker.retire', { id: createdWorker.id })
    const activeWorkers = await daemon.rpc('worker.list')
    const allWorkers = await daemon.rpc('worker.list', { includeRetired: true })
    check(
      'worker.retire hides worker by default while preserving it under includeRetired',
      retiredWorker.retiredAt !== null &&
        !activeWorkers.some((w) => w.id === createdWorker.id) &&
        allWorkers.some((w) => w.id === createdWorker.id)
    )

    // Settings CRUD
    await daemon.rpc('settings.set', { key: 'probeIntervalMinutes', value: 9 })
    const gotSetting = await daemon.rpc('settings.get', { key: 'probeIntervalMinutes' })
    const allSettings = await daemon.rpc('settings.get')
    check(
      'settings.set and settings.get persist key and map values',
      gotSetting.value === 9 && allSettings.probeIntervalMinutes === 9
    )
    const delSetting = await daemon.rpc('settings.delete', { key: 'probeIntervalMinutes' })
    const afterDelSetting = await daemon.rpc('settings.get', { key: 'probeIntervalMinutes' })
    check(
      'settings.delete removes setting key',
      delSetting.deleted === true && afterDelSetting.value === null
    )

    // Cost catalog RPCs
    const models = await daemon.rpc('cost.models')
    check(
      'cost.models serves loaded versioned cost model catalog',
      Array.isArray(models) &&
        models.length >= 5 &&
        models.some((m) => m.id === 'anthropic.subscription.2026-08'),
      `count=${models.length}`
    )

    const priced = await daemon.rpc('cost.lookup', {
      costModelId: 'anthropic.subscription.2026-08',
      modelId: 'claude-sonnet-5-5'
    })
    const unpriced = await daemon.rpc('cost.lookup', {
      costModelId: 'anthropic.subscription.2026-08',
      modelId: 'no-such-model-99'
    })
    check(
      'cost.lookup returns priced hit and explicit unpriced verdict with basis',
      priced.kind === 'priced' &&
        unpriced.kind === 'unpriced' &&
        typeof unpriced.basis === 'string' &&
        unpriced.basis.length > 0
    )

    const objectives = await daemon.rpc('cost.objectives')
    check(
      'cost.objectives returns all four presets',
      ['economy', 'balanced', 'velocity', 'quality'].every((k) => Boolean(objectives?.[k]))
    )

    // VCS CoW probe & daemon timings
    const cow = await daemon.rpc('vcs.cowProbe', { targetDir: tempRoot })
    check(
      'vcs.cowProbe returns native filesystem probe result',
      typeof cow?.filesystem === 'string' && cow.filesystem.length > 0,
      `fs=${cow?.filesystem} supported=${cow?.supported}`
    )

    const timings = await daemon.rpc('daemon.timings')
    check(
      'daemon.timings records RPC total timings',
      Array.isArray(timings?.rows) &&
        timings.rows.some((r) => r.label === 'RPC total project.add'),
      `rows=${timings?.rows?.length}`
    )

    // ---------------------------------------------------------------- (d2) Wave 4 L2 RPC surface & /agent auth
    section('wave 4 L2 RPC surface & /agent auth')
    const agentNoAuth = await daemon.agentRaw('agent.projectList', undefined, null)
    const agentBadAuth = await daemon.agentRaw('agent.projectList', undefined, 'not-an-agent-token')
    const agentDaemonTok = await daemon.agentRaw('agent.projectList', undefined, daemon.endpoint.token)
    check(
      'POST /agent rejects missing and invalid bearer tokens with 401',
      agentNoAuth.status === 401 && agentBadAuth.status === 401
    )
    check(
      'POST /agent rejects main daemon RPC bearer token with 401',
      agentDaemonTok.status === 401
    )

    const w4Worker = await daemon.rpc('worker.create', {
      adapterId: 'claude-code',
      label: 'Wave4 Seat',
      enabled: false
    })

    const adapters = await daemon.rpc('adapter.list')
    check(
      'adapter.list returns built-in adapters including claude-code',
      Array.isArray(adapters) &&
        adapters.length >= 3 &&
        adapters.some((a) => a?.id === 'claude-code'),
      `count=${adapters?.length}`
    )

    const fleet = await daemon.rpc('fleet.list')
    check(
      'fleet.list includes active Wave4 worker',
      Array.isArray(fleet) && fleet.some((entry) => entry?.worker?.id === w4Worker.id),
      `count=${fleet?.length}`
    )

    const modelOpts = await daemon.rpc('model.options')
    const claudeOpts = Array.isArray(modelOpts)
      ? modelOpts.find((o) => o?.adapterId === 'claude-code')
      : null
    check(
      'model.options returns non-empty models for claude-code',
      Array.isArray(claudeOpts?.models) && claudeOpts.models.length > 0,
      `claudeModels=${claudeOpts?.models?.length}`
    )

    const costModelsList = await daemon.rpc('costmodel.list')
    check(
      'costmodel.list serves loaded versioned cost models',
      Array.isArray(costModelsList) &&
        costModelsList.length >= 5 &&
        costModelsList.some((m) => m?.id === 'anthropic.subscription.2026-08'),
      `count=${costModelsList?.length}`
    )

    const costReport = await daemon.rpc('cost.report')
    const objSum =
      (costReport?.objective?.cost ?? 0) +
      (costReport?.objective?.velocity ?? 0) +
      (costReport?.objective?.quality ?? 0)
    check(
      'cost.report returns normalized objective, reserves, and human latency',
      Math.abs(objSum - 1.0) < 0.001 &&
        Array.isArray(costReport?.reserves) &&
        costReport.reserves.length > 0 &&
        typeof costReport?.medianHumanLatencyMs === 'number' &&
        costReport.medianHumanLatencyMs > 0,
      `reserves=${costReport?.reserves?.length}`
    )

    const doctor = await daemon.rpc('doctor.run')
    check(
      'doctor.run returns structured diagnostics with warnings',
      Array.isArray(doctor?.warnings) && doctor.warnings.length > 0,
      `warnings=${doctor?.warnings?.length}`
    )

    const w4ProjectDir = join(tempRoot, 'wave4-project')
    mkdirSync(w4ProjectDir, { recursive: true })
    const w4Project = await daemon.rpc('project.add', {
      root: w4ProjectDir,
      name: 'Wave4 Project'
    })
    const w4Policy = await daemon.rpc('project.setPolicy', {
      id: w4Project.id,
      poolSize: 2
    })
    const resources = await daemon.rpc('resource.list')
    const wsRes = Array.isArray(resources)
      ? resources.find((r) => r?.resource?.id === `workspace:${w4Project.id}`)
      : null
    check(
      'project.setPolicy and resource.list materialize workspace pool capacity',
      w4Policy?.id === w4Project.id && wsRes?.resource?.capacity === 2,
      `capacity=${wsRes?.resource?.capacity}`
    )

    const w4ConfigDir = join(w4ProjectDir, '.warmstart')
    mkdirSync(w4ConfigDir, { recursive: true })
    writeFileSync(
      join(w4ConfigDir, 'project.json'),
      JSON.stringify({ name: 'Wave4 Project', poolSize: 3 }),
      'utf8'
    )
    const w4Reloaded = await daemon.rpc('project.reload', { id: w4Project.id })
    const reloadedCfg =
      typeof w4Reloaded?.config === 'object' && w4Reloaded.config !== null
        ? w4Reloaded.config
        : JSON.parse(w4Reloaded?.configJson ?? '{}')
    check(
      'project.reload loads updated .warmstart/project.json config',
      Boolean(w4Reloaded?.configPath) && reloadedCfg?.poolSize === 3,
      `poolSize=${reloadedCfg?.poolSize}`
    )

    const w4Task = await daemon.rpc('task.create', {
      title: 'Wave4 primary task',
      projectId: w4Project.id
    })
    const w4Dep = await daemon.rpc('task.create', {
      title: 'Wave4 dependent task',
      projectId: w4Project.id,
      dependsOn: [w4Task.id]
    })
    const delCheck = await daemon.rpc('task.deleteCheck', { id: w4Task.id })
    check(
      'task.deleteCheck reports blockers for task with dependent',
      w4Dep.status === 'blocked' &&
        delCheck?.ok === false &&
        Array.isArray(delCheck?.blockers) &&
        delCheck.blockers.length > 0 &&
        Array.isArray(delCheck?.reasons) &&
        delCheck.reasons.length > 0
    )

    const est = await daemon.rpc('task.estimate', { id: w4Task.id })
    check(
      'task.estimate returns token estimate, confidence, and basis',
      typeof est?.tokens === 'number' &&
        est.tokens > 0 &&
        typeof est?.confidence === 'string' &&
        typeof est?.basis === 'string' &&
        est.basis.length > 0,
      `tokens=${est?.tokens} confidence=${est?.confidence}`
    )

    const w4Paused1 = await daemon.rpc('task.cancel', { id: w4Task.id })
    const w4Resumed = await daemon.rpc('task.resume', { id: w4Task.id })
    check(
      'task.resume returns paused task to ready',
      w4Paused1.status === 'paused_user' && w4Resumed.status === 'ready'
    )

    await daemon.rpc('task.cancel', { id: w4Task.id })
    const w4Messaged = await daemon.rpc('task.message', {
      id: w4Task.id,
      text: 'continue wave4 task'
    })
    const w4TaskAfterMsg = await daemon.rpc('task.get', { id: w4Task.id })
    check(
      'task.message requeues paused task back to ready',
      w4Messaged?.outcome === 'requeued' && w4TaskAfterMsg?.task?.status === 'ready'
    )

    const w4Question = await daemon.rpc('question.ask', {
      question: 'Proceed with Wave 4?',
      taskId: w4Task.id
    })
    const openQs = await daemon.rpc('question.list', { taskId: w4Task.id })
    check(
      'question.list returns open question for task',
      Array.isArray(openQs) && openQs.some((q) => q?.id === w4Question.id),
      `count=${openQs?.length}`
    )

    const rule = await daemon.rpc('approval.addRule', {
      tool: 'bash',
      pattern: 'git status',
      effect: 'allow',
      projectId: w4Project.id
    })
    const approvals = await daemon.rpc('approval.list')
    check(
      'approval.addRule records allow rule and approval.list returns array',
      rule?.effect === 'allow' && Array.isArray(approvals)
    )

    const tick = await daemon.rpc('scheduler.tick')
    check(
      'scheduler.tick completes with zero dispatches on disabled seat and explanatory note',
      tick?.dispatched === 0 && typeof tick?.note === 'string' && tick.note.length > 0,
      `note=${tick?.note}`
    )

    const chatSend = await daemon.rpc('chat.send', { text: 'status?' })
    const chatHistory = await daemon.rpc('chat.history')
    check(
      'chat.history records human prompt and system refusal when no controller is available',
      chatSend?.ok === false &&
        Array.isArray(chatHistory) &&
        chatHistory.some((m) => m?.role === 'human') &&
        chatHistory.some((m) => m?.role === 'system'),
      `messages=${chatHistory?.length}`
    )

    const ctrlReport = await daemon.rpc('controller.report')
    check(
      'controller.report reports zero spent tokens, pending count, and controller list',
      ctrlReport?.spentTokens === 0 &&
        typeof ctrlReport?.pending === 'number' &&
        Array.isArray(ctrlReport?.controllers)
    )

    const remoteStatus = await daemon.rpc('remote.status')
    check(
      'remote.status defaults to disabled and not listening',
      remoteStatus?.enabled === false && remoteStatus?.listening === false
    )

    const phoneDisabled = await daemon.rpcRaw('remote.pairingCode', { kind: 'phone' })
    check(
      'remote.pairingCode refuses phone pairing while listener is disabled',
      phoneDisabled.body?.ok === false
    )

    await daemon.rpc('remote.setBind', { bind: 'loopback', port: 0 })
    await daemon.rpc('remote.setEnabled', { enabled: true })
    const remoteListening = await daemon.rpc('remote.status')
    const phoneCode = await daemon.rpc('remote.pairingCode', { kind: 'phone' })
    const desktopRefused = await daemon.rpcRaw('remote.pairingCode', { kind: 'desktop' })
    await daemon.rpc('remote.setEnabled', { enabled: false })
    check(
      'remote.pairingCode issues phone pairing URL once listening and refuses desktop without TLS',
      remoteListening?.enabled === true &&
        remoteListening?.listening === true &&
        typeof phoneCode?.code === 'string' &&
        phoneCode.kind === 'phone' &&
        typeof phoneCode?.url === 'string' &&
        phoneCode.url.includes('/#/pair?code=') &&
        desktopRefused.body?.ok === false
    )

    // ---------------------------------------------------------------- (e) graceful shutdown
    section('graceful shutdown & cleanup')
    wsClient.close()
    wsClient = null

    const shutdownReply = await daemon.rpc('daemon.shutdown')
    const exitInfo = await Promise.race([
      daemon.exitPromise,
      sleep(10_000).then(() => {
        throw new Error('Daemon did not exit within 10s after daemon.shutdown')
      })
    ])
    const savedEndpointPath = daemon.endpointPath
    const savedLockPath = daemon.lockPath
    daemon = null

    check(
      'daemon.shutdown stops process cleanly with exit code 0',
      shutdownReply?.stopping === true && exitInfo.code === 0,
      `exit=${exitInfo.code}`
    )
    check(
      'orchestratord.json and orchestratord.lock removed on clean shutdown',
      !existsSync(savedEndpointPath) && !existsSync(savedLockPath)
    )

    // ---------------------------------------------------------------- (f) legacy agentyard adoption
    section('legacy agentyard data dir adoption')
    const { env: legacyEnv, legacyDir, targetDir } = legacyPathsFor(legacyRoot)
    const legacyWorkerMarkerDir = join(legacyDir, 'workers', 'legacy-w1')
    mkdirSync(legacyWorkerMarkerDir, { recursive: true })
    cpSync(join(dataDir, 'warmstart.db'), join(legacyDir, 'agentyard.db'))
    for (const suffix of ['-wal', '-shm']) {
      const sidecar = join(dataDir, `warmstart.db${suffix}`)
      if (existsSync(sidecar)) {
        cpSync(sidecar, join(legacyDir, `agentyard.db${suffix}`))
      }
    }
    writeFileSync(join(legacyWorkerMarkerDir, 'marker.txt'), 'migrated-ok', 'utf8')

    legacyDaemon = await spawnDaemon(targetDir, legacyEnv)
    check(
      'legacy agentyard directory adopted into warmstart target dir',
      existsSync(join(targetDir, 'warmstart.db')) &&
        existsSync(join(targetDir, 'workers', 'legacy-w1', 'marker.txt')) &&
        !existsSync(legacyDir),
      targetDir
    )

    const migratedWorkers = await legacyDaemon.rpc('worker.list', { includeRetired: true })
    check(
      'migrated agentyard.db rows are served by warmstart-daemon',
      migratedWorkers.some((w) => w.id === createdWorker.id),
      `workers=${migratedWorkers.length}`
    )

    const legacyExit = await legacyDaemon.shutdown()
    const legacyEndpointPath = legacyDaemon.endpointPath
    const legacyLockPath = legacyDaemon.lockPath
    legacyDaemon = null
    check(
      'adopted-dir daemon shuts down cleanly with exit code 0 and removes endpoint/lock',
      legacyExit.code === 0 && !existsSync(legacyEndpointPath) && !existsSync(legacyLockPath),
      `exit=${legacyExit.code}`
    )

    console.log(`\nAll ${passed} rust-daemon-l2 checks passed.`)
  } finally {
    if (wsClient) wsClient.close()
    if (daemon) await daemon.shutdown().catch(() => {})
    if (legacyDaemon) await legacyDaemon.shutdown().catch(() => {})
    rmSync(tempRoot, { recursive: true, force: true })
  }
}

main().catch((err) => {
  console.error(err)
  process.exitCode = 1
})
