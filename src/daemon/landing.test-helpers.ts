import { execFileSync } from 'node:child_process'
import { cpSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import type { FinishPolicy, Project } from '@shared/tasks.js'

export interface LandingHarness {
  dir: string
  db: typeof import('./db.js')
  projects: typeof import('./projects.js')
  tasks: typeof import('./tasks.js')
  landing: typeof import('./landing.js')
  commits: typeof import('./taskcommits.js')
  resources: typeof import('./resources.js')
  deliveries: typeof import('./deliveries.js')
  events: typeof import('./events.js')
  worktrees: typeof import('./worktrees.js')
  repotrust: typeof import('./repotrust.js')
  landingQueue: { waitMs: number; pollMs: number }
  queueDefaults: { waitMs: number; pollMs: number }
  git: (cwd: string, ...args: string[]) => string
  makeRepo: (name: string) => string
  seedTask: (branch: string) => { project: Project; taskId: string; root: string }
  seedLocal: (branch: string) => { project: Project; taskId: string; root: string; ws: string }
  land: (
    project: Project,
    taskId: string,
    ws: string,
    branch: string,
    policy: FinishPolicy
  ) => ReturnType<typeof import('./landing.js').landTask>
  nextSeq: () => number
  currentSeq: () => number
  teardown: () => void
}

export async function createLandingHarness(): Promise<LandingHarness> {
  const dir = mkdtempSync(join(tmpdir(), 'agentyard-landing-'))
  process.env.WARMSTART_DATA_DIR = dir
  const db = await import('./db.js')
  const projects = await import('./projects.js')
  const tasks = await import('./tasks.js')
  const landing = await import('./landing.js')
  const commits = await import('./taskcommits.js')
  const resources = await import('./resources.js')
  const deliveries = await import('./deliveries.js')
  const events = await import('./events.js')
  const worktrees = await import('./worktrees.js')
  const repotrust = await import('./repotrust.js')
  const landingQueue = landing.landQueue
  const queueDefaults = { ...landingQueue }
  db.openDb(join(dir, 'landing.db'))

  const git = (cwd: string, ...args: string[]): string =>
    execFileSync('git', args, { cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim()

  const templateRoot = join(dir, '_tpl-landing')
  mkdirSync(join(templateRoot, '.warmstart'), { recursive: true })
  git(templateRoot, 'init', '--template=', '--initial-branch=main')
  git(templateRoot, 'config', 'user.name', 'agentyard test')
  git(templateRoot, 'config', 'user.email', 'test@example.invalid')
  git(templateRoot, 'config', 'gc.auto', '0')
  writeFileSync(
    join(templateRoot, '.warmstart', 'project.json'),
    JSON.stringify({
      schema_version: 1,
      name: 'landing-fixture',
      vcs: 'git',
      check: [],
      landing: { strategy: 'auto-land', target: 'main' }
    })
  )
  writeFileSync(join(templateRoot, 'README.md'), '# fixture\n')
  git(templateRoot, 'add', '-A')
  git(templateRoot, 'commit', '-m', 'initial')

  let seq = 0

  function makeRepo(name: string): string {
    const root = join(dir, name)
    cpSync(templateRoot, root, { recursive: true })
    return root
  }

  function seedTask(branch: string): { project: Project; taskId: string; root: string } {
    seq += 1
    const root = makeRepo(`repo${seq}`)
    const project = projects.addProject({ root })
    const task = tasks.createTask({
      title: `landing ${seq}`,
      projectId: project.id,
      createdBy: { kind: 'human' }
    })
    git(root, 'switch', '-c', branch)
    return { project, taskId: task.id, root }
  }

  function seedLocal(branch: string): { project: Project; taskId: string; root: string; ws: string } {
    seq += 1
    const root = makeRepo(`local${seq}`)
    const project = projects.addProject({ root })
    const task = tasks.createTask({
      title: `local ${seq}`,
      projectId: project.id,
      createdBy: { kind: 'human' }
    })
    const ws = join(dir, `local${seq}-ws`)
    git(root, 'worktree', 'add', '-b', branch, ws, 'main')
    writeFileSync(join(ws, 'work.txt'), 'agent work\n')
    git(ws, 'add', '-A')
    git(ws, 'commit', '-m', 'the agent did the work')
    return { project, taskId: task.id, root, ws }
  }

  const land = async (
    project: Project,
    taskId: string,
    ws: string,
    branch: string,
    policy: FinishPolicy
  ) =>
    landing.landTask({
      project,
      task: tasks.requireTask(taskId),
      workspacePath: ws,
      branch,
      policy
    })

  const teardown = (): void => {
    db.closeDb()
    try {
      rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
    } catch {
      // Windows holds git pack files briefly; a leftover temp dir is harmless.
    }
  }

  return {
    dir,
    db,
    projects,
    tasks,
    landing,
    commits,
    resources,
    deliveries,
    events,
    worktrees,
    repotrust,
    landingQueue,
    queueDefaults,
    git,
    makeRepo,
    seedTask,
    seedLocal,
    land,
    nextSeq: () => ++seq,
    currentSeq: () => seq,
    teardown
  }
}
