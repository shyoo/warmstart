import { execFileSync } from 'node:child_process'
import { cpSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import type { Project } from '@shared/tasks.js'
import { messageBody } from './threadline.js'

export interface LandingCornersHarness {
  dir: string
  db: typeof import('./db.js')
  projects: typeof import('./projects.js')
  tasks: typeof import('./tasks.js')
  landing: typeof import('./landing.js')
  worktrees: typeof import('./worktrees.js')
  finish: typeof import('./finish.js')
  cancel: typeof import('./cancel.js')
  git: (cwd: string, ...args: string[]) => string
  seed: (branch: string) => { project: Project; taskId: string; root: string }
  rescueCommit: (root: string, files: number) => void
  land: (project: Project, taskId: string, root: string, branch: string) => ReturnType<typeof import('./landing.js').landTask>
  said: (taskId: string) => string
  archiveOpenProjects: () => void
  teardown: () => void
}

export async function createLandingCornersHarness(): Promise<LandingCornersHarness> {
  const dir = mkdtempSync(join(tmpdir(), 'agentyard-corners-'))
  process.env.WARMSTART_DATA_DIR = dir
  const db = await import('./db.js')
  const projects = await import('./projects.js')
  const tasks = await import('./tasks.js')
  const landing = await import('./landing.js')
  const worktrees = await import('./worktrees.js')
  const finish = await import('./finish.js')
  const cancel = await import('./cancel.js')
  db.openDb(join(dir, 'corners.db'))

  const git = (cwd: string, ...args: string[]): string =>
    execFileSync('git', args, { cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim()

  // One pre-committed template repo cloned per test via cpSync (0 git spawns for init/config/commit).
  const templateRoot = join(dir, '_tpl-corners')
  mkdirSync(join(templateRoot, '.warmstart'), { recursive: true })
  git(templateRoot, 'init', '--template=', '--initial-branch=main')
  git(templateRoot, 'config', 'user.name', 'agentyard test')
  git(templateRoot, 'config', 'user.email', 'test@example.invalid')
  git(templateRoot, 'config', 'gc.auto', '0')
  writeFileSync(
    join(templateRoot, '.warmstart', 'project.json'),
    JSON.stringify({
      schema_version: 1,
      name: 'corners-fixture',
      vcs: 'git',
      check: [],
      workspaces: { poolSize: 1 },
      landing: { strategy: 'auto-land', target: 'main' }
    })
  )
  writeFileSync(join(templateRoot, 'README.md'), '# fixture\n')
  git(templateRoot, 'add', '-A')
  git(templateRoot, 'commit', '-m', 'initial')

  let seq = 0

  function seed(branch: string): { project: Project; taskId: string; root: string } {
    seq += 1
    const root = join(dir, `repo${seq}`)
    cpSync(templateRoot, root, { recursive: true })
    const project = projects.addProject({ root })
    const task = tasks.createTask({
      title: `corner ${seq}`,
      projectId: project.id,
      createdBy: { kind: 'human' }
    })
    git(root, 'switch', '-c', branch)
    return { project, taskId: task.id, root }
  }

  function rescueCommit(root: string, files: number): void {
    git(root, 'add', '-A')
    git(
      root,
      'commit',
      '--no-verify',
      '-m',
      `wip: ${files} file(s) an interrupted run left behind\n\nMulti-Agent-Controller-Rescue: ${files}`
    )
  }

  const land = async (project: Project, taskId: string, root: string, branch: string) =>
    landing.landTask({ project, task: tasks.requireTask(taskId), workspacePath: root, branch })

  const said = (taskId: string): string =>
    tasks.messagesFor(taskId).map(messageBody).join('\n')

  const archiveOpenProjects = (): void => {
    db.db().prepare('update projects set archived_at = ? where archived_at is null').run(Date.now())
  }

  const teardown = (): void => {
    db.closeDb()
    try {
      rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
    } catch {
      // Windows holds git pack files briefly; a leftover temp dir is not a failure.
    }
  }

  return { dir, db, projects, tasks, landing, worktrees, finish, cancel, git, seed, rescueCommit, land, said, archiveOpenProjects, teardown }
}
