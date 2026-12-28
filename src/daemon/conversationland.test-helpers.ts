import { execFileSync } from 'node:child_process'
import { cpSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import type { Project } from '@shared/tasks.js'

export interface ConversationLandHarness {
  dir: string
  db: typeof import('./db.js')
  projects: typeof import('./projects.js')
  tasks: typeof import('./tasks.js')
  worktrees: typeof import('./worktrees.js')
  conversationland: typeof import('./conversationland.js')
  finish: typeof import('./finish.js')
  taskcommits: typeof import('./taskcommits.js')
  api: typeof import('./api/agent.js')
  workers: typeof import('./workers.js')
  git: (cwd: string, ...args: string[]) => string
  seedConversation: (title?: string) => Promise<{ project: Project; taskId: string; workspace: string; root: string }>
  commitInWorkspace: (workspace: string, name: string) => void
  landingTargetSha: (project: Project) => string
  teardown: () => void
}

export async function createConversationLandHarness(): Promise<ConversationLandHarness> {
  const dir = realpathSync.native(mkdtempSync(join(tmpdir(), 'agentyard-convoland-')))
  process.env.WARMSTART_DATA_DIR = dir
  const db = await import('./db.js')
  const projects = await import('./projects.js')
  const tasks = await import('./tasks.js')
  const worktrees = await import('./worktrees.js')
  const conversationland = await import('./conversationland.js')
  const finish = await import('./finish.js')
  const taskcommits = await import('./taskcommits.js')
  const api = await import('./api/agent.js')
  const workers = await import('./workers.js')
  db.openDb(join(dir, 'convoland.db'))

  const git = (cwd: string, ...args: string[]): string =>
    execFileSync('git', args, { cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim()

  const convoTemplate = join(dir, '_tpl-convo')
  mkdirSync(join(convoTemplate, '.warmstart'), { recursive: true })
  git(convoTemplate, 'init', '--template=', '--initial-branch=main')
  git(convoTemplate, 'config', 'user.name', 'agentyard test')
  git(convoTemplate, 'config', 'user.email', 'test@example.invalid')
  git(convoTemplate, 'config', 'gc.auto', '0')
  writeFileSync(
    join(convoTemplate, '.warmstart', 'project.json'),
    JSON.stringify({
      schema_version: 1,
      name: 'convo-template',
      vcs: 'git',
      workspaces: { poolSize: 1 },
      check: [process.platform === 'win32' ? 'exit 0' : 'true'],
      landing: { target: 'main', finish: 'commit-and-merge' }
    })
  )
  writeFileSync(join(convoTemplate, 'README.md'), '# fixture\n')
  git(convoTemplate, 'add', '-A')
  git(convoTemplate, 'commit', '-m', 'initial')

  let seq = 0
  async function seedConversation(title = 'talk it through') {
    seq += 1
    const root = join(dir, `convo${seq}`)
    cpSync(convoTemplate, root, { recursive: true })
    const project = projects.addProject({ root })
    const [member] = await worktrees.ensurePool(project)
    const workspace = member as string
    const task = tasks.createTask({
      title,
      kind: 'conversation',
      status: 'ready',
      projectId: project.id
    })
    const branch = worktrees.branchNameFor(task.seq, task.title)
    git(workspace, 'switch', '-c', branch)
    tasks.setStatus(task.id, 'awaiting_human', { branch })
    return { project, taskId: task.id, workspace, root }
  }

  function commitInWorkspace(workspace: string, name: string): void {
    writeFileSync(join(workspace, name), `${name}\n`)
    git(workspace, 'add', '-A')
    git(workspace, 'commit', '-m', `the agent wrote ${name}`)
  }

  function landingTargetSha(project: Project): string {
    return git(project.root, 'rev-parse', 'main')
  }

  function teardown(): void {
    db.closeDb()
    try {
      rmSync(dir, { recursive: true, force: true })
    } catch {
      // A held file handle on Windows is not a test failure.
    }
  }

  return {
    dir,
    db,
    projects,
    tasks,
    worktrees,
    conversationland,
    finish,
    taskcommits,
    api,
    workers,
    git,
    seedConversation,
    commitInWorkspace,
    landingTargetSha,
    teardown
  }
}
