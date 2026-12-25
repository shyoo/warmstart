import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, beforeAll, describe, expect, it } from 'vitest'
import type { Worker } from '@shared/protocol.js'

let dir: string
let db: typeof import('./db.js')
let workers: typeof import('./workers.js')
let tasks: typeof import('./tasks.js')
let api: typeof import('./api.js')

let claude: Worker

beforeAll(async () => {
  dir = mkdtempSync(join(tmpdir(), 'agentyard-draft-'))
  process.env.WARMSTART_DATA_DIR = dir
  db = await import('./db.js')
  workers = await import('./workers.js')
  tasks = await import('./tasks.js')
  api = await import('./api.js')
  db.openDb(join(dir, 'draft.db'))
  claude = workers.createWorker({ adapterId: 'claude-code', label: 'claude-1', enabled: false })
})

afterAll(() => {
  db.closeDb()
  try {
    rmSync(dir, { recursive: true, force: true })
  } catch {
    // Windows file locks
  }
})

describe('task creation, editing, and migration 101 (t1608)', () => {
  it('creates a task in ready status by default', () => {
    const task = tasks.createTask({
      title: 'Initial task title',
      prompt: 'Initial task prompt',
      priority: 'P2'
    })
    expect(task.status).toBe('ready')
    expect(task.title).toBe('Initial task title')
    const msgs = tasks.messagesFor(task.id)
    expect(msgs.length).toBe(1)
    expect(msgs[0]?.text).toBe('Initial task prompt')
  })

  it('updates title and prompt of a held task', () => {
    const task = tasks.createTask({
      title: 'Task to edit',
      prompt: 'Original prompt text',
      status: 'paused_user'
    })
    const updated = tasks.updateTask(task.id, {
      title: 'Updated task title',
      prompt: 'Updated prompt text'
    })
    expect(updated.title).toBe('Updated task title')
    expect(updated.status).toBe('paused_user')
    const msgs = tasks.messagesFor(task.id)
    expect(msgs.length).toBe(1)
    expect(msgs[0]?.text).toBe('Updated prompt text')
  })

  it('pins worker and then reassigns to auto / scheduler choice', () => {
    const apiHandlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const task = tasks.createTask({
      title: 'Worker pin test',
      status: 'paused_user'
    })

    // Pin worker via task.setWorker
    const pinned = apiHandlers['task.setWorker']({ id: task.id, workerId: claude.id }) as typeof task
    expect(pinned.constraints.workerId).toBe(claude.id)
    expect(pinned.constraints.adapterId).toBe('claude-code')

    // Reassign worker to auto / scheduler choice
    const unpinned = apiHandlers['task.setWorker']({ id: task.id, workerId: null }) as typeof task
    expect(unpinned.constraints.workerId).toBeUndefined()
    expect(unpinned.constraints.adapterId).toBeUndefined()
  })

  it('updates priority via task.setPriority', () => {
    const apiHandlers = api.buildApi({ version: '1.0.0', startedAt: Date.now(), port: 8080 })
    const task = tasks.createTask({
      title: 'Priority test',
      status: 'paused_user',
      priority: 'P3'
    })
    expect(task.priority).toBe('P3')

    const updated = apiHandlers['task.setPriority']({ id: task.id, priority: 'P0' }) as typeof task
    expect(updated.priority).toBe('P0')
  })

  it('migrates legacy draft tasks and cancel_json.restingState via migration 101 and survives replay', () => {
    const dbPath = join(dir, 'migration-101.db')
    const oldConn = db.openDb(dbPath)
    const now = Date.now()
    oldConn
      .prepare(
        `insert into tasks (id, seq, project_id, title, kind, status, priority, created_by_json,
                            lineage_depth, mandate_json, budget_json, requires_json, constraints_json,
                            verification, finish_policy, session_sharing, completion_mode, auto_compact,
                            preemptible, cancel_json, hold_reason, created_at, updated_at)
         values (?, 1, null, 'Legacy draft', 'work', 'draft', 'P2', '{"kind":"human"}',
                 0, '{}', '{"grantedTokens":0,"spentTokens":0}', '[]', '{}',
                 'auto', 'inherit', 'inherit', 'inherit', 'inherit',
                 1, '{"requestedBy":"human","requestedAt":1,"reason":"old","restingState":"draft"}', null, ?, ?)`
      )
      .run('legacy-draft-1', now, now)
    oldConn
      .prepare(
        `insert into tasks (id, seq, project_id, title, kind, status, priority, created_by_json,
                            lineage_depth, mandate_json, budget_json, requires_json, constraints_json,
                            verification, finish_policy, session_sharing, completion_mode, auto_compact,
                            preemptible, cancel_json, hold_reason, created_at, updated_at)
         values (?, 2, null, 'Legacy draft with reason', 'work', 'draft', 'P2', '{"kind":"human"}',
                 0, '{}', '{"grantedTokens":0,"spentTokens":0}', '[]', '{}',
                 'auto', 'inherit', 'inherit', 'inherit', 'inherit',
                 1, null, 'custom hold', ?, ?)`
      )
      .run('legacy-draft-2', now, now)
    const v = db.versionBefore('Draft status was removed — resume to queue this task')
    oldConn.exec(`pragma user_version = ${v}`)
    db.closeDb()

    // First run migrates both rows and rewrites cancel_json.
    db.openDb(dbPath)
    const t1 = tasks.requireTask('legacy-draft-1')
    expect(t1.status).toBe('paused_user')
    expect(t1.holdReason).toBe('Draft status was removed — resume to queue this task')
    expect(t1.cancel?.restingState).toBe('paused_user')
    const t2 = tasks.requireTask('legacy-draft-2')
    expect(t2.status).toBe('paused_user')
    expect(t2.holdReason).toBe('custom hold')

    // Replay is idempotent.
    db.db().exec(`pragma user_version = ${v}`)
    db.closeDb()
    db.openDb(dbPath)
    expect(tasks.requireTask('legacy-draft-1').status).toBe('paused_user')
    expect(tasks.requireTask('legacy-draft-1').cancel?.restingState).toBe('paused_user')
    expect(tasks.requireTask('legacy-draft-2').holdReason).toBe('custom hold')

    // Reopen the suite's main DB for any later tests.
    db.closeDb()
    db.openDb(join(dir, 'draft.db'))
  })
})
