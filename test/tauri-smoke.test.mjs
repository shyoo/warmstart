import { spawn } from 'node:child_process'
import { existsSync, mkdtempSync, readFileSync, rmSync, statSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import {
  PROBE_ARGV,
  PROBE_ID,
  REPO,
  check,
  killTree,
  section,
  skip,
  startDeadline,
  summary,
  wait,
  writeProbeAdapter
} from './lib/harness.mjs'

const requireBin = process.argv.includes('--require-bin')
const EXT = process.platform === 'win32' ? '.exe' : ''
const BIN_NAME = `warmstart-tauri${EXT}`
const targetDir = join(REPO, 'src-tauri', 'target')
const bundleDir = join(targetDir, 'release', 'bundle', 'macos', 'Warmstart.app', 'Contents', 'MacOS')
const profiles = process.argv.includes('--release') ? ['release'] : ['release', 'debug']
const CANDIDATE_BINS = process.argv.includes('--app')
  ? ['warmstart-tauri', 'Warmstart'].map((name) => join(bundleDir, name))
  : profiles.map((profile) => join(targetDir, profile, BIN_NAME))
const existingBins = CANDIDATE_BINS.filter((p) => existsSync(p))
  .map((p) => ({ path: p, mtimeMs: statSync(p).mtimeMs }))
  .sort((a, b) => b.mtimeMs - a.mtimeMs)
const BIN = existingBins[0]?.path ?? null

if (!BIN) {
  section('tauri smoke')
  if (requireBin) {
    check('warmstart-tauri binary exists', false, 'run npm run pack or npm run pack:tauri first')
    process.exit(1)
  }
  skip('warmstart-tauri binary exists', 'run npm run pack or npm run pack:tauri first')
  process.exit(summary('tauri-smoke') === 0 ? 0 : 1)
}

const dataDir = mkdtempSync(join(tmpdir(), 'warmstart-tauri-smoke-'))
let app = null
let endpoint = null

async function shutdown() {
  if (!endpoint) {
    try {
      endpoint = JSON.parse(readFileSync(join(dataDir, 'orchestratord.json'), 'utf8'))
    } catch {
      return
    }
  }
  await rpc('daemon.shutdown', {}, 3_000)
  const stopBy = Date.now() + 3_000
  while (Date.now() < stopBy && existsSync(join(dataDir, 'orchestratord.json'))) {
    await wait(100)
  }
  check('the sidecar shuts down and removes its endpoint', !existsSync(join(dataDir, 'orchestratord.json')))
}

async function rpc(method, params, timeout = 5_000) {
  const res = await fetch(`http://127.0.0.1:${endpoint.port}/rpc`, {
    method: 'POST',
    headers: {
      'content-type': 'application/json',
      authorization: `Bearer ${endpoint.token}`
    },
    body: JSON.stringify({ id: 1, method, params }),
    signal: AbortSignal.timeout(timeout)
  })
  const body = await res.json()
  if (!body.ok) throw new Error(`${method}: ${body.error?.message ?? res.status}`)
  return body.result
}

async function stopApp() {
  try {
    await shutdown()
  } catch (error) {
    check('the sidecar accepts a graceful shutdown', false, String(error))
  } finally {
    if (app?.exitCode === null && app.signalCode === null) killTree(app.pid, BIN)
  }
}

const budget = startDeadline(120_000, 'tauri-smoke', stopApp)

try {
  section('tauri headless smoke')
  writeProbeAdapter(dataDir)

  const env = {
    ...process.env,
    WARMSTART_DATA_DIR: dataDir,
    WARMSTART_HEADLESS: '1',
    WEBVIEW2_USER_DATA_FOLDER: join(dataDir, 'ebwebview')
  }
  const appOutput = []
  app = spawn(BIN, [], {
    env,
    stdio: ['ignore', 'pipe', 'pipe'],
    windowsHide: true,
    detached: process.platform !== 'win32'
  })
  app.stdout.on('data', (d) => appOutput.push(String(d)))
  app.stderr.on('data', (d) => appOutput.push(String(d)))
  app.on('error', (err) => appOutput.push(`spawn failed: ${err.message}\n`))

  const endpointFile = join(dataDir, 'orchestratord.json')
  const deadline = Date.now() + 30_000
  while (Date.now() < deadline && !existsSync(endpointFile)) {
    if (app.exitCode !== null) break
    await wait(250)
  }

  const launched = existsSync(endpointFile)
  check(
    'warmstart-tauri starts co-bundled warmstart-daemon sidecar',
    launched,
    launched
      ? BIN
      : `exited ${app.exitCode}; output: ${appOutput.join('').trim().slice(-1000) || '(nothing)'}`
  )

  if (launched) {
    endpoint = JSON.parse(readFileSync(endpointFile, 'utf8'))
    const healthRes = await fetch(`http://127.0.0.1:${endpoint.port}/health`, {
      headers: { authorization: `Bearer ${endpoint.token}` },
      signal: AbortSignal.timeout(5_000)
    })
    const health = await healthRes.json()
    check('GET /health returns ok: true', health.ok === true, `v${health.version ?? '?'}`)

    const models = await rpc('costmodel.list')
    check(
      'costmodel.list returns bundled cost models',
      Array.isArray(models) && models.length >= 4,
      (models ?? []).map((m) => m.id).join(', ')
    )

    const adapters = await rpc('adapter.list')
    const ids = (adapters ?? []).map((a) => a.id)
    const expectedBuiltins = [
      'claude-code',
      'antigravity-cli',
      'openai-compatible',
      'local-llm',
      'muse-code'
    ]
    check(
      'adapter.list includes all built-in adapters',
      expectedBuiltins.every((id) => ids.includes(id)),
      ids.join(', ')
    )

    const doctor = await rpc('doctor.run')
    check(
      'doctor.run points at isolated temp WARMSTART_DATA_DIR',
      typeof doctor.daemon?.dbPath === 'string' && doctor.daemon.dbPath.startsWith(dataDir),
      doctor.daemon?.dbPath ?? '(missing)'
    )

    const worker = await rpc('worker.create', { adapterId: PROBE_ID, label: 'Pack smoke', enabled: false })
    const session = await rpc('session.spawn', {
      workerId: worker.id, cwd: dataDir, transport: 'pty', purpose: 'login', argv: PROBE_ARGV,
      cols: 80, rows: 24
    })
    check('a bundled sidecar starts a PTY', session.pid > 0, `pid=${session.pid}`)
    let output = ''
    const outputBy = Date.now() + 10_000
    while (Date.now() < outputBy) {
      const backscroll = await rpc('session.backscroll', { id: session.id })
      output = backscroll.data ?? ''
      if (output.includes('agentyard-pty-probe')) break
      await wait(100)
    }
    check('the PTY returns the probe output', output.includes('agentyard-pty-probe'))
  }
} catch (err) {
  check('tauri smoke suite ran to completion', false, err instanceof Error ? err.stack : String(err))
} finally {
  await stopApp()
  await wait(500)
  try {
    rmSync(dataDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 300 })
  } catch {
    // Ignore transient lock during teardown.
  }
}

budget.clear()
process.exit(summary('tauri-smoke') === 0 ? 0 : 1)
