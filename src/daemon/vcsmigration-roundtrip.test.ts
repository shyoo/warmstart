import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, beforeAll, describe, expect, it } from 'vitest'
import type { DaemonEvent } from '@shared/protocol.js'
import { closeDb } from './db.js'
import { setEventSink } from './events.js'
import { reloadProject } from './projects.js'
import { getResource, workspacePoolId } from './resources.js'
import { git, makeProject, openTestDb } from './testkit.js'
import { gitDriver } from './vcs/git.js'
import { jjDriver } from './vcs/jj.js'
import { listVcsMigrations, migrateProjectVcs } from './vcsmigration.js'
import { ensurePool } from './worktrees.js'
import { cleanupDir, probeJjHost, runJjSync } from './vcsmigration.test-helpers.js'

const jjHost = probeJjHost()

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


  it('migrates git -> jj, preserves jj across reloadProject, and migrates back jj -> git (keep .jj & remove .jj)', async () => {
    const events: DaemonEvent[] = []
    setEventSink((ev) => events.push(ev))

    // Configure local bare origin with main so trunk() configures cleanly against main@origin.
    const originDir = join(shortDir, 'orig.git')
    mkdirSync(originDir, { recursive: true })
    git(originDir, 'init', '--bare', '--initial-branch=main')

    const project = makeProject({
      dir: shortDir,
      name: 'rt',
      config: { vcs: 'git', workspaces: { poolSize: 2 } }
    })
    git(project.root, 'remote', 'add', 'origin', originDir)
    git(project.root, 'push', '-u', 'origin', 'main')
    git(project.root, 'checkout', '-b', 'feature/one')
    writeFileSync(join(project.root, 'feat.txt'), 'feat\n')
    git(project.root, 'add', 'feat.txt')
    git(project.root, 'commit', '-m', 'feature commit')
    git(project.root, 'checkout', 'main')

    const expectedMainSha = git(project.root, 'rev-parse', 'refs/heads/main')
    const expectedFeatSha = git(project.root, 'rev-parse', 'refs/heads/feature/one')

    const gitPool = await ensurePool(project)
    expect(gitPool.length).toBe(2)

    // 1. Forward migration: git -> jj
    events.length = 0
    const forward = await migrateProjectVcs(project.id, 'jj')
    expect(forward.project.vcs).toBe('jj')
    expect(forward.rebuiltWorkspaces).toBe(2)
    expect(forward.keptJjDir).toBe(true)
    expect(forward.migration.status).toBe('completed')
    expect(forward.migration.detail.jjVersion).toEqual(expect.stringMatching(/^\d+\.\d+\.\d+$/))
    expect((forward.migration.detail.branchSnapshot as Record<string, string>)['main']).toBe(expectedMainSha)
    expect((forward.migration.detail.branchSnapshot as Record<string, string>)['feature/one']).toBe(expectedFeatSha)
    expect(existsSync(join(project.root, '.jj'))).toBe(true)
    expect(existsSync(join(project.root, '.git'))).toBe(true)
    expect(events.some((e) => e.type === 'project.changed' && e.project.vcs === 'jj')).toBe(true)

    // Verify trunk() alias and jj bookmarks
    const trunkAlias = runJjSync(
      project.root,
      '--ignore-working-copy',
      '-R',
      project.root,
      'config',
      'get',
      'revset-aliases."trunk()"'
    )
    expect(trunkAlias).toBe('main@origin')

    const jjMainSha = runJjSync(
      project.root,
      '--ignore-working-copy',
      '-R',
      project.root,
      'log',
      '-r',
      'bookmarks(exact:"main")',
      '--no-graph',
      '-T',
      'commit_id'
    )
    const jjFeatSha = runJjSync(
      project.root,
      '--ignore-working-copy',
      '-R',
      project.root,
      'log',
      '-r',
      'bookmarks(exact:"feature/one")',
      '--no-graph',
      '-T',
      'commit_id'
    )
    expect(jjMainSha).toBe(expectedMainSha)
    expect(jjFeatSha).toBe(expectedFeatSha)

    // Verify jj workspaces and resource pool updated
    const jjWorkspaces = await jjDriver.listWorkspaces(forward.project)
    expect(jjWorkspaces.some((w) => w.path.endsWith('ws1'))).toBe(true)
    expect(jjWorkspaces.some((w) => w.path.endsWith('ws2'))).toBe(true)
    const jjResource = getResource(workspacePoolId(project.id))
    expect(jjResource?.meta?.vcs).toBe('jj')
    expect(jjResource?.members.length).toBe(2)

    // reloadProject must keep 'jj' when project.json still has vcs: 'git'
    const afterReload = reloadProject(project.id)
    expect(afterReload.vcs).toBe('jj')

    // Create a new jj commit & bookmark before reverse migration
    runJjSync(project.root, '-R', project.root, 'new', 'main', '-m', 'jj-only commit')
    writeFileSync(join(project.root, 'jj-added.txt'), 'from jj\n')
    runJjSync(project.root, '-R', project.root, 'bookmark', 'create', 'feature/jj-created', '-r', '@')
    const jjCreatedSha = runJjSync(
      project.root,
      '--ignore-working-copy',
      '-R',
      project.root,
      'log',
      '-r',
      '@',
      '--no-graph',
      '-T',
      'commit_id'
    )
    // Detach trunk working copy onto main so trunk is clean before reverse migration
    runJjSync(project.root, '-R', project.root, 'new', 'main')

    // 2. Reverse migration: jj -> git (default keeps .jj/)
    events.length = 0
    const reverseKeep = await migrateProjectVcs(project.id, 'git')
    expect(reverseKeep.project.vcs).toBe('git')
    expect(reverseKeep.keptJjDir).toBe(true)
    expect(reverseKeep.rebuiltWorkspaces).toBe(2)
    expect(reverseKeep.migration.detail.jjVersion).toEqual(expect.stringMatching(/^\d+\.\d+\.\d+$/))
    expect((reverseKeep.migration.detail.bookmarkSnapshot as Record<string, string>)['feature/jj-created']).toBe(
      jjCreatedSha
    )
    expect(existsSync(join(project.root, '.jj'))).toBe(true)
    expect(events.some((e) => e.type === 'project.changed' && e.project.vcs === 'git')).toBe(true)

    expect(git(project.root, 'rev-parse', 'refs/heads/feature/jj-created')).toBe(jjCreatedSha)
    expect(await gitDriver.currentBranch(project.root)).toBe('main')
    const gitResource = getResource(workspacePoolId(project.id))
    expect(gitResource?.meta?.vcs).toBe('git')
    expect(gitResource?.members.length).toBe(2)
    expect(existsSync(join(gitResource!.members[0]!, '.git'))).toBe(true)
    expect(existsSync(join(gitResource!.members[0]!, '.jj'))).toBe(false)

    // 3. Round-trip back to jj, then reverse again with removeJjDir: true
    const backToJj = await migrateProjectVcs(project.id, 'jj')
    expect(backToJj.project.vcs).toBe('jj')
    const reversePurge = await migrateProjectVcs(project.id, 'git', { removeJjDir: true })
    expect(reversePurge.project.vcs).toBe('git')
    expect(reversePurge.keptJjDir).toBe(false)
    expect(existsSync(join(project.root, '.jj'))).toBe(false)
    expect(await gitDriver.currentBranch(project.root)).toBe('main')

    const history = listVcsMigrations(project.id)
    expect(history.length).toBe(4)

    // reloadProject respects explicit vcs: 'none' switch
    writeFileSync(
      join(project.root, '.warmstart', 'project.json'),
      JSON.stringify({ schema_version: 1, name: 'rt', vcs: 'none' }, null, 2)
    )
    expect(reloadProject(project.id).vcs).toBe('none')
  }, 90_000)

  it('permits dirty trunk only when allowDirtyTrunk=true and preserves uncommitted edits untouched', async () => {
    const dirtyProj = makeProject({
      dir: shortDir,
      name: 'dirty-ok',
      config: { vcs: 'git', workspaces: { poolSize: 1 } }
    })
    await ensurePool(dirtyProj)
    const dirtyFile = join(dirtyProj.root, 'untracked-note.txt')
    writeFileSync(dirtyFile, 'keep me untouched\n')

    await expect(migrateProjectVcs(dirtyProj.id, 'jj')).rejects.toThrow(/uncommitted or untracked/i)

    const migrated = await migrateProjectVcs(dirtyProj.id, 'jj', { allowDirtyTrunk: true })
    expect(migrated.project.vcs).toBe('jj')
    expect(readFileSync(dirtyFile, 'utf8')).toBe('keep me untouched\n')
    expect(existsSync(join(dirtyProj.root, '.jj'))).toBe(true)

    // Reverse migration when trunk HEAD is detached and dirty leaves HEAD detached with a warning rather than touching dirty edits.
    git(dirtyProj.root, 'checkout', '--detach', 'HEAD')
    const reversed = await migrateProjectVcs(dirtyProj.id, 'git', { allowDirtyTrunk: true })
    expect(reversed.project.vcs).toBe('git')
    expect(await gitDriver.currentBranch(dirtyProj.root)).toBeNull()
    expect(readFileSync(dirtyFile, 'utf8')).toBe('keep me untouched\n')
    expect(reversed.warnings.some((w) => /uncommitted changes/i.test(w))).toBe(true)
  }, 60_000)
})
