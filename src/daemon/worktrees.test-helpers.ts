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

  let seq = 0

  function makeProject(poolSize = 1): Project {
    seq += 1
    const root = join(dir, `repo${seq}`)
    cpSync(templateFor(poolSize), root, { recursive: true })
    return projects.addProject({ root })
  }

  function makeProjectWithRemote(): Project {
    const project = makeProject()
    const remote = join(dir, `remote${seq}.git`)
    git(dir, 'init', '--template=', '--bare', '--initial-branch=main', remote)
    git(project.root, 'remote', 'add', 'origin', remote)
    git(project.root, 'push', '-u', 'origin', 'main')
    return project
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
