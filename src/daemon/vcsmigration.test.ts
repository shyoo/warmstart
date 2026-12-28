import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { afterAll, beforeAll, describe, expect, it } from 'vitest'
import { loadAdapters } from './adapters/index.js'
import { closeDb, db, MIGRATION_COUNT, openDb, versionBefore } from './db.js'
import { setEventSink } from './events.js'
import { addProject, reloadProject } from './projects.js'
import { claim, release, trunkResourceId, upsertResource, workspacePoolId } from './resources.js'
import { git, makeProject, makeTask, openTestDb, seedSession, seedWorker } from './testkit.js'
import { _resetJjDriverCachesForTest, ensureGitInfoExcludes, JJ_MAX_ROOT_LENGTH } from './vcs/jj.js'
import { formatMigrationError, listVcsMigrations, migrateProjectVcs } from './vcsmigration.js'
import { which } from './which.js'
import { ensurePool } from './worktrees.js'
import { cleanupDir, probeJjHost, runJjSync, snapshotTreeBytes } from './vcsmigration.test-helpers.js'

const jjHost = probeJjHost()

describe('VCS migration schema & preconditions', () => {
  let dbDir: string
  let dbPath: string
  let workDir: string

  beforeAll(() => {
    dbDir = openTestDb('vcsmig-pre-')
    dbPath = join(dbDir, 'test.db')
    loadAdapters()
    workDir = realpathSync.native(mkdtempSync(join(tmpdir(), 'vm-')))
  })

  afterAll(() => {
    setEventSink(() => {})
    closeDb()
    cleanupDir(dbDir)
    cleanupDir(workDir)
  })

  it('applies Migration 96 idempotently on replay', () => {
    const version = (db().prepare('pragma user_version').get() as { user_version: number }).user_version
    expect(version).toBe(MIGRATION_COUNT)

    const before96 = versionBefore('create table if not exists vcs_migrations')
    db().exec(`pragma user_version = ${before96}`)
    closeDb()
    openDb(dbPath)
    closeDb()
    openDb(dbPath)

    const replayedVersion = (db().prepare('pragma user_version').get() as { user_version: number }).user_version
    expect(replayedVersion).toBe(MIGRATION_COUNT)

    const table = db()
      .prepare("select name from sqlite_master where type = 'table' and name = 'vcs_migrations'")
      .get() as { name: string } | undefined
    const index = db()
      .prepare("select name from sqlite_master where type = 'index' and name = 'vcs_migrations_project'")
      .get() as { name: string } | undefined
    expect(table?.name).toBe('vcs_migrations')
    expect(index?.name).toBe('vcs_migrations_project')
  })

  it('refuses non-VCS projects, same-VCS target, and oversized roots', async () => {
    const nonGitRoot = join(workDir, 'non-vcs')
    mkdirSync(nonGitRoot, { recursive: true })
    writeFileSync(join(nonGitRoot, 'note.txt'), 'plain folder\n')
    const nonGit = addProject({ root: nonGitRoot })

    await expect(migrateProjectVcs(nonGit.id, 'jj')).rejects.toThrow(/cannot migrate VCS/)

    const pGit = makeProject({ dir: workDir, name: 'same-vcs', config: { vcs: 'git' } })
    await expect(migrateProjectVcs(pGit.id, 'git')).rejects.toThrow(/already configured/)

    const longParent = join(workDir, 'x'.repeat(Math.max(10, JJ_MAX_ROOT_LENGTH - workDir.length + 4)))
    mkdirSync(longParent, { recursive: true })
    const pLong = makeProject({ dir: longParent, name: 'longroot', config: { vcs: 'git' } })
    await expect(migrateProjectVcs(pLong.id, 'jj')).rejects.toThrow(/106/)
  })

  it('refuses migration when active tasks, resource claims, live sessions, or dirty files exist', async () => {
    const project = makeProject({
      dir: workDir,
      name: 'precheck',
      config: { vcs: 'git', workspaces: { poolSize: 1 } }
    })
    const pool = await ensurePool(project)
    expect(pool.length).toBe(1)
    const ws1 = pool[0]!

    // Active task
    const task = makeTask({ projectId: project.id, title: 'Active task' })
    db().prepare("update tasks set status = 'running' where id = ?").run(task.id)
    await expect(migrateProjectVcs(project.id, 'jj')).rejects.toThrow(/active or held/i)
    db().prepare("update tasks set status = 'completed' where id = ?").run(task.id)

    // Open pool claim (holder listed in refusal)
    const poolClaim = claim(workspacePoolId(project.id), 'holder-1')
    expect(poolClaim).not.toBeNull()
    await expect(migrateProjectVcs(project.id, 'jj')).rejects.toThrow(/open workspace claims.*holder-1/i)
    release(poolClaim!.id)

    // Open trunk claim (task holder resolved to t<seq>)
    upsertResource({
      id: trunkResourceId(project.id),
      projectId: project.id,
      kind: 'exclusive',
      label: `${project.name} trunk`
    })
    const trunkClaim = claim(trunkResourceId(project.id), task.id)
    expect(trunkClaim).not.toBeNull()
    await expect(migrateProjectVcs(project.id, 'jj')).rejects.toThrow(
      new RegExp(`open workspace claims.*t${task.seq}`, 'i')
    )
    release(trunkClaim!.id)

    // Live session attached to workspace
    const worker = seedWorker({ adapterId: 'claude-code', label: 'worker-mig' })
    const session = seedSession({ workerId: worker.id, adapterId: 'claude-code', cwd: ws1, state: 'live' })
    await expect(migrateProjectVcs(project.id, 'jj')).rejects.toThrow(/live session/i)
    db().prepare("update sessions set state = 'closed' where id = ?").run(session.id)

    // Dirty trunk
    writeFileSync(join(project.root, 'dirty.txt'), 'uncommitted\n')
    await expect(migrateProjectVcs(project.id, 'jj')).rejects.toThrow(/uncommitted or untracked/i)
    rmSync(join(project.root, 'dirty.txt'))

    // Dirty pool workspace
    writeFileSync(join(ws1, 'ws-dirty.txt'), 'uncommitted\n')
    await expect(migrateProjectVcs(project.id, 'jj')).rejects.toThrow(/uncommitted or untracked/i)
    rmSync(join(ws1, 'ws-dirty.txt'))

    // Missing jj on PATH (keep git dir on PATH so git cleanliness checks run first and reach the jj gate)
    const prevPath = process.env.PATH
    const gitBin = which('git')
    _resetJjDriverCachesForTest()
    process.env.PATH = gitBin ? dirname(gitBin) : ''
    try {
      await expect(migrateProjectVcs(project.id, 'jj')).rejects.toThrow(/jj is not installed/i)
    } finally {
      process.env.PATH = prevPath
      _resetJjDriverCachesForTest()
    }
  })

  it('normalizes and deduplicates .git/info/exclude entries and formats actionable migration errors (t1699)', () => {
    const project = makeProject({ dir: workDir, name: 'excl-unit', config: { vcs: 'git' } })
    const gitDir = join(project.root, '.git')
    expect(ensureGitInfoExcludes(gitDir, ['.agent/', '.agents\\', './.codex/', '.agent'])).toEqual([
      '/.agent',
      '/.agents',
      '/.codex'
    ])
    expect(ensureGitInfoExcludes(gitDir, ['.agent', '/.agents', '.codex/'])).toEqual([])
    const content = readFileSync(join(gitDir, 'info', 'exclude'), 'utf8')
    expect(content).toContain('/.agent\n')
    expect(content).toContain('/.agents\n')
    expect(content).toContain('/.codex\n')

    const snapErr = formatMigrationError(
      'Internal error: Failed to snapshot the working copy Caused by: 1: Failed to read file C:\\Dev\\warmstart\\.agent: Access is denied. (os error 5)',
      'jj'
    )
    expect(snapErr).toContain("could not read 'C:\\Dev\\warmstart\\.agent'")
    expect(snapErr).toContain('.git/info/exclude')
    expect(snapErr).toContain("'/.agent'")
    expect(snapErr).toContain('without a trailing slash')

    expect(formatMigrationError('Unable to create .git/index.lock: file exists', 'jj')).toContain(
      'repository lock'
    )
  })
})

