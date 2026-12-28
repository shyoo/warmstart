import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, describe, expect, it } from 'vitest'
import { closeDb, openDb } from './db.js'
import { allAvailability, claim, release, upsertResource } from './resources.js'
import { createTask, listTasks, setStatus } from './tasks.js'

describe('t1717 Node daemon parity', () => {
  let dir = ''

  afterEach(() => {
    closeDb()
    if (dir) {
      rmSync(dir, { recursive: true, force: true })
      dir = ''
    }
  })

  it('bounds closed tasks in listTasks via completedLimit while keeping open and failed tasks', () => {
    dir = mkdtempSync(join(tmpdir(), 'warmstart-t1717-tasks-'))
    openDb(join(dir, 'warmstart.db'))

    const open = createTask({ title: 'Open' })
    setStatus(open.id, 'running')
    const failed = createTask({ title: 'Failed' })
    setStatus(failed.id, 'failed')
    const done1 = createTask({ title: 'Done 1' })
    setStatus(done1.id, 'completed')
    const done2 = createTask({ title: 'Done 2' })
    setStatus(done2.id, 'cancelled')
    const done3 = createTask({ title: 'Done 3' })
    setStatus(done3.id, 'completed')

    expect(listTasks()).toHaveLength(5)
    expect(listTasks({ completedLimit: 0 }).map((t) => t.title)).toEqual(['Open', 'Failed'])
    const limited = listTasks({ completedLimit: 2 }).map((t) => t.title)
    expect(limited).toContain('Open')
    expect(limited).toContain('Failed')
    expect(limited).toHaveLength(4)
  })

  it('filters dead session:* resources from allAvailability while keeping active ones', () => {
    dir = mkdtempSync(join(tmpdir(), 'warmstart-t1717-res-'))
    openDb(join(dir, 'warmstart.db'))

    upsertResource({ id: 'workspace:p1', kind: 'exclusive', label: 'ws', capacity: 1 })
    upsertResource({ id: 'session:dead', kind: 'counted', label: 'dead', capacity: 1 })
    upsertResource({ id: 'session:live', kind: 'counted', label: 'live', capacity: 1 })

    const deadClaim = claim('session:dead', 'h1')
    expect(deadClaim).not.toBeNull()
    release(deadClaim!.id)
    expect(claim('session:live', 'h2')).not.toBeNull()

    const ids = allAvailability().map((a) => a.resource.id)
    expect(ids).toContain('workspace:p1')
    expect(ids).toContain('session:live')
    expect(ids).not.toContain('session:dead')
  })
})
