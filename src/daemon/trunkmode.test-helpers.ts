import { mkdtempSync, rmSync } from 'node:fs'
import { execFileSync } from 'node:child_process'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import type { Project } from '@shared/tasks.js'
import { cloneGitRepoTemplate, createGitRepoTemplate } from './testkit.js'

export interface TrunkModeHarness {
  dir: string
  db: typeof import('./db.js')
  projects: typeof import('./projects.js')
  tasks: typeof import('./tasks.js')
  worktrees: typeof import('./worktrees.js')
  finish: typeof import('./finish.js')
  landing: typeof import('./landing.js')
  landingbase: typeof import('./landingbase.js')
  resources: typeof import('./resources.js')
  scheduler: typeof import('./scheduler.js')
  resolutions: typeof import('./resolutions.js')
  conversationland: typeof import('./conversationland.js')
  attachments: typeof import('./attachments.js')
  workers: typeof import('./workers.js')
  root: string
  project: Project
  git: (cwd: string, ...args: string[]) => string
  freshRepo: () => string
  resetClaims: () => void
  teardown: () => void
}

export async function createTrunkModeHarness(): Promise<TrunkModeHarness> {
  const dir = mkdtempSync(join(tmpdir(), 'agentyard-trunk-'))
  process.env.WARMSTART_DATA_DIR = dir
  const db = await import('./db.js')
  const projects = await import('./projects.js')
  const tasks = await import('./tasks.js')
  const worktrees = await import('./worktrees.js')
  const finish = await import('./finish.js')
  const landing = await import('./landing.js')
  const landingbase = await import('./landingbase.js')
  const resources = await import('./resources.js')
  const scheduler = await import('./scheduler.js')
  const resolutions = await import('./resolutions.js')
  const conversationland = await import('./conversationland.js')
  const attachments = await import('./attachments.js')
  const workers = await import('./workers.js')
  db.openDb(join(dir, 'trunk.db'))

  const git = (cwd: string, ...args: string[]): string =>
    execFileSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@t', ...args], {
      cwd,
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore']
    }).trim()

  let trunkRepoTemplate: string | undefined
  function freshRepo(): string {
    if (!trunkRepoTemplate) {
      trunkRepoTemplate = createGitRepoTemplate({
        dir,
        files: { 'a.txt': 'one\n' },
        commitMessage: 'first'
      })
    }
    const repo = mkdtempSync(join(tmpdir(), 'agentyard-trunk-repo-'))
    return cloneGitRepoTemplate(trunkRepoTemplate, repo)
  }

  const root = freshRepo()
  const project = projects.addProject({ root, name: 'trunky' })

  function resetClaims(): void {
    db.db().exec('delete from resource_claims')
    db.db().exec("update tasks set status = 'completed' where status = 'landing_queued'")
  }

  function teardown(): void {
    db.closeDb()
    try {
      rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
    } catch {
      // Windows file locks during cleanup
    }
  }

  return { dir, db, projects, tasks, worktrees, finish, landing, landingbase, resources, scheduler, resolutions, conversationland, attachments, workers, root, project, git, freshRepo, resetClaims, teardown }
}
