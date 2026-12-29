import { DatabaseSync } from 'node:sqlite'
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { execFileSync } from 'node:child_process'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import {
  Daemon,
  check,
  section,
  startDeadline,
  summary
} from './lib/harness.mjs'

/**
 * Lightweight Rust daemon performance & responsiveness suite (replaces deleted `test/performance.test.mjs`).
 *
 * Seeds 500 historical tasks + 5,000 quota samples directly into the isolated SQLite DB, then
 * fires concurrent bursts of `task.page`, `fleet.list`, `routing.decisions`, `project.flow`,
 * and `/health` calls to prove:
 * - Tokio runtime stays responsive under concurrent load (`/health` p95 <= 200 ms).
 * - `task.page` pagination remains fast (`p95 <= 500 ms`, `max <= 1500 ms`).
 * - Pricing cache is reused across read bursts (`pricing rebuild` count stays bounded).
 */

function percentile(values, p) {
  if (values.length === 0) return 0
  const sorted = [...values].sort((a, b) => a - b)
  const idx = Math.max(0, Math.ceil((sorted.length * p) / 100) - 1)
  return sorted[idx]
}

function createTempRepo(root) {
  mkdirSync(root, { recursive: true })
  const env = { ...process.env }
  delete env.GIT_DIR
  delete env.GIT_WORK_TREE
  execFileSync('git', ['init', '-b', 'main'], { cwd: root, env, stdio: 'ignore' })
  execFileSync('git', ['config', 'user.email', 'perf@warmstart.test'], { cwd: root, env, stdio: 'ignore' })
  execFileSync('git', ['config', 'user.name', 'Perf Fixture'], { cwd: root, env, stdio: 'ignore' })
  writeFileSync(join(root, 'README.md'), '# Perf repo\n')
  execFileSync('git', ['add', 'README.md'], { cwd: root, env, stdio: 'ignore' })
  execFileSync('git', ['commit', '-m', 'init'], { cwd: root, env, stdio: 'ignore' })
}

const daemon = new Daemon()
const tempRepo = mkdtempSync(join(tmpdir(), 'warmstart-perf-repo-'))
const budget = startDeadline(120_000, 'rust-performance', () => daemon.cleanup())

try {
  section('seed 500 tasks & 5,000 quota samples')
  createTempRepo(tempRepo)
  await daemon.start()

  const proj = await daemon.rpc('project.add', { root: tempRepo, name: 'perf-proj' })
  const worker = await daemon.rpc('worker.create', {
    adapterId: 'claude-code',
    label: 'Perf Claude',
    enabled: false
  })

  const dbPath = join(daemon.dataDir, 'orchestrator.db')
  const altDbPath = join(daemon.dataDir, 'warmstart.db')
  const resolvedDbPath = existsSync(dbPath) ? dbPath : altDbPath
  check('located daemon SQLite DB for fixture seeding', existsSync(resolvedDbPath), resolvedDbPath)

  const db = new DatabaseSync(resolvedDbPath)
  db.exec('PRAGMA busy_timeout = 5000;')
  const now = Date.now()
  const seedStart = performance.now()
  db.exec('BEGIN;')
  try {
    const insTask = db.prepare(`
      INSERT INTO tasks
        (id, seq, project_id, title, status, priority, kind, created_by_json,
         mandate_json, budget_json, created_at, updated_at)
      VALUES (?, ?, ?, ?, 'completed', 'P2', 'work', '{"kind":"human"}',
              '{"allowed":["read"]}', '{}', ?, ?)
    `)
    for (let i = 1; i <= 500; i++) {
      insTask.run(
        `perf-task-${i}`,
        i + 100,
        proj.id,
        `Historical benchmark task ${i}`,
        now - i * 1000,
        now - i * 500
      )
    }

    const insQuota = db.prepare(`
      INSERT INTO quota_samples
        (worker_id, window_id, label, percent, resets_at, source, sampled_at)
      VALUES (?, '5h', '5h', ?, ?, 'cli', ?)
    `)
    for (let i = 1; i <= 5000; i++) {
      insQuota.run(worker.id, (i % 90) + 1, now + 3_600_000, now - i * 1000)
    }
    db.exec('COMMIT;')
  } catch (err) {
    db.exec('ROLLBACK;')
    throw err
  } finally {
    db.close()
  }
  const seedMs = Math.round(performance.now() - seedStart)
  check('seeded 500 tasks and 5,000 quota samples quickly', seedMs < 10_000, `seedMs=${seedMs}`)

  section('measure concurrent RPC latency & pricing cache behavior')
  const diagBefore = await daemon.rpc('diagnostics.performance')
  const rebuildsBefore = (diagBefore?.rows ?? [])
    .find((r) => r.label === 'pricing rebuild')?.samples ?? 0

  const pageLatencies = []
  const healthLatencies = []

  const runBurst = async (round) => {
    const t0 = performance.now()
    const [pageRes, , , , healthRes] = await Promise.all([
      daemon.rpc('task.page', { limit: 50, offset: (round % 5) * 50 }),
      daemon.rpc('fleet.list'),
      daemon.rpc('routing.decisions', { limit: 10, offset: 0 }),
      daemon.rpc('project.flow', { projectId: proj.id }),
      (async () => {
        const hs = performance.now()
        const r = await fetch(`http://127.0.0.1:${daemon.endpoint.port}/health`, {
          headers: { authorization: `Bearer ${daemon.endpoint.token}` },
          signal: AbortSignal.timeout(5_000)
        })
        healthLatencies.push(performance.now() - hs)
        return r.status
      })()
    ])
    pageLatencies.push(performance.now() - t0)
    if (!Array.isArray(pageRes?.tasks) || pageRes.tasks.length === 0) {
      throw new Error(`task.page returned empty page on round ${round}`)
    }
    if (healthRes !== 200) {
      throw new Error(`/health returned HTTP ${healthRes}`)
    }
  }

  for (let i = 0; i < 12; i++) {
    await runBurst(i)
  }

  const diagAfter = await daemon.rpc('diagnostics.performance')
  const rebuildsAfter = (diagAfter?.rows ?? [])
    .find((r) => r.label === 'pricing rebuild')?.samples ?? 0
  const rebuildDelta = rebuildsAfter - rebuildsBefore

  const pageP95 = Math.round(percentile(pageLatencies, 95))
  const pageMax = Math.round(Math.max(...pageLatencies))
  const healthP95 = Math.round(percentile(healthLatencies, 95))

  check('concurrent task.page burst p95 <= 500ms and max <= 1500ms', pageP95 <= 500 && pageMax <= 1500, `p95=${pageP95}ms max=${pageMax}ms`)
  check('/health p95 <= 200ms under concurrent load', healthP95 <= 200, `p95=${healthP95}ms`)
  check('pricing rebuild cache stayed bounded across 12 read bursts', rebuildDelta <= 2, `rebuilds=${rebuildDelta}`)

  section('graceful shutdown')
  await daemon.shutdown()
  check(
    'daemon.shutdown clears orchestratord.json cleanly',
    daemon.child === null && !existsSync(join(daemon.dataDir, 'orchestratord.json'))
  )
} finally {
  budget.clear()
  await daemon.cleanup()
  if (existsSync(tempRepo)) {
    rmSync(tempRepo, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
  }
}

if (summary('rust-performance') > 0) process.exit(1)
