import { execFileSync } from 'node:child_process'
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import type { Project } from '@shared/tasks.js'

export interface WorktreesHarness {
  dir: string
  db: typeof import('./db.js')
  projects: typeof import('./projects.js')
  worktrees: typeof import('./worktrees.js')
  resources: typeof import('./resources.js')
  scheduler: typeof import('./scheduler.js')
  text: (path: string) => string
  git: (cwd: string, ...args: string[]) => string
  makeProject: (poolSize?: number) => Project
  makeProjectWithRemote: () => Project
  teardown: () => void
}

export async function createWorktreesHarness(): Promise<WorktreesHarness> {
  const dir = mkdtempSync(join(tmpdir(), 'agentyard-worktrees-'))
  process.env.WARMSTART_DATA_DIR = dir
  const db = await import('./db.js')
  const projects = await import('./projects.js')
  const worktrees = await import('./worktrees.js')
  const resources = await import('./resources.js')
  const scheduler = await import('./scheduler.js')
  db.openDb(join(dir, 'worktrees.db'))

  const text = (path: string): string => readFileSync(path, 'utf8').split('\r\n').join('\n')
  const git = (cwd: string, ...args: string[]): string =>
    execFileSync('git', args, { cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim()

  const templates = new Map<number, string>()
  function templateFor(poolSize: number): string {
    const existing = templates.get(poolSize)
    if (existing) return existing
    const tpl = join(dir, `_tpl-wt-pool${poolSize}`)
    mkdirSync(join(tpl, '.warmstart'), { recursive: true })
    git(tpl, 'init', '--template=', '--initial-branch=main')
    git(tpl, 'config', 'user.name', 'agentyard test')
    git(tpl, 'config', 'user.email', 'test@example.invalid')
    git(tpl, 'config', 'gc.auto', '0')
    writeFileSync(
      join(tpl, '.warmstart', 'project.json'),
      JSON.stringify({
        schema_version: 1,
        name: `wt-fixture-p${poolSize}`,
        vcs: 'git',
        check: [],
        workspaces: { poolSize },
        landing: { strategy: 'auto-land', target: 'main' }
      })
    )
    writeFileSync(join(tpl, 'kept.txt'), 'as committed\n')
    git(tpl, 'add', '-A')
    git(tpl, 'commit', '-m', 'initial')
    templates.set(poolSize, tpl)
    return tpl
  }

  let remoteTemplate: { root: string; remote: string } | null = null
  function ensureRemoteTemplate(): { root: string; remote: string } {
    if (remoteTemplate) return remoteTemplate
    const tplRoot = join(dir, '_tpl-wt-remote-repo')
    const tplRemote = join(dir, '_tpl-wt-remote-origin.git')
    cpSync(templateFor(1), tplRoot, { recursive: true })
    git(dir, 'init', '--template=', '--bare', '--initial-branch=main', tplRemote)
    git(tplRoot, 'remote', 'add', 'origin', tplRemote)
    git(tplRoot, 'push', '-u', 'origin', 'main')
    remoteTemplate = { root: tplRoot, remote: tplRemote }
    return remoteTemplate
  }

  let seq = 0

  function makeProject(poolSize = 1): Project {
    seq += 1
    const root = join(dir, `repo${seq}`)
    cpSync(templateFor(poolSize), root, { recursive: true })
    return projects.addProject({ root })
  }

  function makeProjectWithRemote(): Project {
    const tpl = ensureRemoteTemplate()
    seq += 1
    const root = join(dir, `repo${seq}`)
    const remote = join(dir, `remote${seq}.git`)
    cpSync(tpl.remote, remote, { recursive: true })
    cpSync(tpl.root, root, { recursive: true })
    const cfgPath = join(root, '.git', 'config')
    const tplFwd = tpl.remote.replaceAll('\\', '/')
    const tplBack = tpl.remote.replaceAll('/', '\\')
    const tplEsc = tplBack.replaceAll('\\', '\\\\')
    const dstFwd = remote.replaceAll('\\', '/')
    const cfg = readFileSync(cfgPath, 'utf8')
      .replaceAll(tplEsc, dstFwd)
      .replaceAll(tplFwd, dstFwd)
      .replaceAll(tplBack, dstFwd)
    writeFileSync(cfgPath, cfg)
    return projects.addProject({ root })
  }

  const teardown = (): void => {
    db.closeDb()
    try {
      rmSync(dir, { recursive: true, force: true })
    } catch {
      // A held file handle on Windows is not a test failure.
    }
  }

  return { dir, db, projects, worktrees, resources, scheduler, text, git, makeProject, makeProjectWithRemote, teardown }
}
