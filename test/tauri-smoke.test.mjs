import { spawn } from 'node:child_process'
import { existsSync, mkdtempSync, readFileSync, rmSync, statSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import {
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
const CANDIDATE_BINS = [
  join(REPO, 'src-tauri', 'target', 'release', BIN_NAME),
  join(REPO, 'src-tauri', 'target', 'debug', BIN_NAME),
  ...(process.platform === 'darwin'
    ? [
        join(REPO, 'src-tauri', 'target', 'release', 'bundle', 'macos', 'Warmstart.app', 'Contents', 'MacOS', 'warmstart-tauri'),
        join(REPO, 'src-tauri', 'target', 'release', 'bundle', 'macos', 'Warmstart.app', 'Contents', 'MacOS', 'Warmstart')
      ]
    : [])
]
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

const budget = startDeadline(120_000, 'tauri-smoke', () => {
  killTree(app?.pid, 'warmstart-tauri')
  try {
    const ep = endpoint ?? JSON.parse(readFileSync(join(dataDir, 'orchestratord.json'), 'utf8'))
    killTree(ep?.pid, 'warmstart-daemon')
  } catch {
    // Endpoint file absent or daemon already exited.
  }
})

try {
  section('tauri headless smoke')
  writeProbeAdapter(dataDir)

  const env = {
    ...process.env,
    WARMSTART_DATA_DIR: dataDir,
    WARMSTART_HEADLESS: '1',
    WEBVIEW2_USER_DATA_FOLDER: join(dataDir, 'ebwebview')
  }
  delete env.ELECTRON_RUN_AS_NODE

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

    const rpc = async (method, params) => {
      const r = await fetch(`http://127.0.0.1:${endpoint.port}/rpc`, {
        method: 'POST',
        headers: {
          'content-type': 'application/json',
          authorization: `Bearer ${endpoint.token}`
        },
        body: JSON.stringify({ id: 1, method, params }),
        signal: AbortSignal.timeout(10_000)
      })
      return r.json()
    }

    const models = await rpc('costmodel.list')
    check(
      'costmodel.list returns bundled cost models',
      Array.isArray(models.result) && models.result.length >= 4,
      (models.result ?? []).map((m) => m.id).join(', ')
    )

    const adapters = await rpc('adapter.list')
    const ids = (adapters.result ?? []).map((a) => a.id)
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
      typeof doctor.result?.daemon?.dbPath === 'string' &&
        doctor.result.daemon.dbPath.startsWith(dataDir),
      doctor.result?.daemon?.dbPath ?? '(missing)'
    )
  }
} catch (err) {
  check('tauri smoke suite ran to completion', false, err instanceof Error ? err.stack : String(err))
} finally {
  if (endpoint) {
    await fetch(`http://127.0.0.1:${endpoint.port}/rpc`, {
      method: 'POST',
      signal: AbortSignal.timeout(3_000),
      headers: {
        authorization: `Bearer ${endpoint.token}`,
        'content-type': 'application/json'
      },
      body: JSON.stringify({ id: 1, method: 'daemon.shutdown' })
    }).catch(() => {})
    const stopBy = Date.now() + 3_000
    while (Date.now() < stopBy) {
      try {
        process.kill(endpoint.pid, 0)
        await wait(150)
      } catch {
        break
      }
    }
    try {
      process.kill(endpoint.pid, 0)
      killTree(endpoint.pid, 'warmstart-daemon')
    } catch {
      // Daemon exited cleanly after daemon.shutdown.
    }
  }
  killTree(app?.pid, 'warmstart-tauri')
  await wait(500)
  try {
    rmSync(dataDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 300 })
  } catch {
    // Ignore transient lock during teardown.
  }
}

budget.clear()
process.exit(summary('tauri-smoke') === 0 ? 0 : 1)
