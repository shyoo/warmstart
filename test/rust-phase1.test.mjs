import assert from 'node:assert/strict'
import { execFile, spawn } from 'node:child_process'
import { existsSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import http from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createInterface } from 'node:readline'

const REPO = process.cwd()
const EXT = process.platform === 'win32' ? '.exe' : ''
const AGENT_BIN = join(REPO, 'target', 'debug', `warmstart-agent${EXT}`)
const MCP_BIN = join(REPO, 'target', 'debug', `warmstart-mcp${EXT}`)

function check(label, cond, detail = '') {
  if (!cond) {
    throw new Error(`FAIL: ${label}${detail ? ` (${detail})` : ''}`)
  }
  console.log(`PASS  ${label}${detail ? ` — ${detail}` : ''}`)
}

/** Build a clean env for child Rust binaries without leaking the host session's WARMSTART_* vars. */
function cleanEnv(extra = {}) {
  const out = {}
  for (const [k, v] of Object.entries(process.env)) {
    if (
      k.startsWith('WARMSTART_') ||
      k.startsWith('MULTI_AGENT_CONTROLLER_') ||
      k.startsWith('AGENTYARD_')
    ) {
      continue
    }
    if (v !== undefined) out[k] = v
  }
  return { ...out, ...extra }
}

function runAgent(args, env, timeoutMs = 10_000) {
  return new Promise((resolve, reject) => {
    execFile(
      AGENT_BIN,
      args,
      { env, timeout: timeoutMs, windowsHide: true, encoding: 'utf8' },
      (err, stdout, stderr) => {
        if (err && typeof err.code !== 'number') {
          reject(err)
          return
        }
        const code = err ? err.code : 0
        resolve({ code, stdout: stdout ?? '', stderr: stderr ?? '' })
      }
    )
  })
}

function startMockServer(expectedToken, expectedPath, handler) {
  const requests = []
  const server = http.createServer((req, res) => {
    const auth = req.headers.authorization ?? ''
    if (auth !== `Bearer ${expectedToken}`) {
      res.writeHead(401, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ id: 0, ok: false, error: { message: 'unauthorized' } }))
      return
    }
    if (req.method !== 'POST' || req.url !== expectedPath) {
      res.writeHead(404, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ id: 0, ok: false, error: { message: 'not found' } }))
      return
    }
    let raw = ''
    req.setEncoding('utf8')
    req.on('data', (chunk) => {
      raw += chunk
    })
    req.on('end', () => {
      let body
      try {
        body = JSON.parse(raw)
      } catch {
        res.writeHead(400, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ id: 0, ok: false, error: { message: 'bad json' } }))
        return
      }
      requests.push({ headers: req.headers, body })
      const reply = handler(body)
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify(reply))
    })
  })

  return new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', () => {
      const addr = server.address()
      resolve({
        port: addr.port,
        requests,
        close: () =>
          new Promise((resClose) => {
            server.close(() => resClose())
          })
      })
    })
  })
}

async function runMcpSession(env, requests) {
  const child = spawn(MCP_BIN, [], {
    env,
    stdio: ['pipe', 'pipe', 'pipe'],
    windowsHide: true
  })

  const stderrChunks = []
  child.stderr.on('data', (d) => stderrChunks.push(d.toString('utf8')))

  const responses = new Map()
  const waiters = new Map()
  const rl = createInterface({ input: child.stdout })
  rl.on('line', (line) => {
    const trimmed = line.trim()
    if (!trimmed) return
    const msg = JSON.parse(trimmed)
    if (msg.id !== undefined && msg.id !== null) {
      responses.set(msg.id, msg)
      const wake = waiters.get(msg.id)
      if (wake) {
        waiters.delete(msg.id)
        wake(msg)
      }
    }
  })

  const send = (frame) => {
    child.stdin.write(`${JSON.stringify(frame)}\n`)
  }

  const waitForId = (id, timeoutMs = 10_000) => {
    if (responses.has(id)) return Promise.resolve(responses.get(id))
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        waiters.delete(id)
        reject(new Error(`Timed out waiting for MCP response id=${id}; stderr=${stderrChunks.join('')}`))
      }, timeoutMs)
      waiters.set(id, (msg) => {
        clearTimeout(timer)
        resolve(msg)
      })
    })
  }

  const exitPromise = new Promise((resolve) => {
    child.once('close', (code) => resolve(code))
  })

  try {
    const ordered = []
    for (const req of requests) {
      send(req)
      if (req.id !== undefined) {
        ordered.push(await waitForId(req.id))
      }
    }
    child.stdin.end()
    const code = await Promise.race([
      exitPromise,
      new Promise((_, reject) =>
        setTimeout(() => reject(new Error('warmstart-mcp did not exit after stdin EOF')), 10_000)
      )
    ])
    return { code, responses: ordered, stderr: stderrChunks.join('') }
  } finally {
    rl.close()
    if (child.exitCode === null) child.kill()
  }
}

