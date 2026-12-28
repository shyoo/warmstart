import { execFileSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, beforeAll, describe, expect, it } from 'vitest'
import { closeDb } from './db.js'
import { setEventSink } from './events.js'
import { getResource, workspacePoolId } from './resources.js'
import { git, makeProject, openTestDb } from './testkit.js'
import { jjDriver } from './vcs/jj.js'
import { migrateProjectVcs } from './vcsmigration.js'
import { ensurePool } from './worktrees.js'
import { cleanupDir, probeJjHost, runJjSync } from './vcsmigration.test-helpers.js'

const jjHost = probeJjHost()

describe.skipIf(!jjHost.available)(`VCS Windows migration integration (${jjHost.reason})`, () => {
  let dbDir: string
  let shortDir: string

  beforeAll(() => {
    dbDir = openTestDb('vcsmig-win-')
    shortDir = realpathSync.native(mkdtempSync(join(tmpdir(), 'vw-')))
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

  it('normalizes core.autocrlf=true CRLF-only drift on git -> jj so trunkNotReady is clean, while preserving gitignored files (t1435)', async () => {
    const crlfProj = makeProject({
      dir: shortDir,
      name: 'crlf-jj',
      config: { vcs: 'git', workspaces: { poolSize: 1 } },
      files: {
        '.gitignore': 'data/\n',
        'README.md': 'line1\nline2\n',
        'notes.txt': 'alpha\nbeta\n'
      }
    })
    // Simulate a Windows checkout under core.autocrlf=true: stored as LF in HEAD, checked out as CRLF on disk.
    git(crlfProj.root, 'config', '--local', 'core.autocrlf', 'true')
    rmSync(join(crlfProj.root, 'README.md'))
    rmSync(join(crlfProj.root, 'notes.txt'))
    git(crlfProj.root, 'checkout', '--', '.')
    expect(readFileSync(join(crlfProj.root, 'README.md'), 'utf8')).toContain('\r\n')
    expect(git(crlfProj.root, 'status', '--porcelain')).toBe('')

    // Ignored data must survive migration untouched.
    mkdirSync(join(crlfProj.root, 'data'), { recursive: true })
    writeFileSync(join(crlfProj.root, 'data', 'local.json'), '{"keep":true}\r\n')

    await ensurePool(crlfProj)
    const migrated = await migrateProjectVcs(crlfProj.id, 'jj')
    expect(migrated.project.vcs).toBe('jj')
    expect(migrated.migration.detail.normalizedLineEndingFiles).toBeGreaterThanOrEqual(2)
    expect(migrated.warnings.some((w) => /CRLF-only/i.test(w))).toBe(true)

    // Trunk is immediately ready to land — no spurious uncommitted-files refusal.
    expect(await jjDriver.trunkNotReady(crlfProj.root, 'main')).toBeNull()
    expect(git(crlfProj.root, 'status', '--porcelain')).toBe('')
    expect(git(crlfProj.root, 'config', '--local', '--get', 'core.autocrlf')).toBe('false')
    expect(readFileSync(join(crlfProj.root, 'README.md'), 'utf8')).toBe('line1\nline2\n')
    expect(readFileSync(join(crlfProj.root, 'data', 'local.json'), 'utf8')).toBe('{"keep":true}\r\n')

    // Rebuilt pooled jj workspace is also clean under both jj and git.
    const pool = getResource(workspacePoolId(crlfProj.id))
    expect(pool?.members.length).toBe(1)
    expect(git(pool!.members[0]!, 'status', '--porcelain')).toBe('')

    // If CRLF-only drift is introduced later on a jj trunk, trunkNotReady still refuses (never auto-restores)
    // and surfaces the actionable line-ending-only diagnostic hint.
    writeFileSync(join(crlfProj.root, 'README.md'), 'line1\r\nline2\r\n')
    const crlfRefusal = await jjDriver.trunkNotReady(crlfProj.root, 'main')
    expect(crlfRefusal).toMatch(/line-ending-only diff/i)
    expect(crlfRefusal).toMatch(/jj -R .* restore/)
    expect(readFileSync(join(crlfProj.root, 'README.md'), 'utf8')).toBe('line1\r\nline2\r\n')

    // Real content edits do NOT get mislabelled as line-ending-only drift.
    writeFileSync(join(crlfProj.root, 'README.md'), 'line1\nreal change\n')
    const realRefusal = await jjDriver.trunkNotReady(crlfProj.root, 'main')
    expect(realRefusal).toMatch(/uncommitted file/i)
    expect(realRefusal).not.toMatch(/line-ending-only diff/i)
  }, 60_000)

  it.skipIf(process.platform !== 'win32')(
    'auto-excludes valid and broken Windows NTFS junctions on git -> jj migration (t1699)',
    async () => {
      const juncProj = makeProject({
        dir: shortDir,
        name: 'junc-jj',
        config: { vcs: 'git', workspaces: { poolSize: 1 } },
        files: {
          '.gitignore': '.agent/\n.agents/\n',
          '.claude/skill.md': 'skill\n'
        }
      })
      const deadTarget = join(shortDir, `dead-${Date.now()}`)
      mkdirSync(deadTarget, { recursive: true })
      const mkJunction = (link: string, target: string): void => {
        execFileSync('cmd', ['/d', '/c', 'mklink', '/J', link, target], { windowsHide: true })
      }
      mkJunction(join(juncProj.root, '.agent'), join(juncProj.root, '.claude'))
      mkJunction(join(juncProj.root, '.agents'), deadTarget)
      rmSync(deadTarget, { recursive: true, force: true })

      try {
        const migrated = await migrateProjectVcs(juncProj.id, 'jj')
        expect(migrated.project.vcs).toBe('jj')
        expect(migrated.warnings.some((w) => /directory junction/i.test(w))).toBe(true)
        const exclude = readFileSync(join(juncProj.root, '.git', 'info', 'exclude'), 'utf8')
        expect(exclude).toContain('/.agent')
        expect(exclude).toContain('/.agents')
        expect(git(juncProj.root, 'status', '--porcelain')).toBe('')
        expect(runJjSync(juncProj.root, '-R', juncProj.root, 'status')).toContain('Working copy')
      } finally {
        try {
          execFileSync('cmd', ['/d', '/c', 'rmdir', join(juncProj.root, '.agent')], { windowsHide: true })
        } catch {
          // ignore
        }
        try {
          execFileSync('cmd', ['/d', '/c', 'rmdir', join(juncProj.root, '.agents')], { windowsHide: true })
        } catch {
          // ignore
        }
      }
    },
    60_000
  )
})