describe.skipIf(!jjHost.available)(`VCS colocated migration integration (${jjHost.reason})`, () => {
  let dbDir: string
  let shortDir: string

  beforeAll(() => {
    dbDir = openTestDb('vcsmig-int-')
    shortDir = realpathSync.native(mkdtempSync(join(tmpdir(), 'vm-')))
    if (shortDir.length > 88) {
      throw new Error(`Temp directory too long for jj 0.46 106-char limit fixture: ${shortDir}`)
    }
  })

  afterAll(() => {
    setEventSink(() => {})
    closeDb()
    cleanupDir(dbDir)
    cleanupDir(shortDir)
  })

  it('aborts and rolls back git -> jj on bookmark mismatch leaving .git byte-identical', async () => {
    const project = makeProject({
      dir: shortDir,
      name: 'rb',
      config: { vcs: 'git', workspaces: { poolSize: 1 } }
    })
    git(project.root, 'checkout', '-b', 'feature/rb')
    writeFileSync(join(project.root, 'rb.txt'), 'branch commit\n')
    git(project.root, 'add', 'rb.txt')
    git(project.root, 'commit', '-m', 'branch commit')
    git(project.root, 'checkout', 'main')

    const pool = await ensurePool(project)
    expect(pool.length).toBe(1)

    const gitBefore = snapshotTreeBytes(join(project.root, '.git'))

    let verifyHookRan = false
    await expect(
      migrateProjectVcs(project.id, 'jj', {
        _beforeVerifyForTest: (root) => {
          verifyHookRan = true
          runJjSync(root, '--ignore-working-copy', '-R', root, 'bookmark', 'delete', 'feature/rb')
        }
      })
    ).rejects.toThrow(/rolled back cleanly/i)
    expect(verifyHookRan).toBe(true)

    expect(existsSync(join(project.root, '.jj'))).toBe(false)
    expect(existsSync(join(pool[0]!, '.git'))).toBe(true)

    const gitAfter = snapshotTreeBytes(join(project.root, '.git'))
    expect([...gitAfter.keys()]).toEqual([...gitBefore.keys()])
    for (const [rel, bytesBefore] of gitBefore.entries()) {
      expect(gitAfter.get(rel)?.equals(bytesBefore)).toBe(true)
    }

    const reloaded = reloadProject(project.id)
    expect(reloaded.vcs).toBe('git')

    const history = listVcsMigrations(project.id)
    expect(history[0]?.status).toBe('rolled_back')
    expect(history[0]?.fromVcs).toBe('git')
    expect(history[0]?.toVcs).toBe('jj')
    expect(history[0]?.detail?.jjVersion).toEqual(expect.stringMatching(/^\d+\.\d+\.\d+$/))
    expect((history[0]?.detail?.branchSnapshot as Record<string, string>)['feature/rb']).toBe(
      git(project.root, 'rev-parse', 'refs/heads/feature/rb')
    )
  }, 60_000)

})