async function main() {
  check(
    'warmstart-agent and warmstart-mcp binaries exist',
    existsSync(AGENT_BIN) && existsSync(MCP_BIN),
    `${AGENT_BIN} & ${MCP_BIN}`
  )

  const tempDir = mkdtempSync(join(tmpdir(), 'warmstart-rust-phase1-'))
  let agentServer = null
  let mcpServer = null

  try {
    const agentToken = 'agent-secret-token'
    const rpcToken = 'daemon-secret-token'

    agentServer = await startMockServer(agentToken, '/agent', (body) => {
      if (body.method === 'agent.taskRead') {
        if (body.params?.task === 'missing') {
          return { id: body.id, ok: false, error: { message: 'Task missing not found' } }
        }
        return {
          id: body.id,
          ok: true,
          result: { seq: 42, title: 'Read ok', status: 'running' }
        }
      }
      if (body.method === 'agent.createTask') {
        return {
          id: body.id,
          ok: true,
          result: {
            ok: true,
            seq: 1637,
            projectName: 'warmstart',
            status: body.params?.notBefore ? 'scheduled' : 'ready',
            notBefore: body.params?.notBefore ?? null,
            landingTarget: 'main'
          }
        }
      }
      if (body.method === 'agent.land') {
        return {
          id: body.id,
          ok: true,
          result: { ok: false, reason: 'Checks failed: lint red' }
        }
      }
      return { id: body.id, ok: false, error: { message: `Unexpected method ${body.method}` } }
    })

    const agentEnv = cleanEnv({
      WARMSTART_AGENT_URL: `http://127.0.0.1:${agentServer.port}/agent`,
      WARMSTART_AGENT_TOKEN: agentToken
    })

    // 1. warmstart-agent refuses when env is missing (exit 2)
    const missingEnvRes = await runAgent(['task_read'], cleanEnv())
    assert.equal(missingEnvRes.code, 2)
    check(
      'warmstart-agent refuses with exit 2 when WARMSTART_AGENT_URL/TOKEN missing',
      missingEnvRes.stdout.includes('WARMSTART_AGENT_URL') &&
        missingEnvRes.stdout.includes('WARMSTART_AGENT_TOKEN')
    )

    // 2. Bearer auth & exit 0 happy path
    const readRes = await runAgent(['task_read'], agentEnv)
    assert.equal(readRes.code, 0, readRes.stdout)
    check(
      'warmstart-agent sends bearer auth and exits 0 on tool success',
      readRes.stdout.includes('"seq": 42') &&
        agentServer.requests.at(-1)?.headers.authorization === `Bearer ${agentToken}` &&
        agentServer.requests.at(-1)?.body.method === 'agent.taskRead'
    )

    // 3. BOM --args-file handling
    const bomPath = join(tempDir, 'bom-args.json')
    const bomPayload = {
      title: 'BOM task title',
      prompt: 'Line 1\nLine 2 with %VAR% and "quotes"'
    }
    writeFileSync(bomPath, `\uFEFF${JSON.stringify(bomPayload)}`, 'utf8')
    const bomRes = await runAgent(['task_create', '--args-file', bomPath], agentEnv)
    assert.equal(bomRes.code, 0, bomRes.stdout)
    const bomReq = agentServer.requests.at(-1)?.body
    check(
      'warmstart-agent strips UTF-8 BOM from --args-file and forwards multi-line prompt',
      bomReq?.method === 'agent.createTask' &&
        bomReq?.params?.title === 'BOM task title' &&
        bomReq?.params?.prompt === bomPayload.prompt &&
        bomRes.stdout.includes('Filed as t1637 in warmstart (ready). Landing into main.')
    )

    // 4. --not-before scheduling flag (+2h and ISO-8601)
    const beforeCall = Date.now()
    const schedRelRes = await runAgent(
      ['task_create', '--title', 'Scheduled rel', '--not-before', '+2h'],
      agentEnv
    )
    assert.equal(schedRelRes.code, 0, schedRelRes.stdout)
    const schedRelNb = agentServer.requests.at(-1)?.body.params?.notBefore
    check(
      'warmstart-agent parses relative --not-before (+2h) into future epoch ms',
      typeof schedRelNb === 'number' &&
        schedRelNb >= beforeCall + 2 * 3_600_000 - 2000 &&
        schedRelNb <= Date.now() + 2 * 3_600_000 + 2000 &&
        schedRelRes.stdout.includes('(scheduled for ')
    )

    const schedIsoRes = await runAgent(
      ['task_create', '--title', 'Scheduled iso', '--not-before', '2026-12-27T18:00:00Z'],
      agentEnv
    )
    assert.equal(schedIsoRes.code, 0, schedIsoRes.stdout)
    const schedIsoNb = agentServer.requests.at(-1)?.body.params?.notBefore
    check(
      'warmstart-agent parses ISO-8601 --not-before into exact epoch ms',
      schedIsoNb === Date.parse('2026-12-27T18:00:00Z') &&
        schedIsoRes.stdout.includes('(scheduled for 2026-12-27T18:00:00.000Z)')
    )

    // 5. Exit code 1 on tool refusal / daemon error
    const errRes = await runAgent(['task_read', '--task', 'missing'], agentEnv)
    assert.equal(errRes.code, 1, errRes.stdout)
    const refuseRes = await runAgent(['land_work', '--summary', 'done'], agentEnv)
    assert.equal(refuseRes.code, 1, refuseRes.stdout)
    check(
      'warmstart-agent exits 1 on daemon error and tool refusal',
      errRes.stdout.includes('Task missing not found') &&
        refuseRes.stdout.includes('Nothing was landed: Checks failed: lint red')
    )

    // 6. Exit code 2 on invalid args, unreadable --args-file, and unreachable daemon
    const badArgsRes = await runAgent(['task_depend', '--task', '12'], agentEnv)
    const badFileRes = await runAgent(['task_create', '--args-file', join(tempDir, 'nope.json')], agentEnv)
    const badUrlRes = await runAgent(
      ['task_read'],
      cleanEnv({ WARMSTART_AGENT_URL: 'http://127.0.0.1:1/agent', WARMSTART_AGENT_TOKEN: agentToken })
    )
    assert.equal(badArgsRes.code, 2, badArgsRes.stdout)
    assert.equal(badFileRes.code, 2, badFileRes.stdout)
    assert.equal(badUrlRes.code, 2, badUrlRes.stdout)
    check(
      'warmstart-agent exits 2 on invalid CLI args, unreadable --args-file, and unreachable daemon',
      badArgsRes.stdout.includes('--depends-on: Required') &&
        badFileRes.stdout.includes('Could not read --args-file') &&
        badUrlRes.stdout.includes('warmstart-agent failed:')
    )

    // 7. warmstart-mcp against mock /rpc and <tempDir>/orchestratord.json
    mcpServer = await startMockServer(rpcToken, '/rpc', (body) => {
      if (body.method === 'agent.taskRead') {
        return { id: body.id, ok: true, result: { seq: 99, title: 'MCP worker read' } }
      }
      if (body.method === 'fleet.list') {
        return { id: body.id, ok: true, result: { workers: [{ id: 'w1', label: 'WorkerOne' }] } }
      }
      return { id: body.id, ok: false, error: { message: `Unexpected RPC ${body.method}` } }
    })

    writeFileSync(
      join(tempDir, 'orchestratord.json'),
      JSON.stringify({
        pid: process.pid,
        port: mcpServer.port,
        token: rpcToken,
        version: '0.3.18',
        startedAt: Date.now()
      }),
      'utf8'
    )

    const workerSession = await runMcpSession(
      cleanEnv({
        WARMSTART_DATA_DIR: tempDir,
        WARMSTART_TIER: 'worker',
        WARMSTART_SESSION_ID: 'sess-worker-1'
      }),
      [
        {
          jsonrpc: '2.0',
          id: 1,
          method: 'initialize',
          params: { protocolVersion: '2025-11-25', capabilities: {}, clientInfo: { name: 'test', version: '1' } }
        },
        { jsonrpc: '2.0', method: 'notifications/initialized' },
        { jsonrpc: '2.0', id: 2, method: 'tools/list', params: {} },
        { jsonrpc: '2.0', id: 3, method: 'tools/call', params: { name: 'task_read', arguments: {} } },
        { jsonrpc: '2.0', id: 4, method: 'tools/call', params: { name: 'task_delete', arguments: { id: 't1' } } },
        { jsonrpc: '2.0', id: 5, method: 'tools/call', params: { name: 'fleet_status', arguments: {} } }
      ]
    )

    assert.equal(workerSession.code, 0, workerSession.stderr)
    const [wInit, wList, wRead, wDel, wCtrl] = workerSession.responses
    const workerToolNames = new Set(wList.result.tools.map((t) => t.name))
    check(
      'warmstart-mcp worker tier initializes, lists worker tools, excludes controller tools and task_delete',
      wInit.result.serverInfo.name === 'warmstart' &&
        workerToolNames.has('approve') &&
        workerToolNames.has('task_read') &&
        workerToolNames.has('task_list') &&
        workerToolNames.has('task_resume') &&
        workerToolNames.has('task_modify') &&
        workerToolNames.has('task_complete') &&
        !workerToolNames.has('fleet_status') &&
        !workerToolNames.has('task_cancel') &&
        !workerToolNames.has('task_delete')
    )
    check(
      'warmstart-mcp worker tier reads <tempDataDir>/orchestratord.json for tools/call and blocks task_delete/controller tools',
      wRead.result.isError !== true &&
        wRead.result.content[0].text.includes('MCP worker read') &&
        mcpServer.requests.at(-1)?.body.method === 'agent.taskRead' &&
        wDel.result.isError === true &&
        wCtrl.result.isError === true
    )

    const controllerSession = await runMcpSession(
      cleanEnv({
        WARMSTART_DATA_DIR: tempDir,
        WARMSTART_TIER: 'controller',
        WARMSTART_SESSION_ID: 'sess-ctrl-1'
      }),
      [
        {
          jsonrpc: '2.0',
          id: 1,
          method: 'initialize',
          params: { protocolVersion: '2025-11-25', capabilities: {}, clientInfo: { name: 'test', version: '1' } }
        },
        { jsonrpc: '2.0', method: 'notifications/initialized' },
        { jsonrpc: '2.0', id: 2, method: 'tools/list', params: {} },
        { jsonrpc: '2.0', id: 3, method: 'tools/call', params: { name: 'fleet_status', arguments: {} } },
        { jsonrpc: '2.0', id: 4, method: 'tools/call', params: { name: 'task_delete', arguments: { id: 't1' } } },
        { jsonrpc: '2.0', id: 5, method: 'tools/call', params: { name: 'task_complete', arguments: { summary: 'x' } } }
      ]
    )

    assert.equal(controllerSession.code, 0, controllerSession.stderr)
    const [cInit, cList, cFleet, cDel, cWorker] = controllerSession.responses
    const controllerToolNames = new Set(cList.result.tools.map((t) => t.name))
    check(
      'warmstart-mcp controller tier initializes, lists controller tools, excludes worker tools and task_delete',
      cInit.result.serverInfo.name === 'warmstart' &&
        controllerToolNames.has('approve') &&
        controllerToolNames.has('fleet_status') &&
        controllerToolNames.has('task_list') &&
        controllerToolNames.has('task_update') &&
        !controllerToolNames.has('task_complete') &&
        !controllerToolNames.has('land_work') &&
        !controllerToolNames.has('task_delete')
    )
    check(
      'warmstart-mcp controller tier dispatches fleet_status over /rpc and blocks task_delete/worker tools',
      cFleet.result.isError !== true &&
        cFleet.result.content[0].text.includes('WorkerOne') &&
        mcpServer.requests.at(-1)?.body.method === 'fleet.list' &&
        cDel.result.isError === true &&
        cWorker.result.isError === true
    )

    console.log('\nAll rust-phase1 cross-language verification checks passed.')
  } finally {
    if (agentServer) await agentServer.close()
    if (mcpServer) await mcpServer.close()
    rmSync(tempDir, { recursive: true, force: true })
  }
}

main().catch((err) => {
  console.error(err)
  process.exitCode = 1
})
